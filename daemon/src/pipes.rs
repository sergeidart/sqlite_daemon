//! The Windows listener reuses synchronous named pipes. Each pipe has one
//! dedicated thread, so Windows finishes every I/O before its buffer is reused.

#![deny(unsafe_code)]

use crate::protocol::{Request, Response};
use crate::router::Router;
use crate::win_pipe::{self, Client, PipeInstance};
use anyhow::{anyhow, bail, Context, Result};
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tracing::{debug, error, info, warn};

const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;
const BASE_PIPES: usize = 4;
const MOST_PIPES: usize = 64;
const QUIET: Duration = Duration::from_secs(60);
const IDLE: Duration = Duration::from_secs(5 * 60);
const SHUTDOWN_IO_GRACE: Duration = Duration::from_secs(2);
const TRIES: u32 = 5;

fn idle() -> Duration {
    let seconds = std::env::var_os("SKYLINEDB_TEST_INSTANCE")
        .and_then(|_| std::env::var("SKYLINEDB_IDLE_SECONDS").ok())
        .and_then(|seconds| seconds.parse().ok());
    seconds.map_or(IDLE, Duration::from_secs)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

enum Phase {
    Accepting,
    Reading(Instant),
    Working,
    Writing(Instant),
    Finishing(Instant),
}

struct Slot {
    pipe: PipeInstance,
    // The watchdog holds this lock through cancellation. A thread cannot
    // change to another phase until that cancellation has been issued.
    phase: Mutex<Phase>,
}

struct Worker {
    slot: Weak<Slot>,
    thread: JoinHandle<()>,
}

enum Stop {
    Shutdown {
        requester: Arc<Slot>,
        reply: mpsc::Sender<Response>,
    },
    Failed(anyhow::Error),
}

struct Pool {
    pipe_name: String,
    router: Router,
    runtime: tokio::runtime::Handle,
    workers: Mutex<Vec<Worker>>,
    waiting: AtomicUsize,
    added: Mutex<Instant>,
    idle: Duration,
    stopping: AtomicBool,
    end: UnboundedSender<Stop>,
}

pub async fn run_server(pipe_name: &str, router: Router) -> Result<()> {
    let (end, mut events) = unbounded_channel();
    let pool = Arc::new(Pool {
        pipe_name: pipe_name.to_owned(),
        router,
        runtime: tokio::runtime::Handle::current(),
        workers: Mutex::new(Vec::new()),
        waiting: AtomicUsize::new(0),
        added: Mutex::new(Instant::now()),
        idle: idle(),
        stopping: AtomicBool::new(false),
        end,
    });
    for _ in 0..BASE_PIPES {
        if let Err(error) = pool.add(true) {
            pool.stop(Stop::Failed(error));
            break;
        }
    }
    info!(pipe_name, "IPC server listening");
    let period = (pool.idle / 4).clamp(Duration::from_millis(250), Duration::from_secs(30));
    let mut watch = tokio::time::interval(period);
    let stop = loop {
        tokio::select! {
            biased;
            Some(event) = events.recv() => break event,
            _ = watch.tick() => { pool.sweep(None); }
        }
    };
    let (requester, reply, listener_result) = match stop {
        Stop::Shutdown { requester, reply } => (Some(requester), Some(reply), Ok(())),
        Stop::Failed(error) => (None, None, Err(error)),
    };

    // No new request can pass admission. Keep the requester's pipe open
    // until all earlier replies and their database workers have finished.
    pool.wait_for_workers(requester.as_ref()).await;
    let drained = pool.router.drain().await;
    if let Some(reply) = reply {
        let response = match &drained {
            Ok(()) => Response::ok_shutdown(),
            Err(error) => Response::error(format!("Failed to drain database workers: {error}")),
        };
        let _ = reply.send(response);
    }
    pool.wait_for_workers(None).await;
    listener_result?;
    drained
}

impl Pool {
    fn stop(&self, event: Stop) -> bool {
        if self.stopping.swap(true, SeqCst) {
            return false;
        }
        let _ = self.end.send(event);
        true
    }

    fn add(self: &Arc<Self>, base: bool) -> Result<()> {
        // Reserve capacity and publish the thread under one lock. Concurrent
        // accepts cannot both take the last slot.
        let mut workers = lock(&self.workers);
        workers.retain(|worker| !worker.thread.is_finished());
        if self.stopping.load(SeqCst)
            || workers.len() >= MOST_PIPES
            || (!base && (workers.len() < BASE_PIPES || self.waiting.load(SeqCst) != 0))
        {
            return Ok(());
        }
        let slot = Arc::new(Slot {
            pipe: PipeInstance::create(&self.pipe_name)
                .context("Failed to create a pipe instance")?,
            phase: Mutex::new(Phase::Accepting),
        });
        let weak = Arc::downgrade(&slot);
        let pool = Arc::clone(self);
        let thread = thread::Builder::new()
            .name("pipe".into())
            .spawn(move || {
                if catch_unwind(AssertUnwindSafe(|| pool.serve_clients(&slot, base))).is_err() {
                    pool.stop(Stop::Failed(anyhow!("A pipe thread panicked")));
                }
            })
            .context("Failed to start a pipe thread")?;
        workers.push(Worker { slot: weak, thread });
        *lock(&self.added) = Instant::now();
        Ok(())
    }

    // Return true when only the excluded shutdown requester remains, if any.
    fn sweep(&self, exclude: Option<&Arc<Slot>>) -> bool {
        let stopping = self.stopping.load(SeqCst);
        let mut workers = lock(&self.workers);
        workers.retain(|worker| !worker.thread.is_finished());
        let mut done = true;
        for worker in &*workers {
            let Some(slot) = worker.slot.upgrade() else {
                done = false;
                continue;
            };
            if exclude.is_some_and(|other| Arc::ptr_eq(&slot, other)) {
                continue;
            }
            done = false;
            let phase = lock(&slot.phase);
            let cancel = match *phase {
                Phase::Accepting => stopping,
                Phase::Reading(since) => stopping || since.elapsed() >= self.idle,
                Phase::Working => false,
                Phase::Writing(since) => {
                    since.elapsed()
                        >= if stopping {
                            SHUTDOWN_IO_GRACE
                        } else {
                            self.idle
                        }
                }
                Phase::Finishing(since) => since.elapsed() >= SHUTDOWN_IO_GRACE,
            };
            if cancel {
                win_pipe::cancel(&worker.thread);
            }
        }
        done
    }

    async fn wait_for_workers(&self, exclude: Option<&Arc<Slot>>) {
        // Repeat cancellation in case the first attempt fell just before the
        // thread entered its blocking call.
        while !self.sweep(exclude) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn serve_clients(self: &Arc<Self>, slot: &Arc<Slot>, base: bool) {
        let mut failures = 0;
        while !self.stopping.load(SeqCst) {
            *lock(&slot.phase) = Phase::Accepting;
            self.waiting.fetch_add(1, SeqCst);
            let connected = slot.pipe.wait_for_client();
            let last = self.waiting.fetch_sub(1, SeqCst) == 1;
            if self.stopping.load(SeqCst) {
                return;
            }
            match connected {
                Ok(Client::Connected) => {
                    failures = 0;
                    if last {
                        if let Err(error) = self.add(false) {
                            error!(%error, "Failed to add a pipe instance");
                        }
                    }
                    let mut sent_reply = false;
                    if let Err(error) = self.serve(slot, &mut sent_reply) {
                        debug!(%error, "Connection handler error");
                    }
                    if self.stopping.load(SeqCst) {
                        if sent_reply {
                            Self::finish_reply(slot);
                        }
                        return;
                    }
                }
                Ok(Client::Gone) => failures = 0,
                Err(error) => {
                    failures += 1;
                    warn!(%error, failures, "Waiting for a client failed");
                    if failures >= TRIES {
                        self.stop(Stop::Failed(anyhow!(
                            "Waiting for a client failed {TRIES} times in a row: {error}"
                        )));
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
            if !base && lock(&self.added).elapsed() >= QUIET {
                return;
            }
            slot.pipe.disconnect();
        }
    }

    fn serve(&self, slot: &Arc<Slot>, sent_reply: &mut bool) -> Result<()> {
        let mut pipe = &slot.pipe;
        while !self.stopping.load(SeqCst) {
            *lock(&slot.phase) = Phase::Reading(Instant::now());
            let mut prefix = [0; 4];
            pipe.read_exact(&mut prefix)?;
            let length = u32::from_le_bytes(prefix) as usize;
            if length > MAX_MESSAGE_SIZE {
                error!(length, "Message too large");
                bail!("Message too large");
            }
            let mut frame = vec![0; length];
            pipe.read_exact(&mut frame)?;
            let request = serde_json::from_slice::<Request>(&frame);
            *lock(&slot.phase) = Phase::Working;
            // This load admits a complete request. Shutdown waits for every
            // thread that crossed this point before closing database workers.
            if self.stopping.load(SeqCst) {
                break;
            }
            let response = match request {
                Ok(Request::Shutdown) => {
                    let (reply, drained) = mpsc::channel();
                    if !self.stop(Stop::Shutdown {
                        requester: Arc::clone(slot),
                        reply,
                    }) {
                        break;
                    }
                    info!("Shutdown accepted; draining admitted requests");
                    drained.recv().context("Shutdown coordinator stopped")?
                }
                Ok(request) => {
                    debug!(?request, "Received request");
                    self.runtime.block_on(self.router.route_request(request))
                }
                Err(error) => {
                    error!(%error, "Failed to parse request");
                    Response::error(format!("Invalid request: {error}"))
                }
            };
            *lock(&slot.phase) = Phase::Writing(Instant::now());
            write_response(&mut pipe, &response)?;
            *sent_reply = true;
        }
        Ok(())
    }

    // A disconnect discards unread outbound bytes. Leave the final reply
    // available until the peer closes or the watchdog ends this grace period.
    fn finish_reply(slot: &Slot) {
        let start = Instant::now();
        *lock(&slot.phase) = Phase::Finishing(start);
        let mut buffer = [0; 256];
        while start.elapsed() < SHUTDOWN_IO_GRACE {
            match (&slot.pipe).read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn write_response(pipe: &mut &PipeInstance, response: &Response) -> Result<()> {
    let json = serde_json::to_vec(response)?;
    if json.len() > MAX_MESSAGE_SIZE {
        bail!("Response too large");
    }
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
    frame.extend_from_slice(&json);
    pipe.write_all(&frame)?;
    Ok(())
}
