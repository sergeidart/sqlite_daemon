//! Tests the daemon's Windows listener (`daemon/src/pipes.rs`) against a
//! test instance that it starts in a temporary folder and stops again:
//!
//!     cargo run --release -p skylinedb-daemon --example pipe_test -- <daemon exe> [clients]
//!
//! `clients` is how many connect and leave at once in the flood, 200,000 if
//! not given. Use 1,200,000 after a change of the listener: the fault that
//! the pool replaced needed some hundred thousand of them to show.
//!
//! It checks: a request is answered; the flood leaves the daemon running and
//! no client with an error; a client that leaves in the middle of a message,
//! and one that announces too large a message, harm nobody; with all
//! instances held, a new client gets "pipe busy" and is served once they are
//! free; a client that sends nothing, or half a request, is disconnected
//! after the idle time; and the fault log shows nothing that ends the daemon.

#[cfg(not(windows))]
fn main() {
    println!("The pipe test is for Windows.");
}

#[cfg(windows)]
fn main() {
    std::process::exit(match windows_test::run() {
        Ok(()) => {
            println!("passed");
            0
        }
        Err(problem) => {
            println!("FAILED: {problem}");
            1
        }
    });
}

#[cfg(windows)]
mod windows_test {
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    type Res<T> = Result<T, String>;

    const PIPE_BUSY: i32 = 231;
    const NOT_FOUND: i32 = 2;
    /// What the daemon is told to use as its idle time.
    const IDLE_SECONDS: u64 = 2;
    /// The most instances of the pipe (`MOST_PIPES` in pipes.rs).
    const MOST_PIPES: usize = 64;
    const THREADS: usize = 4;

    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn text(error: impl std::fmt::Display) -> String {
        error.to_string()
    }

    /// One try to open the pipe.
    fn open_once(pipe: &str) -> std::io::Result<File> {
        OpenOptions::new().read(true).write(true).open(pipe)
    }

    /// Opens the pipe, waiting while all instances are busy.
    fn open(pipe: &str) -> Res<File> {
        let started = Instant::now();
        loop {
            match open_once(pipe) {
                Ok(file) => return Ok(file),
                Err(error)
                    if error.raw_os_error() == Some(PIPE_BUSY)
                        && started.elapsed() < Duration::from_secs(20) =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(format!("the pipe can't be opened: {error}")),
            }
        }
    }

    fn send(file: &mut File, body: &[u8]) -> Res<()> {
        let mut message = (body.len() as u32).to_le_bytes().to_vec();
        message.extend(body);
        file.write_all(&message).map_err(text)
    }

