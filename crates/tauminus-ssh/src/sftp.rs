// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! SFTP on a channel of a [`Connection`], with russh-sftp's raw session.
//!
//! Its higher-level `read_dir` gathers a whole directory with no bound,
//! re-collecting at every batch, so listings use the raw requests with a
//! cap. Transfers keep requests going, as many bytes as about five
//! seconds of their own measured rate (see [`Pace`]), and take replies in
//! offset order; a short read asks again for the rest,
//! and only `SSH_FX_EOF` ends a file. Every name and size the server sends
//! is data: the rules for what may become a local file are in the domain.

mod project_fs;
mod transfer;

pub use project_fs::SftpProjectFs;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as RawError;
use russh_sftp::protocol::{FileAttributes, FileType, StatusCode};
use tauminus_app::ports::{
    BoxFuture, ConnectError, Download, EntryKind, HostCopy, RemoteEntry, RemoteMetadata,
    RemoteRead, RemoteWrite, SftpError, SftpPort, TransferJob, TransferProgress, Upload,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

use crate::connection::Connection;
use crate::protocol;

/// Most names one listing examines, excluding the first "." and "..".
pub(crate) const MAX_ENTRIES: usize = 100_000;
/// Most bytes of names one listing examines, with the same exclusions.
const MAX_NAME_BYTES: usize = 32 * 1024 * 1024;
/// Longest name kept in a listing.
const MAX_NAME: usize = 4096;
/// Replies in a row with no entries before a listing gives up: a server
/// that never says it is done must not keep it going.
const MAX_EMPTY_BATCHES: usize = 16;
/// Bytes asked for by each read or carried by each write when the server
/// says nothing of its limits.
pub(crate) const CHUNK: u32 = 64 * 1024;
/// The largest request size taken from a server's `limits@openssh.com`.
const MAX_CHUNK: u32 = 256 * 1024;
/// The smallest: the SFTP draft has servers take 34 000-byte packets, so
/// a smaller limit is a server trying to multiply requests.
pub(crate) const MIN_CHUNK: u32 = 4096;
/// READDIR requests kept in flight: a listing of n entries takes about
/// n / batch / 16 round trips.
const LIST_AHEAD: usize = 64;
/// Seconds a request may wait for its reply.
const REQUEST_TIMEOUT: u64 = 30;

const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// One SFTP session. It holds a lease on its connection. Cloning shares
/// the session: the ends of a host-to-host copy hold one each.
#[derive(Clone)]
pub(crate) struct Sftp {
    raw: Arc<RawSftpSession>,
    invalid_names: InvalidNames,
    closed_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    posix_rename: bool,
    fsync: bool,
    /// The read and write sizes the server allows, at most [`MAX_CHUNK`].
    read_len: u32,
    write_len: u32,
    /// Transfers running on this session, for [`transfer::Pace`].
    active: Arc<std::sync::atomic::AtomicUsize>,
    _connection: Option<Arc<Connection>>,
}

struct MonitoredStream<S> {
    stream: S,
    closed: watch::Sender<bool>,
    names: NamePackets,
}

// russh-sftp decodes NAME strings lossily. Record only replies whose decoded
// filenames cannot be used directly. Each invalid name carries its original
// byte length. An empty vector rejects the whole reply.
type NameLengths = Vec<Option<u32>>;
type InvalidNames = Arc<Mutex<HashMap<u32, NameLengths>>>;
const MAX_NAME_PACKET: usize = 32 * 1024 * 1024;
const MAX_INVALID_REPLIES: usize = 256;
const MAX_INVALID_FLAGS: usize = 4 * 1024 * 1024;

struct NamePackets {
    invalid: InvalidNames,
    header: [u8; 5],
    header_len: usize,
    remaining: usize,
    capture: usize,
    oversized: bool,
    payload: Vec<u8>,
}

impl NamePackets {
    fn new(invalid: InvalidNames) -> Self {
        Self {
            invalid,
            header: [0; 5],
            header_len: 0,
            remaining: 0,
            capture: 0,
            oversized: false,
            payload: Vec::new(),
        }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.header_len < self.header.len() {
                let count = bytes.len().min(self.header.len() - self.header_len);
                let (header, tail) = bytes.split_at(count);
                self.header[self.header_len..self.header_len + count].copy_from_slice(header);
                self.header_len += count;
                bytes = tail;
                if self.header_len < self.header.len() {
                    break;
                }
                let length = u32::from_be_bytes(self.header[..4].try_into().expect("length prefix"))
                    as usize;
                self.remaining = length.checked_sub(1).ok_or_else(invalid_name_stream)?;
                self.oversized = length > MAX_NAME_PACKET;
                self.capture = if self.header[4] == 104 {
                    if self.oversized { 4 } else { self.remaining }
                } else {
                    0
                };
            }
            let count = bytes.len().min(self.remaining);
            let (body, tail) = bytes.split_at(count);
            let capture = count.min(self.capture);
            self.payload.extend_from_slice(&body[..capture]);
            self.capture -= capture;
            self.remaining -= count;
            bytes = tail;
            if self.remaining == 0 {
                if self.header[4] == 104 {
                    self.finish()?;
                }
                self.header_len = 0;
                self.payload.clear();
            }
        }
        Ok(())
    }

    fn finish(&self) -> io::Result<()> {
        let mut body = self.payload.as_slice();
        let id = wire_u32(&mut body).ok_or_else(invalid_name_stream)?;
        let flags = if self.oversized {
            None
        } else {
            invalid_name_flags(body)
        };
        match flags {
            Some(flags) if flags.iter().all(Option::is_none) => Ok(()),
            flags => {
                let flags = flags.unwrap_or_default();
                let mut pending = self.invalid.lock().map_err(|_| invalid_name_stream())?;
                let total = pending.values().map(Vec::len).sum::<usize>();
                if pending.len() >= MAX_INVALID_REPLIES
                    || (total + flags.len()) * size_of::<Option<u32>>() > MAX_INVALID_FLAGS
                {
                    // Closing the session preserves fail-closed behavior even if
                    // invalid replies arrive faster than callers consume them.
                    return Err(invalid_name_stream());
                }
                pending
                    .entry(id)
                    .and_modify(|previous| *previous = Vec::new())
                    .or_insert(flags);
                Ok(())
            }
        }
    }
}

