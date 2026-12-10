// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only session transport for a host that has provisioned peer certificates.
//! The host owns its listener and assigns grants locally. TLS authenticates both
//! ends. The client's only request is the host-issued runtime instance followed
//! by its big-endian session number. The response is a length-prefixed tail and
//! live chunks. A quiet or blocked subscription expires; its grant can reconnect.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauminus_app::{DeviceAccess, DeviceAuthorizer, RECENT_OUTPUT, SessionManager};
use tauminus_domain::SessionId;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
    sync::{Semaphore, watch},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        ClientConfig, RootCertStore, ServerConfig,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName},
        server::WebPkiClientVerifier,
        version::TLS13,
    },
};

const PROTOCOL: &[u8] = b"tauminus.watch.v2";
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PEER_WATCHES: usize = 4;

/// Issued by the trusted host when it grants access. Keep both fields when
/// reconnecting: session numbers start over when the session manager restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchTarget {
    pub instance: [u8; 16],
    pub session: SessionId,
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "watch unavailable")
}

type Grants = HashMap<SessionId, Arc<watch::Sender<bool>>>;

#[derive(Debug)]
struct Active {
    peer: Vec<u8>,
    session: SessionId,
    revoked: Arc<watch::Sender<bool>>,
}

#[derive(Debug, Default)]
struct Registry {
    peers: HashMap<Vec<u8>, Grants>,
    bindings: HashMap<u64, Active>,
    next: u64,
}

#[derive(Debug, Default)]
struct Rights(Mutex<Registry>);

impl Rights {
    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn bind(self: &Arc<Self>, peer: &[u8], session: SessionId) -> io::Result<Binding> {
        let mut registry = self.lock();
        let grant = registry
            .peers
            .get(peer)
            .and_then(|s| s.get(&session))
            .cloned()
            .ok_or_else(denied)?;
        if registry
            .bindings
            .values()
            .filter(|b| b.peer == peer)
            .count()
            >= MAX_PEER_WATCHES
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "device watch capacity reached",
            ));
        }
        let id = registry.next.checked_add(1).ok_or_else(denied)?;
        registry.next = id;
        let revoked = grant.subscribe();
        registry.bindings.insert(
            id,
            Active {
                peer: peer.to_vec(),
                session,
                revoked: grant,
            },
        );
        Ok(Binding {
            rights: Arc::clone(self),
            id,
            revoked,
        })
    }
}

impl DeviceAuthorizer for Rights {
    fn with_access(
        &self,
        connection: u64,
        session: SessionId,
        visit: &mut dyn FnMut(DeviceAccess),
    ) {
        let registry = self.lock();
        if let Some(binding) = registry.bindings.get(&connection)
            && binding.session == session
            && !*binding.revoked.borrow()
        {
            visit(DeviceAccess::Watch);
        }
    }
}

struct Binding {
    rights: Arc<Rights>,
    id: u64,
    revoked: watch::Receiver<bool>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.rights.lock().bindings.remove(&self.id);
    }
}

/// Opt-in acceptor. The caller supplies a private trust store for client
/// certificates and its own TLS identity, then serves already accepted sockets.
#[derive(Clone)]
pub struct WatchHost {
    tls: TlsAcceptor,
    rights: Arc<Rights>,
    sessions: Arc<SessionManager>,
    capacity: Arc<Semaphore>,
    instance: [u8; 16],
    idle_timeout: Duration,
}

impl std::fmt::Debug for WatchHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchHost").finish_non_exhaustive()
    }
}

