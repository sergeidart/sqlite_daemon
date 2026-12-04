//! Runs the statements of an atomic batch on the transaction's own
//! connection, all in one go.
//!
//! sqlx hands every statement to the thread of its connection and waits for
//! the answer: about 25 microseconds each, several times what SQLite needs
//! for the statements of Life and Ignite. Here the whole batch runs on the
//! connection while sqlx's thread leaves it alone.
//!
//! The rules are those of sqlx 0.8 (`sqlx-sqlite`: `connection/execute.rs`,
//! `arguments.rs`, `error.rs`), so the answers stay the same:
//! - every statement in a text runs, and the rows of a query are stepped
//!   through and dropped;
//! - `?` takes the next parameter, `?NNN` and `$NNN` that one, and one
//!   that isn't given is NULL;
//! - the changes of each statement are what SQLite reports after it, which
//!   for a query are those of the last change before it;
//! - an error reads `error returned from database: (code: <extended code>)
//!   <message>`.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, CStr};
use std::ptr::{null, null_mut, NonNull};

use libsqlite3_sys as ffi;
use serde_json::Value;

use crate::protocol::Statement;

/// The changes of all statements, or the place and text of the first error.
/// After an error, the caller rolls the transaction back.
///
/// # Safety
/// Nothing else may use the connection `db` meanwhile.
pub unsafe fn run(db: NonNull<ffi::sqlite3>, statements: &[Statement]) -> Result<u64, (usize, String)> {
    let db = db.as_ptr();
    // The statements of each text, prepared once for the batch: long texts,
    // such as the checks of Pulse, come again and again, and sqlx kept them
    // prepared too.
    let mut prepared = HashMap::new();
    let mut total = 0;
    for (at, statement) in statements.iter().enumerate() {
        total += run_one(db, statement, &mut prepared).map_err(|error| (at, error))?;
    }
    Ok(total)
}

/// A prepared statement, finalized when it is dropped.
struct Prepared(*mut ffi::sqlite3_stmt);

impl Drop for Prepared {
    fn drop(&mut self) {
        // SAFETY: this statement is ours, and nothing uses it any more.
        unsafe {
            ffi::sqlite3_finalize(self.0);
        }
    }
}

unsafe fn run_one<'a>(
    db: *mut ffi::sqlite3,
    statement: &'a Statement,
    prepared: &mut HashMap<&'a str, Vec<Prepared>>,
) -> Result<u64, String> {
    let sql = statement.sql.as_str();
    let mut used = 0;
    let mut changes = 0;
    // A text that ran before in this batch: its statements again, as sqlx
    // used them from its cache.
    if let Some(handles) = prepared.get(sql) {
        for handle in handles {
            if ffi::sqlite3_reset(handle.0) != ffi::SQLITE_OK {
                return Err(database_error(db));
            }
            ffi::sqlite3_clear_bindings(handle.0);
            used += bind(db, handle.0, &statement.params, used)?;
            changes += step(db, handle.0)?;
        }
        return Ok(changes);
    }
    // The first time: each statement of the text is prepared when the one
    // before has run, because it can need what that one made.
    // sqlx trims the whole SQL text before preparing its first statement.
    let mut rest = sql.trim().as_bytes();
    let mut handles = Vec::new();
    while let Some(handle) = prepare_next(db, &mut rest)? {
        used += bind(db, handle.0, &statement.params, used)?;
        changes += step(db, handle.0)?;
        handles.push(handle);
    }
    prepared.insert(sql, handles);
    Ok(changes)
}

/// Runs a bound statement to its end, through all its rows, and returns the
/// changes that SQLite reports after it.
unsafe fn step(db: *mut ffi::sqlite3, handle: *mut ffi::sqlite3_stmt) -> Result<u64, String> {
    loop {
        match ffi::sqlite3_step(handle) {
            ffi::SQLITE_ROW => {}
            ffi::SQLITE_DONE => return Ok(u64::try_from(ffi::sqlite3_changes(db)).unwrap_or(0)),
            _ => return Err(database_error(db)),
        }
    }
}