fn invalid_name_stream() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "cannot validate SFTP names")
}

fn wire_u32(bytes: &mut &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.split_off(..4)?.first_chunk()?))
}

fn wire_string<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let count = wire_u32(bytes)? as usize;
    bytes.split_off(..count)
}

fn invalid_name_flags(mut bytes: &[u8]) -> Option<NameLengths> {
    let count = wire_u32(&mut bytes)? as usize;
    if count > bytes.len() / 12 {
        return None;
    }
    let mut invalid = Vec::with_capacity(count);
    for _ in 0..count {
        let name = wire_string(&mut bytes)?;
        let len = u32::try_from(name.len()).ok()?;
        invalid.push(std::str::from_utf8(name).is_err().then_some(len));
        wire_string(&mut bytes)?; // longname is display-only
        let flags = wire_u32(&mut bytes)?;
        let fixed = (flags & 0x0b).count_ones() * 8 + (flags & 0x04).count_ones() * 4;
        bytes.split_off(..fixed as usize)?;
        if flags & 0x8000_0000 != 0 {
            let extended = wire_u32(&mut bytes)?;
            for _ in 0..extended {
                wire_string(&mut bytes)?;
                wire_string(&mut bytes)?;
            }
        }
    }
    bytes.is_empty().then_some(invalid)
}

fn invalid_wire_name(flags: Option<&[Option<u32>]>, index: usize) -> bool {
    flags.is_some_and(|flags| flags.get(index).is_none_or(Option::is_some))
}