    /// The daemon's answer to a ping on a new connection.
    fn ping(pipe: &str) -> Res<()> {
        let mut file = open(pipe)?;
        send(&mut file, br#"{"type":"Ping","db":"pipe_test.db"}"#)?;
        let mut prefix = [0u8; 4];
        file.read_exact(&mut prefix)
            .map_err(|e| format!("no answer to a ping: {e}"))?;
        let length = u32::from_le_bytes(prefix) as usize;
        if length > 64 * 1024 {
            return Err(format!("Unexpected ping reply length {length}"));
        }
        let mut answer = vec![0u8; length];
        file.read_exact(&mut answer)
            .map_err(|e| format!("half an answer to a ping: {e}"))?;
        let answer: serde_json::Value = serde_json::from_slice(&answer).map_err(text)?;
        if answer["status"] != "ok"
            || answer["rev"].as_i64().is_none()
            || answer["version"].as_str().is_none()
        {
            return Err(format!("Ping failed: {answer}"));
        }
        Ok(())
    }

    /// Whether the daemon has closed this connection: a read ends at once.
    fn is_closed(file: &mut File) -> bool {
        let mut byte = [0u8; 1];
        !matches!(file.read(&mut byte), Ok(n) if n > 0)
    }

    fn alive(daemon: &mut Running) -> Res<()> {
        match daemon.0.try_wait().map_err(text)? {
            None => Ok(()),
            Some(status) => Err(format!("the daemon ended: {status}")),
        }
    }

    pub fn run() -> Res<()> {
        let mut args = std::env::args().skip(1);
        let program = args
            .next()
            .ok_or("give the daemon's exe as the first argument")?;
        let clients: usize = match args.next() {
            Some(count) => count
                .parse()
                .map_err(|_| "the second argument is a number of clients")?,
            None => 200_000,
        };

        let token = format!("pipe-{}", std::process::id());
        let folder = std::env::temp_dir().join(format!("skylinedb-{token}"));
        std::fs::create_dir(&folder).map_err(text)?;
        std::fs::write(folder.join(".life-test-target"), &token).map_err(text)?;
        let result = test(&program, &folder, &token, clients);
        let _ = std::fs::remove_dir_all(&folder);
        result
    }

    fn test(program: &str, folder: &Path, token: &str, clients: usize) -> Res<()> {
        let pipe = format!(r"\\.\pipe\SkylineDBd-test-{token}");
        let mut daemon = Running(
            Command::new(program)
                .arg(folder)
                .env("SKYLINEDB_TEST_INSTANCE", token)
                .env("SKYLINEDB_IDLE_SECONDS", IDLE_SECONDS.to_string())
                .env("RUST_LOG", "off")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("the daemon did not start: {e}"))?,
        );
        // Until its pipe is there.
        let started = Instant::now();
        while let Err(error) = open_once(&pipe) {
            if error.raw_os_error() != Some(NOT_FOUND) && error.raw_os_error() != Some(PIPE_BUSY) {
                return Err(format!("the pipe can't be opened: {error}"));
            }
            if started.elapsed() > Duration::from_secs(10) {
                return Err("the daemon has no pipe after 10 seconds".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        ping(&pipe)?;
        println!("a request is answered");

        // Clients that connect and leave at once.
        let (left, failed) = (
            Arc::new(AtomicUsize::new(clients)),
            Arc::new(AtomicUsize::new(0)),
        );
        let flood = Instant::now();
        let threads: Vec<_> = (0..THREADS)
            .map(|_| {
                let (pipe, left, failed) = (pipe.clone(), Arc::clone(&left), Arc::clone(&failed));
                std::thread::spawn(move || {
                    while left
                        .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                        .is_ok()
                    {
                        if open(&pipe).is_err() {
                            failed.fetch_add(1, SeqCst);
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().map_err(|_| "a flood thread stopped")?;
        }
        alive(&mut daemon)?;
        ping(&pipe)?;
        let failed = failed.load(SeqCst);
        println!("flood: {clients} connect/disconnect cycles with {THREADS} client threads in {:.1} s, {failed} with an error", flood.elapsed().as_secs_f64());
        if failed > 0 {
            return Err(format!("{failed} clients of the flood could not connect"));
        }

        // Leaves in the middle of a message.
        let mut file = open(&pipe)?;
        file.write_all(&100u32.to_le_bytes()).map_err(text)?;
        file.write_all(b"ten bytes!").map_err(text)?;
        drop(file);
        ping(&pipe)?;
        println!("a client that leaves mid-message harms nobody");

        // Announces a message over the limit: the daemon closes the connection.
        let mut file = open(&pipe)?;
        file.write_all(&u32::MAX.to_le_bytes()).map_err(text)?;
        if !is_closed(&mut file) {
            return Err("a too large message did not end the connection".into());
        }
        drop(file);
        ping(&pipe)?;
        println!("a too large message ends only its own connection");

        // All instances held: the next client is told to wait, and is served
        // when they are free.
        let mut held = Vec::new();
        let mut busy = false;
        let holding = Instant::now();
        while !busy
            && held.len() <= MOST_PIPES + 4
            && holding.elapsed() < Duration::from_secs(IDLE_SECONDS)
        {
            match open_once(&pipe) {
                Ok(file) => held.push(file),
                Err(error)
                    if error.raw_os_error() == Some(PIPE_BUSY) && held.len() >= MOST_PIPES =>
                {
                    busy = true
                }
                // An instance that was just added is not waiting yet.
                Err(error) if error.raw_os_error() == Some(PIPE_BUSY) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => return Err(format!("holding connections: {error}")),
            }
        }
        let count = held.len();
        drop(held);
        if !busy || count != MOST_PIPES {
            return Err(format!("{count} connections were held, and pipe busy came: {busy}; expected {MOST_PIPES} and true"));
        }
        ping(&pipe)?;
        println!("with {count} connections held, the next client waits, and is served after them");

        // Sends nothing, or half a request: disconnected after the idle time.
        let mut silent = open(&pipe)?;
        let mut half = open(&pipe)?;
        half.write_all(&50u32.to_le_bytes()).map_err(text)?;
        std::thread::sleep(Duration::from_secs(IDLE_SECONDS + 2));
        if !is_closed(&mut silent) {
            return Err("a client that sent nothing was not disconnected".into());
        }
        if !is_closed(&mut half) {
            return Err("a client that sent half a request was not disconnected".into());
        }
        // One that works is not: a request after a pause shorter than the idle time.
        let mut slow = open(&pipe)?;
        std::thread::sleep(Duration::from_millis(IDLE_SECONDS * 1000 / 2));
        send(&mut slow, br#"{"type":"Ping","db":"pipe_test.db"}"#)?;
        let mut prefix = [0u8; 4];
        slow.read_exact(&mut prefix)
            .map_err(|e| format!("a client within the idle time got no answer: {e}"))?;
        drop(slow);
        ping(&pipe)?;
        println!("idle clients are disconnected after {IDLE_SECONDS} s, a working one is not");

        alive(&mut daemon)?;
        // The fault log may have the too large message, and nothing that
        // ends the daemon or an instance.
        let log =
            std::fs::read_to_string(folder.join("skylinedb-daemon-faults.log")).map_err(text)?;
        if !log.contains("Message too large") {
            return Err("Expected fault-log entry for oversized frame".into());
        }
        let bad: Vec<&str> = log
            .lines()
            .filter(|line| {
                [
                    "PANIC",
                    "EXCEPTION",
                    "Waiting for a client failed",
                    "Server error",
                    "Failed to add",
                ]
                .iter()
                .any(|word| line.contains(word))
            })
            .collect();
        if !bad.is_empty() {
            return Err(format!("the fault log has: {}", bad.join(" | ")));
        }
        println!(
            "fault log: {} lines, none about the listener",
            log.lines().count()
        );
        Ok(())
    }
}
