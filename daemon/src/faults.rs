//! The fault log: `skylinedb-daemon-faults.log` in the database folder.
//!
//! Only what ends the daemon or a request the hard way is written: errors
//! (`error!`), panics and, on Windows, exceptions that nothing handled. Each
//! is written and flushed before the process goes on or ends. The file starts
//! again from nothing when it would grow over `LIMIT`, so it never gets big:
//! it is there to find one fault, not to keep a history.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

const NAME: &str = "skylinedb-daemon-faults.log";
/// The most bytes the file holds.
const LIMIT: u64 = 40_000;
/// Maximum message characters per entry.
const ENTRY: usize = 2_000;

static FILE: OnceLock<PathBuf> = OnceLock::new();
/// One writer at a time, so that entries are whole lines.
static WRITING: Mutex<()> = Mutex::new(());

/// Sets the folder, and has panics and unhandled exceptions written too.
pub fn start(folder: &std::path::Path) {
    let _ = FILE.set(folder.join(NAME));
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write_fault(&format!("PANIC {info}"));
        default(info);
    }));
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
        // SAFETY: the filter is a plain function that lives as long as the
        // process and only reads what Windows hands it.
        SetUnhandledExceptionFilter(Some(unhandled));
    }
}

/// Windows calls this for an exception that no handler took, just before it
/// ends the process.
#[cfg(windows)]
unsafe extern "system" fn unhandled(
    info: *const windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    // SAFETY: Windows passes a valid record, or null.
    let record = unsafe { info.as_ref().and_then(|info| info.ExceptionRecord.as_ref()) };
    match record {
        Some(record) => write_fault(&format!(
            "EXCEPTION code {:#010x} at {:p}",
            record.ExceptionCode.0, record.ExceptionAddress
        )),
        None => write_fault("EXCEPTION without a record"),
    }
    // EXCEPTION_CONTINUE_SEARCH: Windows goes on as it would without us.
    0
}

// A crash can interrupt the fault writer itself. Never wait for its lock
// inside a panic or exception hook.
fn write_fault(text: &str) {
    if let Ok(_one) = WRITING.try_lock() {
        write_line(text);
    }
}

fn write_line(text: &str) {
    let Some(path) = FILE.get() else { return };
    let now = time::OffsetDateTime::now_utc();
    let mut text: String = text.chars().take(ENTRY).collect();
    text.retain(|c| c != '\n' && c != '\r');
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z pid {} {text}\n",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        std::process::id()
    );
    let size = std::fs::metadata(path).map_or(0, |file| file.len());
    let file = if size + line.len() as u64 > LIMIT {
        File::create(path)
    } else {
        OpenOptions::new().create(true).append(true).open(path)
    };
    if let Ok(mut file) = file {
        let _ = file.write_all(line.as_bytes());
        let _ = file.sync_data();
    }
}

/// Sends every `error!` to the fault log.
pub struct Errors;

struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        } else {
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }
    }
}

impl<S: Subscriber> Layer<S> for Errors {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == Level::ERROR {
            let mut text = Text(String::new());
            event.record(&mut text);
            let _one = WRITING.lock().unwrap_or_else(|error| error.into_inner());
            write_line(&format!("ERROR {} {}", event.metadata().target(), text.0));
        }
    }
}