impl<S> Drop for MonitoredStream<S> {
    fn drop(&mut self) {
        self.closed.send_replace(true);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for MonitoredStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let can_read = buf.remaining() > 0;
        let filled = buf.filled().len();
        let result = Pin::new(&mut this.stream).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(())))
            && let Err(error) = this.names.feed(&buf.filled()[filled..])
        {
            this.closed.send_replace(true);
            return Poll::Ready(Err(error));
        }
        if matches!(result, Poll::Ready(Err(_)))
            || (matches!(result, Poll::Ready(Ok(()))) && can_read && buf.filled().len() == filled)
        {
            this.closed.send_replace(true);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MonitoredStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_write(cx, buf);
        if matches!(result, Poll::Ready(Err(_))) {
            this.closed.send_replace(true);
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_flush(cx);
        if matches!(result, Poll::Ready(Err(_))) {
            this.closed.send_replace(true);
        }
        result
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.stream).poll_shutdown(cx);
        if result.is_ready() {
            this.closed.send_replace(true);
        }
        result
    }
}

impl std::fmt::Debug for Sftp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sftp").finish_non_exhaustive()
    }
}

pub(crate) async fn open(connection: Arc<Connection>) -> Result<Sftp, ConnectError> {
    let channel = connection
        .last()
        .channel_open_session()
        .await
        .map_err(protocol)?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(protocol)?;
    Sftp::from_stream(channel.into_stream(), Some(connection)).await
}

fn sftp_protocol(error: &RawError) -> ConnectError {
    let text: String = error.to_string().chars().take(512).collect();
    ConnectError::Protocol(format!("SFTP: {text}"))
}

/// The server's answer as an error the view can show. Its message is the
/// server's text; React shows it as text, and it is cut to 512 characters.
pub(crate) fn server_error(error: RawError) -> SftpError {
    match error {
        RawError::Status(status) => {
            let words: String = status.error_message.chars().take(512).collect();
            if words.trim().is_empty() {
                SftpError::Server(status.status_code.to_string())
            } else {
                SftpError::Server(words)
            }
        }
        // A request that waited past its time means the link is gone or
        // stalled: a transfer logs in again and resumes.
        RawError::IO(_) | RawError::UnexpectedBehavior(_) | RawError::Timeout => SftpError::Closed,
        other => SftpError::Server(other.to_string()),
    }
}

fn is_eof(error: &RawError) -> bool {
    matches!(error, RawError::Status(status) if status.status_code == StatusCode::Eof)
}