impl WatchHost {
    pub fn install(
        sessions: Arc<SessionManager>,
        client_roots: RootCertStore,
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> io::Result<Self> {
        let crypto = Arc::new(ring::default_provider());
        // TLS authenticates a host across restarts. This fresh identifier binds
        // grants to this installation of the live session manager on that host.
        let mut instance = [0; 16];
        crypto
            .secure_random
            .fill(&mut instance)
            .map_err(|_| io::Error::other("runtime identity unavailable"))?;
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(client_roots),
            Arc::clone(&crypto),
        )
        .build()
        .map_err(io::Error::other)?;
        let mut tls = ServerConfig::builder_with_provider(crypto)
            .with_protocol_versions(&[&TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .map_err(io::Error::other)?;
        tls.alpn_protocols = vec![PROTOCOL.to_vec()];
        tls.send_tls13_tickets = 0;
        let rights = Arc::new(Rights::default());
        sessions
            .set_device_authorizer(rights.clone())
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "session authorizer already installed",
                )
            })?;
        Ok(Self {
            tls: TlsAcceptor::from(Arc::new(tls)),
            rights,
            sessions,
            capacity: Arc::new(Semaphore::new(32)),
            instance,
            idle_timeout: IDLE_TIMEOUT,
        })
    }

    /// A trusted host action permits this exact leaf to watch one live session.
    pub fn allow(&self, peer: &CertificateDer<'_>, session: SessionId) -> io::Result<WatchTarget> {
        self.sessions.meta(session).map_err(|_| denied())?;
        self.rights
            .lock()
            .peers
            .entry(peer.as_ref().to_vec())
            .or_default()
            .entry(session)
            .or_insert_with(|| Arc::new(watch::channel(false).0));
        Ok(WatchTarget {
            instance: self.instance,
            session,
        })
    }

    /// Remove every grant for this device. Returning means the old subscriptions
    /// and their sockets are dropped, including a view waiting on a quiet session.
    pub async fn revoke(&self, peer: &CertificateDer<'_>) {
        let grants: Vec<_> = {
            let mut registry = self.rights.lock();
            registry.peers.remove(peer.as_ref());
            // Include bindings a concurrent revoke has already signalled: every
            // caller waits for the old sockets to drop, even on a repeated revoke.
            registry
                .bindings
                .values()
                .filter(|b| b.peer == peer.as_ref())
                .map(|b| {
                    b.revoked.send_replace(true);
                    Arc::clone(&b.revoked)
                })
                .collect()
        };
        for grant in grants {
            grant.closed().await;
        }
    }

    pub async fn serve(&self, socket: TcpStream) -> io::Result<()> {
        let _slot = self
            .capacity
            .try_acquire()
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "watch capacity reached"))?;
        let (socket, session) = timeout(HELLO_TIMEOUT, async {
            let mut socket = self.tls.accept(socket).await?;
            if socket.get_ref().1.alpn_protocol() != Some(PROTOCOL) {
                return Err(denied());
            }
            let mut instance = [0; 16];
            socket.read_exact(&mut instance).await?;
            if instance != self.instance {
                return Err(denied());
            }
            let session = SessionId::new(socket.read_u64().await?);
            Ok((socket, session))
        })
        .await??;
        let peer = socket
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .ok_or_else(denied)?;
        let mut binding = self.rights.bind(peer.as_ref(), session)?;
        // Drop the socket before the binding's revocation receiver, including
        // on external task cancellation and on a denied or failed attachment.
        let mut socket = socket;
        let (tail, mut view) = self
            .sessions
            .attach_authorized_device(binding.id, session)
            .map_err(|_| denied())?;
        let (mut input, mut output) = tokio::io::split(&mut socket);
        let mut unexpected = [0];
        tokio::select! {
            biased;
            _ = binding.revoked.changed() => Err(denied()),
            received = input.read(&mut unexpected) => match received? {
                0 => Ok(()),
                _ => Err(io::Error::new(io::ErrorKind::InvalidData, "watch accepts no further requests")),
            },
            result = async {
                timeout(self.idle_timeout, frame(&mut output, &tail)).await??;
                loop {
                    let bytes = timeout(self.idle_timeout, view.next_output()).await?.map_err(io::Error::other)?;
                    for chunk in bytes.chunks(RECENT_OUTPUT) {
                        timeout(self.idle_timeout, frame(&mut output, chunk)).await??;
                    }
                }
            } => result,
        }
    }
}

async fn frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    writer.write_u32(len).await?;
    writer.write_all(bytes).await?;
    writer.flush().await
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let len = reader.read_u32().await? as usize;
    if len > RECENT_OUTPUT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized watch frame",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// The client verifies the host certificate and DNS name and proves possession
/// of its own certificate's key. The returned connection has no input methods.
pub struct WatchOutput(tokio_rustls::client::TlsStream<TcpStream>);

impl std::fmt::Debug for WatchOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchOutput").finish_non_exhaustive()
    }
}

impl WatchOutput {
    pub async fn connect(
        socket: TcpStream,
        host: ServerName<'static>,
        host_roots: RootCertStore,
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        target: WatchTarget,
    ) -> io::Result<(Vec<u8>, Self)> {
        let mut tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_protocol_versions(&[&TLS13])
            .map_err(io::Error::other)?
            .with_root_certificates(host_roots)
            .with_client_auth_cert(chain, key)
            .map_err(io::Error::other)?;
        tls.alpn_protocols = vec![PROTOCOL.to_vec()];
        timeout(HELLO_TIMEOUT, async {
            let mut stream = TlsConnector::from(Arc::new(tls))
                .connect(host, socket)
                .await?;
            if stream.get_ref().1.alpn_protocol() != Some(PROTOCOL) {
                return Err(denied());
            }
            stream.write_all(&target.instance).await?;
            stream.write_u64(target.session.get()).await?;
            stream.flush().await?;
            let tail = read_frame(&mut stream).await?;
            Ok((tail, Self(stream)))
        })
        .await?
    }

    /// Cancelling a partially read frame requires dropping and reconnecting this view.
    pub async fn next_chunk(&mut self) -> io::Result<Vec<u8>> {
        read_frame(&mut self.0).await
    }
}

#[cfg(test)]
mod tests;
