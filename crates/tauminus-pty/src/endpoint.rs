// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's end of the `tauminus` command (#1187): a Unix socket or a named
//! pipe that only this user can reach, one request and one reply on each
//! connection. A caller can hold up neither the others nor the app's memory:
//! connections, their lines and their waits for one are all bounded.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauminus_app::ports::BoxFuture;
use tauminus_domain::SessionId;
use tauminus_domain::agent_call_wire::{Call, CallError, ErrorCode, MAX_LINE, Reply};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tracing::warn;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
mod wire;

#[cfg(unix)]
use unix as system;
#[cfg(unix)]
pub use unix::launch_folder;
#[cfg(windows)]
use windows as system;

/// How long a start waits for the app before it to give its place up.
const HANDOVER: Duration = Duration::from_secs(2);

/// Answers the requests that arrive.
pub trait CallHandler: Send + Sync + 'static {
    /// Answers `call` of the terminal `caller`, which the request names and
    /// the handler has still to look up. The future is dropped when the caller
    /// goes away first.
    fn call(&self, caller: SessionId, call: Call) -> BoxFuture<'_, Result<Reply, CallError>>;
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    /// For a whole request line.
    request: Duration,
    /// For the caller to take the reply and close.
    reply: Duration,
    connections: usize,
}

const LIMITS: Limits = Limits {
    request: Duration::from_secs(5),
    reply: Duration::from_secs(10),
    // High, because every agent that waits holds one for up to 50 s, and terminals have no limit.
    connections: 512,
};

/// A socket or pipe that listens and has yet to be served.
pub struct Endpoint {
    address: String,
    listener: system::Listener,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint").finish_non_exhaustive()
    }
}

impl Endpoint {
    /// Listens where terminals that outlive the app find it again. On Unix the
    /// socket is below `home` and its name comes from `data`. On Windows the
    /// pipe has a random name that a file in `data` keeps. Call it inside a
    /// tokio runtime. It waits a moment for an app that is just exiting.
    ///
    /// # Errors
    /// When the socket or pipe cannot be made private to this user, or
    /// something else has its place.
    pub fn bind(home: &Path, data: &Path) -> io::Result<Self> {
        let started = Instant::now();
        loop {
            match system::bind(home, data) {
                // An update starts the new app just before the old one exits.
                Err(error)
                    if error.kind() == io::ErrorKind::AddrInUse && started.elapsed() < HANDOVER =>
                {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "the app is starting, and nothing else runs yet"
                    )]
                    std::thread::sleep(Duration::from_millis(50));
                }
                bound => return bound.map(|(address, listener)| Self { address, listener }),
            }
        }
    }

    /// What a terminal's `TAUMINUS_ENDPOINT` says.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Answers until the future is dropped.
    pub async fn serve(self, handler: Arc<dyn CallHandler>) {
        self.serve_within(handler, LIMITS).await;
    }

    async fn serve_within(self, handler: Arc<dyn CallHandler>, limits: Limits) {
        let slots = Arc::new(Semaphore::new(limits.connections));
        let mut listener = self.listener;
        loop {
            let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                return;
            };
            match listener.accept().await {
                Ok(stream) => {
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let mut stream = stream;
                        converse(&mut stream, &*handler, limits).await;
                        system::hang_up(&stream);
                        drop(slot);
                    });
                }
                Err(error) => {
                    warn!(%error, "a tauminus command was not received");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

/// How a request arrived.
enum Line {
    Whole(Vec<u8>),
    TooLong,
    /// The caller closed before the LF.
    Cut,
    /// The caller said nothing at all.
    Nothing,
}

/// Reads up to the first LF, and never keeps more than [`MAX_LINE`] bytes and
/// one read.
async fn read_line(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(if line.is_empty() {
                Line::Nothing
            } else {
                Line::Cut
            });
        }
        if let Some(end) = chunk[..read].iter().position(|&byte| byte == b'\n') {
            line.extend_from_slice(&chunk[..=end]);
            return Ok(if line.len() > MAX_LINE {
                Line::TooLong
            } else {
                Line::Whole(line)
            });
        }
        line.extend_from_slice(&chunk[..read]);
        // The LF has no room any more.
        if line.len() >= MAX_LINE {
            return Ok(Line::TooLong);
        }
    }
}

/// One connection: a request, its reply, and the end.
async fn converse(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    handler: &dyn CallHandler,
    limits: Limits,
) {
    let Ok(Ok(request)) = timeout(limits.request, read_line(stream)).await else {
        return;
    };
    let too_large = |what: &str| {
        Err(CallError::new(
            ErrorCode::TooLarge,
            format!("The {what} is over 1 MiB."),
        ))
    };
    let reply = match request {
        Line::Whole(line) => match wire::decode(&line) {
            Ok((caller, call)) => {
                // A wait holds its connection for a while, not its request.
                drop(line);
                let mut more = [0];
                tokio::select! {
                    reply = handler.call(caller, call) => reply,
                    // It gave up, or says more than its one request.
                    _ = stream.read(&mut more) => return,
                }
            }
            Err(error) => Err(error),
        },
        Line::TooLong => too_large("request"),
        Line::Cut => Err(CallError::new(
            ErrorCode::Invalid,
            "The request has no line end.",
        )),
        Line::Nothing => return,
    };
    let mut bytes = wire::encode(&reply);
    if bytes.len() > MAX_LINE {
        bytes = wire::encode(&too_large("reply"));
    }
    let _ = timeout(limits.reply, send(stream, &bytes)).await;
}

/// Writes the reply, then reads until the caller closes. Closing first could
/// lose what it has not read yet, or cut it off while it still writes.
async fn send(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), reply: &[u8]) -> io::Result<()> {
    stream.write_all(reply).await?;
    stream.flush().await?;
    let mut rest = [0; 4096];
    while stream.read(&mut rest).await? != 0 {}
    Ok(())
}

#[cfg(test)]
mod tests;