pub(crate) fn kind(attrs: &FileAttributes) -> EntryKind {
    if attrs.is_symlink() {
        EntryKind::Link
    } else if attrs.is_dir() {
        EntryKind::Dir
    } else if attrs.is_regular() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

fn snapshot_metadata(attrs: &FileAttributes) -> RemoteMetadata {
    RemoteMetadata {
        kind: match attrs.file_type() {
            FileType::Dir => EntryKind::Dir,
            FileType::File => EntryKind::File,
            FileType::Symlink => EntryKind::Link,
            FileType::Other => EntryKind::Other,
        },
        mode: attrs.permissions,
        owner: attrs.uid,
        len: attrs.size,
    }
}

pub(crate) fn entry(name: String, attrs: &FileAttributes) -> RemoteEntry {
    RemoteEntry {
        name,
        kind: kind(attrs),
        size: attrs.size.unwrap_or(0),
        modified: attrs.mtime.map(u64::from),
        mode: attrs.permissions.map(|p| p & 0o7777),
        uid: attrs.uid,
        gid: attrs.gid,
        owner: attrs.user.clone(),
        group: attrs.group.clone(),
    }
}

fn listed_entry(file: russh_sftp::protocol::File) -> RemoteEntry {
    let mut entry = entry(file.filename, &file.attrs);
    // The v3 attributes have numeric ids. OpenSSH puts the names in ls -l fields.
    let mut fields = file.longname.split_ascii_whitespace().skip(2);
    let owner = fields.next();
    let group = fields.next();
    if let (Some(owner), Some(group)) = (owner, group) {
        entry.owner.get_or_insert_with(|| owner.to_owned());
        entry.group.get_or_insert_with(|| group.to_owned());
    }
    entry
}

/// The last component of a remote path.
fn base_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// An SSH string: its length, then its bytes.
fn ssh_string(out: &mut Vec<u8>, text: &str) {
    let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

enum ListError {
    Raw(RawError),
    Closed,
    TooMany,
    NeverEnded,
}

impl From<ListError> for SftpError {
    fn from(error: ListError) -> Self {
        match error {
            ListError::Raw(error) => server_error(error),
            ListError::Closed => Self::Closed,
            ListError::TooMany => Self::TooMany(MAX_ENTRIES),
            ListError::NeverEnded => Self::Server("the listing never ended".into()),
        }
    }
}

impl Sftp {
    pub(crate) async fn from_stream(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        connection: Option<Arc<Connection>>,
    ) -> Result<Self, ConnectError> {
        let config = russh_sftp::client::Config {
            request_timeout_secs: REQUEST_TIMEOUT,
            ..russh_sftp::client::Config::default()
        };
        let (closed_tx, closed_rx) = watch::channel(false);
        let invalid_names = Arc::new(Mutex::new(HashMap::new()));
        let stream = MonitoredStream {
            stream,
            closed: closed_tx.clone(),
            names: NamePackets::new(Arc::clone(&invalid_names)),
        };
        let mut raw = RawSftpSession::new_with_config(stream, config);
        let version = raw.init().await.map_err(|e| sftp_protocol(&e))?;
        let has =
            |name: &str, value: &str| version.extensions.get(name).is_some_and(|v| v == value);
        let (mut read_len, mut write_len) = (CHUNK, CHUNK);
        if has(russh_sftp::extensions::LIMITS, "1") {
            let limits = raw.limits().await.map_err(|e| sftp_protocol(&e))?;
            let cap = |limit: u64| u32::try_from(limit).unwrap_or(MAX_CHUNK).min(MAX_CHUNK);
            if limits.max_read_len > 0 {
                read_len = cap(limits.max_read_len);
            }
            if limits.max_write_len > 0 {
                write_len = cap(limits.max_write_len);
            }
            raw.set_limits(limits.into());
        }
        Ok(Self {
            raw: Arc::new(raw),
            invalid_names,
            closed_tx,
            closed_rx,
            posix_rename: has(POSIX_RENAME, "1"),
            fsync: has(russh_sftp::extensions::FSYNC, "1"),
            read_len: read_len.max(MIN_CHUNK),
            write_len: write_len.max(MIN_CHUNK),
            active: Arc::default(),
            _connection: connection,
        })
    }

    fn is_open(&self) -> bool {
        !*self.closed_rx.borrow()
    }

    fn closed(&self) -> BoxFuture<'static, ()> {
        let mut closed = self.closed_rx.clone();
        Box::pin(async move {
            let _ = closed.wait_for(|closed| *closed).await;
        })
    }

    fn mark_closed(&self) {
        self.closed_tx.send_replace(true);
    }

    fn take_invalid_names(&self, id: u32) -> Option<NameLengths> {
        self.invalid_names
            .lock()
            .map_or_else(|_| Some(Vec::new()), |mut invalid| invalid.remove(&id))
    }

    async fn list_dir(&self, dir: &str) -> Result<Vec<RemoteEntry>, ListError> {
        let handle = self.raw.opendir(dir).await.map_err(ListError::Raw)?.handle;
        let result = self.read_entries(&handle).await;
        let _ = self.raw.close(handle).await;
        result
    }

    /// Stops sending READDIR at EOF, but collects any remaining name batches:
    /// the requests in flight may have reached the server in a different order.
    async fn read_entries(&self, handle: &str) -> Result<Vec<RemoteEntry>, ListError> {
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        let mut empty = 0;
        let mut seen = 0usize;
        let mut seen_dot = false;
        let mut seen_dotdot = false;
        let mut ahead: InFlight<Result<russh_sftp::protocol::Name, RawError>> = InFlight::new();
        let ask = || {
            let raw = Arc::clone(&self.raw);
            let handle = handle.to_owned();
            tokio::spawn(async move { raw.readdir(handle).await })
        };
        let mut ended = false;
        let mut outcome = Ok(());
        loop {
            while !ended && ahead.len() < LIST_AHEAD {
                ahead.push_back(ask());
            }
            let Some(next) = ahead.pop_front() else {
                break;
            };
            let reply = next.await.map_err(|_| ListError::Closed)?;
            let invalid = reply
                .as_ref()
                .ok()
                .and_then(|name| self.take_invalid_names(name.id));
            if outcome.is_err() {
                continue;
            }
            match reply {
                Ok(name) if name.files.is_empty() => {
                    empty += 1;
                    if !ended && empty == MAX_EMPTY_BATCHES {
                        outcome = Err(ListError::NeverEnded);
                        ended = true;
                    }
                }
                Ok(name) => {
                    empty = 0;
                    for (index, file) in name.files.into_iter().enumerate() {
                        let invalid_utf8 = invalid_wire_name(invalid.as_deref(), index);
                        if !invalid_utf8 && file.filename == "." && !seen_dot {
                            seen_dot = true;
                            continue;
                        }
                        if !invalid_utf8 && file.filename == ".." && !seen_dotdot {
                            seen_dotdot = true;
                            continue;
                        }
                        seen += 1;
                        let wire_len = invalid
                            .as_ref()
                            .and_then(|flags| flags.get(index).copied().flatten())
                            .map_or(file.filename.len(), |len| len as usize);
                        bytes = bytes.saturating_add(wire_len);
                        if seen > MAX_ENTRIES || bytes > MAX_NAME_BYTES {
                            outcome = Err(ListError::TooMany);
                            ended = true;
                            break;
                        }
                        if invalid_utf8
                            || file.filename.contains(['/', '\0'])
                            || file.filename == "."
                            || file.filename == ".."
                            || file.filename.len() > MAX_NAME
                        {
                            continue;
                        }
                        entries.push(listed_entry(file));
                    }
                }
                Err(error) if is_eof(&error) => ended = true,
                Err(_) if ended => {}
                Err(error) => {
                    outcome = Err(ListError::Raw(error));
                    ended = true;
                }
            }
        }
        outcome.map(|()| entries)
    }

    async fn stat_path(&self, path: &str) -> Result<RemoteEntry, SftpError> {
        let attrs = self.raw.stat(path).await.map_err(server_error)?.attrs;
        Ok(entry(base_name(path).to_owned(), &attrs))
    }

    async fn rename_over(&self, from: &str, to: &str) -> Result<(), SftpError> {
        if self.posix_rename {
            return self.posix_rename(from, to).await.map_err(server_error);
        }
        // SFTP 3's rename refuses an existing target: remove it first.
        if self.raw.lstat(to).await.is_ok() {
            self.raw.remove(to).await.map_err(server_error)?;
        }
        self.raw.rename(from, to).await.map_err(server_error)?;
        Ok(())
    }

    async fn posix_rename(&self, from: &str, to: &str) -> Result<(), RawError> {
        use russh_sftp::protocol::Packet;

        let mut data = Vec::with_capacity(from.len() + to.len() + 8);
        ssh_string(&mut data, from);
        ssh_string(&mut data, to);
        match self.raw.extended(POSIX_RENAME, data).await? {
            Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(()),
            Packet::Status(status) => Err(RawError::Status(status)),
            _ => Err(RawError::UnexpectedBehavior(
                "expected a rename status".into(),
            )),
        }
    }
}

impl SftpPort for Sftp {
    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        Box::pin(async move { self.list_dir(dir).await.map_err(Into::into) })
    }

    fn snapshot_metadata<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteMetadata>, SftpError>> {
        Box::pin(async move {
            match self.raw.lstat(path).await {
                Ok(attributes) => Ok(Some(snapshot_metadata(&attributes.attrs))),
                Err(RawError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(None)
                }
                Err(error) => Err(server_error(error)),
            }
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        Box::pin(self.stat_path(path))
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        Box::pin(async move {
            let name = self.raw.realpath(path).await.map_err(server_error)?;
            if invalid_wire_name(self.take_invalid_names(name.id).as_deref(), 0) {
                return Err(SftpError::Server("remote path is not valid UTF-8".into()));
            }
            name.files
                .into_iter()
                .next()
                .map(|file| file.filename)
                .ok_or_else(|| SftpError::Server("no path in the reply".into()))
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async move {
            self.raw
                .mkdir(path, FileAttributes::default())
                .await
                .map(drop)
                .map_err(server_error)
        })
    }

    fn remove_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async move { self.raw.remove(path).await.map(drop).map_err(server_error) })
    }

    fn remove_dir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async move { self.raw.rmdir(path).await.map(drop).map_err(server_error) })
    }

    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        // SFTP 3's rename refuses an existing target, so nothing is replaced.
        Box::pin(async move {
            self.raw
                .rename(from, to)
                .await
                .map(drop)
                .map_err(server_error)
        })
    }

    fn chmod<'a>(&'a self, path: &'a str, mode: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async move {
            let attrs = FileAttributes {
                permissions: Some(mode & 0o7777),
                ..FileAttributes::default()
            };
            self.raw
                .setstat(path, attrs)
                .await
                .map(drop)
                .map_err(server_error)
        })
    }

    fn download<'a>(
        &'a self,
        job: &'a Download,
        progress: watch::Sender<TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(transfer::download(self, job, progress, cancel))
    }

    fn upload<'a>(
        &'a self,
        job: &'a Upload,
        progress: watch::Sender<TransferProgress>,
        cancel: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(transfer::upload(self, job, progress, cancel))
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteRead>, SftpError>> {
        Box::pin(transfer::open_read(self.clone(), path))
    }

    fn open_write<'a>(
        &'a self,
        job: &'a HostCopy,
        source: &'a RemoteEntry,
    ) -> BoxFuture<'a, Result<Arc<dyn RemoteWrite>, SftpError>> {
        Box::pin(transfer::open_write(self.clone(), job, source))
    }

    fn resume_plan<'a>(
        &'a self,
        job: &'a TransferJob,
    ) -> BoxFuture<'a, Result<tauminus_domain::Start, SftpError>> {
        Box::pin(transfer::resume_plan(self, job))
    }

    fn discard<'a>(&'a self, job: &'a TransferJob) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(transfer::discard(self, job))
    }
}

/// Requests in flight, answered in the order they went out.
type InFlight<T> = VecDeque<tokio::task::JoinHandle<T>>;

#[cfg(test)]
pub(crate) async fn idle_test_peer(mut stream: tokio::io::DuplexStream) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Accept SSH_FXP_INIT and respond with SSH_FXP_VERSION (SFTP v3).
    let mut init = [0; 9];
    stream.read_exact(&mut init).await.unwrap();
    assert_eq!(init, [0, 0, 0, 5, 1, 0, 0, 0, 3]);
    stream
        .write_all(&[0, 0, 0, 5, 2, 0, 0, 0, 3])
        .await
        .unwrap();
    let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_names_and_ssh_strings() {
        assert_eq!(base_name("/srv/app/"), "app");
        assert_eq!(base_name("notes.txt"), "notes.txt");
        let mut out = Vec::new();
        ssh_string(&mut out, "ab");
        assert_eq!(out, [0, 0, 0, 2, b'a', b'b']);
    }
}
