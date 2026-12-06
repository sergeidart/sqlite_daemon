use crate::protocol::{Request, Response};
use crate::router::Router;
use anyhow::{bail, Result};
use std::future::Future;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;
use tracing::{debug, info, warn};

const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;
const SHUTDOWN_IO_GRACE: Duration = Duration::from_secs(2);

#[cfg(windows)]
pub async fn run_server(pipe_name: &str, router: Router) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    info!(pipe_name, "IPC server listening");
    serve(router, || async {
        let pipe = ServerOptions::new()
            .first_pipe_instance(false)
            .create(pipe_name)?;
        pipe.connect().await?;
        Ok(pipe)
    })
    .await
}

#[cfg(unix)]
pub async fn run_server(pipe_name: &str, router: Router) -> Result<()> {
    use tokio::net::UnixListener;

    let _ = std::fs::remove_file(pipe_name);
    let listener = Arc::new(UnixListener::bind(pipe_name)?);
    info!(pipe_name, "IPC server listening");
    let result = serve(router, move || {
        let listener = listener.clone();
        async move { Ok(listener.accept().await?.0) }
    })
    .await;
    let _ = std::fs::remove_file(pipe_name);
    result
}

async fn serve<S, F>(router: Router, mut accept: impl FnMut() -> F) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = Result<S>>,
{
    let router = Arc::new(router);
    let (stopping, mut stop) = watch::channel(false);
    let mut clients = JoinSet::new();
    let mut requester = None;

    let listener_result = loop {
        tokio::select! {
            biased;
            _ = wait_until_stopping(&mut stop) => break Ok(()),
            Some(done) = clients.join_next(), if !clients.is_empty() => {
                if let Some(stream) = shutdown_requester(done) {
                    requester = Some(stream);
                    break Ok(());
                }
            }
            connected = accept() => match connected {
                Ok(stream) => {
                    clients.spawn(handle_connection(stream, router.clone(), stopping.clone()));
                }
                Err(error) => break Err(error),
            }
        }
    };

    // Cancel the outstanding accept and idle frame readers. Handlers that
    // already admitted a request finish it while their worker still exists.
    drop(accept);
    stopping.send_replace(true);
    while let Some(done) = clients.join_next().await {
        if let Some(stream) = shutdown_requester(done) {
            requester = Some(stream);
        }
    }

    let drained = router.drain().await;
    if let Some(mut stream) = requester {
        let response = match &drained {
            Ok(()) => Response::ok_shutdown(),
            Err(error) => Response::error(format!("Failed to drain database workers: {error}")),
        };
        let sent = timeout(SHUTDOWN_IO_GRACE, async {
            write_response(&mut stream, &response).await?;
            // Keep the pipe open while the client reads the acknowledgment.
            let _ = stream.read_u8().await;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            debug!("Shutdown reply connection did not complete");
        }
    }

    listener_result?;
    drained
}

fn shutdown_requester<S>(done: Result<Result<Option<S>>, JoinError>) -> Option<S> {
    match done {
        Ok(Ok(requester)) => requester,
        Ok(Err(error)) => {
            debug!(%error, "Connection handler error");
            None
        }
        Err(error) => {
            warn!(%error, "Connection task failed");
            None
        }
    }
}

async fn handle_connection<S>(
    mut stream: S,
    router: Arc<Router>,
    stopping: watch::Sender<bool>,
) -> Result<Option<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stop = stopping.subscribe();
    loop {
        let frame = tokio::select! {
            biased;
            // A client that has sent nothing or only part of a frame never
            // keeps shutdown waiting for more input.
            _ = wait_until_stopping(&mut stop) => return Ok(None),
            frame = read_frame(&mut stream) => frame?,
        };
        let Some(frame) = frame else { return Ok(None) };
        if *stop.borrow() {
            return Ok(None);
        }

        let response = match serde_json::from_slice(&frame) {
            Ok(Request::Shutdown) => {
                if stopping.send_if_modified(|value| !std::mem::replace(value, true)) {
                    info!("Shutdown accepted; draining admitted requests");
                    return Ok(Some(stream));
                }
                return Ok(None);
            }
            Ok(request) => {
                debug!(?request, "Received request");
                router.route_request(request).await
            }
            Err(error) => Response::error(format!("Invalid request: {error}")),
        };
        let mut send = std::pin::pin!(write_response(&mut stream, &response));
        tokio::select! {
            result = &mut send => result?,
            _ = wait_until_stopping(&mut stop) => {
                // Keep polling the same write, including any bytes already
                // sent. A client that stops reading cannot prevent exit.
                timeout(SHUTDOWN_IO_GRACE, &mut send).await??;
            }
        }
    }
}

async fn wait_until_stopping(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

async fn read_frame<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Option<Vec<u8>>> {
    let length = match stream.read_u32_le().await {
        Ok(length) => length as usize,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if length > MAX_MESSAGE_SIZE {
        bail!("Message too large: {length}");
    }
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame).await?;
    Ok(Some(frame))
}

async fn write_response<S: AsyncWrite + Unpin>(stream: &mut S, response: &Response) -> Result<()> {
    let json = serde_json::to_vec(response)?;
    if json.len() > MAX_MESSAGE_SIZE {
        bail!("Response too large");
    }
    stream.write_u32_le(json.len() as u32).await?;
    stream.write_all(&json).await?;
    stream.flush().await?;
    Ok(())
}
