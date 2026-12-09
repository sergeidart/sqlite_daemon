//! End-to-end shutdown tests. Every server has a private pipe and directory.
#![cfg(windows)]

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::{sleep, timeout};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

struct Fixture {
    directory: PathBuf,
    pipe: String,
    daemon: Child,
    log: Lines<BufReader<ChildStdout>>,
}

impl Fixture {
    async fn start() -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let instance = format!(
            "shutdown-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let directory = std::env::temp_dir().join(&instance);
        std::fs::create_dir(&directory)?;
        std::fs::write(directory.join(".life-test-target"), &instance)?;
        let pipe = format!(r"\\.\pipe\SkylineDBd-test-{instance}");
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_skylinedb-daemon"))
            .arg(&directory)
            .env("SKYLINEDB_TEST_INSTANCE", &instance)
            .env("RUST_LOG", "skylinedb_daemon=debug")
            .creation_flags(CREATE_NO_WINDOW.0)
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .spawn()?;
        let log = BufReader::new(daemon.stdout.take().context("Missing daemon log")?).lines();
        Ok(Self {
            directory,
            pipe,
            daemon,
            log,
        })
    }

    async fn connect(&self) -> Result<NamedPipeClient> {
        timeout(Duration::from_secs(5), async {
            loop {
                match ClientOptions::new().open(&self.pipe) {
                    Ok(pipe) => return Ok(pipe),
                    Err(error) if matches!(error.raw_os_error(), Some(2 | 231)) => {
                        sleep(Duration::from_millis(20)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await?
        .context("Could not open the private daemon pipe")
    }

    async fn request(&self, request: Value) -> Result<Value> {
        let mut client = self.connect().await?;
        send(&mut client, request).await?;
        receive(&mut client).await
    }

    async fn until_log(&mut self, expected: &str) -> Result<()> {
        timeout(Duration::from_secs(5), async {
            while let Some(line) = self.log.next_line().await? {
                if line.contains(expected) {
                    return Ok(());
                }
            }
            bail!("Private daemon exited before logging {expected}");
        })
        .await?
    }

    async fn exit(&mut self) -> Result<()> {
        let status = timeout(Duration::from_secs(5), self.daemon.wait()).await??;
        assert!(status.success(), "Private daemon exited with {status}");
        assert!(ClientOptions::new().open(&self.pipe).is_err());
        Ok(())
    }

    fn cleanup(self) -> Result<()> {
        let parent = std::env::temp_dir().canonicalize()?;
        let resolved = self.directory.canonicalize()?;
        assert_eq!(resolved.parent(), Some(parent.as_path()));
        assert!(resolved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("shutdown-"));
        std::fs::remove_dir_all(resolved)?;
        Ok(())
    }
}

async fn send(pipe: &mut NamedPipeClient, request: Value) -> Result<()> {
    let data = serde_json::to_vec(&request)?;
    pipe.write_u32_le(data.len() as u32).await?;
    pipe.write_all(&data).await?;
    pipe.flush().await?;
    Ok(())
}

async fn receive(pipe: &mut NamedPipeClient) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        let length = pipe.read_u32_le().await? as usize;
        assert!(length < 64 * 1024, "Unexpected test reply length {length}");
        let mut data = vec![0; length];
        pipe.read_exact(&mut data).await?;
        Ok(serde_json::from_slice(&data)?)
    })
    .await?
}

fn write(db: &str, sql: &str) -> Value {
    json!({"type": "ExecBatch", "db": db, "stmts": [{"sql": sql}]})
}

#[tokio::test]
async fn shutdown_exits_even_with_a_partly_written_frame() -> Result<()> {
    let mut fixture = Fixture::start().await?;
    let mut idle = fixture.connect().await?;
    idle.write_all(&[23, 0]).await?;
    let reply = fixture.request(json!({"type": "Shutdown"})).await?;
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["drained"], true);
    // The idle client still owns its pipe. A process-level stop must close it.
    fixture.exit().await?;
    let closed = timeout(Duration::from_secs(1), idle.read_u8()).await?;
    assert!(closed.is_err());
    fixture.cleanup()
}

#[tokio::test]
async fn shutdown_exits_when_the_requester_leaves_its_reply_unread() -> Result<()> {
    let mut fixture = Fixture::start().await?;
    let mut client = fixture.connect().await?;
    send(&mut client, json!({"type": "Shutdown"})).await?;
    fixture
        .until_log("Shutdown accepted; draining admitted requests")
        .await?;
    fixture.exit().await?;
    drop(client);
    fixture.cleanup()
}

#[tokio::test]
async fn shutdown_waits_for_the_admitted_write_and_closes_all_database_workers() -> Result<()> {
    let mut fixture = Fixture::start().await?;
    for db in ["first.db", "second.db"] {
        let reply = fixture
            .request(write(db, "CREATE TABLE fixture_events(name TEXT)"))
            .await?;
        assert_eq!(reply["status"], "ok", "{reply}");
    }
    let second = fixture
        .request(write(
            "second.db",
            "INSERT INTO fixture_events VALUES ('already-durable')",
        ))
        .await?;
    assert_eq!(second["status"], "ok");

    let options = SqliteConnectOptions::new().filename(fixture.directory.join("first.db"));
    let mut lock = SqliteConnection::connect_with(&options).await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut lock).await?;

    let mut admitted = fixture.connect().await?;
    send(
        &mut admitted,
        write(
            "first.db",
            "INSERT INTO fixture_events VALUES ('delayed-commit-marker')",
        ),
    )
    .await?;
    fixture.until_log("delayed-commit-marker").await?;

    let mut late = fixture.connect().await?;
    let mut stopping = fixture.connect().await?;
    send(&mut stopping, json!({"type": "Shutdown"})).await?;
    fixture
        .until_log("Shutdown accepted; draining admitted requests")
        .await?;
    // This connected client had sent no request when shutdown began. Even
    // if the transport accepts its bytes while closing, its write must not run.
    let _ = timeout(
        Duration::from_millis(500),
        send(
            &mut late,
            write(
                "first.db",
                "INSERT INTO fixture_events VALUES ('must-not-run')",
            ),
        ),
    )
    .await;
    let mut acknowledgment = Box::pin(receive(&mut stopping));
    assert!(
        timeout(Duration::from_millis(100), &mut acknowledgment)
            .await
            .is_err(),
        "Daemon acknowledged shutdown while the admitted write was still blocked"
    );
    sqlx::query("COMMIT").execute(&mut lock).await?;
    lock.close().await?;

    let written = receive(&mut admitted).await?;
    assert_eq!(written["status"], "ok", "{written}");
    let drained = acknowledgment.await?;
    assert_eq!(drained["status"], "ok", "{drained}");
    assert_eq!(drained["drained"], true);
    drop(stopping);
    fixture.exit().await?;

    for (db, row) in [
        ("first.db", "delayed-commit-marker"),
        ("second.db", "already-durable"),
    ] {
        let options = SqliteConnectOptions::new()
            .filename(fixture.directory.join(db))
            .read_only(true);
        let mut connection = SqliteConnection::connect_with(&options).await?;
        let durable: Vec<String> = sqlx::query_scalar("SELECT name FROM fixture_events")
            .fetch_all(&mut connection)
            .await?;
        assert_eq!(durable, [row]);
        connection.close().await?;
    }
    fixture.cleanup()
}