/// The next statement of the text. What is only space or comments is skipped.
unsafe fn prepare_next(db: *mut ffi::sqlite3, rest: &mut &[u8]) -> Result<Option<Prepared>, String> {
    while !rest.is_empty() {
        let mut handle: *mut ffi::sqlite3_stmt = null_mut();
        let mut tail: *const c_char = null();
        // The daemon refuses statements over 100 KB.
        let length = c_int::try_from(rest.len()).map_err(|_| protocol("query string too large for SQLite3 API", 0))?;
        let status = ffi::sqlite3_prepare_v3(
            db,
            rest.as_ptr().cast(),
            length,
            ffi::SQLITE_PREPARE_PERSISTENT,
            &mut handle,
            &mut tail,
        );
        if status != ffi::SQLITE_OK {
            return Err(database_error(db));
        }
        let read = (tail as usize).saturating_sub(rest.as_ptr() as usize).min(rest.len());
        *rest = &rest[read..];
        if !handle.is_null() {
            return Ok(Some(Prepared(handle)));
        }
        if read == 0 {
            break;
        }
    }
    Ok(None)
}

/// Binds the parameters of one statement of a text. `offset` is how many
/// the statements before it took. Returns how many this one took.
unsafe fn bind(
    db: *mut ffi::sqlite3,
    handle: *mut ffi::sqlite3_stmt,
    params: &[Value],
    offset: usize,
) -> Result<usize, String> {
    let mut next = offset;
    for index in 1..=ffi::sqlite3_bind_parameter_count(handle) {
        let name = ffi::sqlite3_bind_parameter_name(handle, index);
        let number = if name.is_null() {
            next += 1;
            next
        } else {
            let name = CStr::from_ptr(name).to_string_lossy();
            // SQLite only accepts numbers after `?`.
            if let Some(number) = name.strip_prefix('?') {
                number.parse().map_err(|_| protocol(&format!("unsupported SQL parameter format: ?{number}"), 99))?
            } else if let Some(number) = name.strip_prefix('$') {
                // sqlx accepts a leading decimal index in a dollar parameter.
                atoi::atoi(number.as_bytes()).ok_or_else(|| {
                    protocol(&format!("parameters with non-integer names are not currently supported: {number}"), 93)
                })?
            } else {
                return Err(protocol(&format!("unsupported SQL parameter format: {name}"), 99));
            }
        };
        // SQLite treats parameters that aren't given as NULL.
        if number == 0 || number > params.len() {
            break;
        }
        let status = bind_value(handle, index, &params[number - 1]);
        if status != ffi::SQLITE_OK {
            return Err(database_error(db));
        }
    }
    Ok(next - offset)
}

/// As the daemon always bound JSON values: true and false as 1 and 0,
/// whole numbers as integers, other numbers as reals, lists and objects as
/// their JSON text.
unsafe fn bind_value(handle: *mut ffi::sqlite3_stmt, index: c_int, value: &Value) -> c_int {
    match value {
        Value::Null => ffi::sqlite3_bind_null(handle, index),
        Value::Bool(value) => ffi::sqlite3_bind_int64(handle, index, i64::from(*value)),
        Value::Number(number) => {
            if let Some(number) = number.as_i64() {
                ffi::sqlite3_bind_int64(handle, index, number)
            } else if let Some(number) = number.as_u64() {
                ffi::sqlite3_bind_int64(handle, index, number as i64)
            } else if let Some(number) = number.as_f64() {
                ffi::sqlite3_bind_double(handle, index, number)
            } else {
                ffi::sqlite3_bind_null(handle, index)
            }
        }
        Value::String(text) => bind_text(handle, index, text),
        other => bind_text(handle, index, &other.to_string()),
    }
}

unsafe fn bind_text(handle: *mut ffi::sqlite3_stmt, index: c_int, text: &str) -> c_int {
    ffi::sqlite3_bind_text64(
        handle,
        index,
        text.as_ptr().cast(),
        text.len() as u64,
        ffi::SQLITE_TRANSIENT(),
        ffi::SQLITE_UTF8 as u8,
    )
}

/// The error of the connection, as sqlx showed it.
unsafe fn database_error(db: *mut ffi::sqlite3) -> String {
    let code = ffi::sqlite3_extended_errcode(db);
    let message = ffi::sqlite3_errmsg(db);
    let message = if message.is_null() { "unknown error".into() } else { CStr::from_ptr(message).to_string_lossy() };
    format!("error returned from database: (code: {code}) {message}")
}

/// An error of the request itself, with the place in sqlx that gave it
/// before, so that its text stays the same.
fn protocol(message: &str, line: u32) -> String {
    format!("encountered unexpected or invalid data: {message} (sqlx_sqlite::arguments:{line})")
}
