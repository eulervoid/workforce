//! An iroh endpoint serving workforces: the device key is the endpoint key, and every protocol
//! but joining refuses endpoints that are not bound devices of a member, or were removed.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{
    ConnectError, ConnectingError, Connection, ConnectionError, RecvStream, SendStream,
    TransportErrorCode, presets,
};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use serde::{Deserialize, Serialize};
use wf_core::event::DeviceRemoved;
use wf_core::id::{SessionId, TaskId, WorkforceId};
use wf_core::identity::{DeviceKey, DeviceSigner, KeyError, Signed};
use wf_core::invite::{InviteCode, JoinRefusal};
use wf_core::removal::Standing;
use wf_core::session::CommentSnapshot;

use crate::admission::{Refusal, admit};
use crate::git::{self, GIT_ALPN, GitError, GitRequest, GitSource, read_git_request};
use crate::gossip::{GOSSIP_ALPN, HeadsTopic, topic_id};
use crate::join::{JOIN_ALPN, JoinFailure, JoinHandler, JoinRequest, Reservations, run_join};
use crate::log::{LogError, SyncLog};
use crate::query::{
    self, ChangesAnswer, ChangesRequest, DiffAnswer, DiffRequest, QUERY_ALPN, QueryError,
    QueryRequest, QuerySource, SnapshotRequest, TranscriptAnswer, TranscriptRequest, WorkAt,
    read_query,
};
use crate::sync::{IDLE_TIMEOUT, SYNC_ALPN, SyncError, SyncReport, initiate, read_open, respond};

/// Hole punching and address lookup can take a while.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Without those a connection works at once or not at all.
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const NOT_SERVED: u32 = 404;
const BUSY: u32 = 429;
pub(crate) const FAILED: u32 = 500;
const DONE: u32 = 0;
/// The TLS alert `no_application_protocol` (RFC 7301): the peer speaks none of the protocols it
/// was dialed for.
const NO_APPLICATION_PROTOCOL: u8 = 120;

/// The error of some other layer, kept as the source of a [`NetError`].
pub type SourceError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("could not start the network endpoint")]
    Bind(#[source] SourceError),
    #[error("could not reach {peer}")]
    Connect {
        peer: String,
        #[source]
        source: SourceError,
    },
    /// The peer answered, but does not speak this version of the protocol.
    #[error("{peer} runs another version of wf, which does not speak `{protocol}`")]
    OtherVersion { peer: String, protocol: String },
    /// The peer refuses this device, as it was removed. Whoever acts on it checks first that
    /// `removal` shows it ([`State::shows_removal`](wf_core::state::State::shows_removal)).
    #[error("{peer} says that this device was removed from the workforce")]
    Removed {
        peer: String,
        removal: Box<Signed<DeviceRemoved>>,
    },
    #[error("the key of the device is not valid, so it cannot be dialed")]
    InvalidDevice(#[source] KeyError),
    #[error("sync with {peer} failed")]
    Sync {
        peer: String,
        #[source]
        source: SyncError,
    },
    #[error("asking {peer} about a session failed")]
    Query {
        peer: String,
        #[source]
        source: QueryError,
    },
    #[error("fetching from {peer} failed")]
    Git {
        peer: String,
        #[source]
        source: GitError,
    },
    #[error("gossip failed")]
    Gossip(#[source] SourceError),
    #[error("workforce {0} is not served here")]
    NotServed(WorkforceId),
    #[error("{peer} refused the join: {reason}")]
    JoinRefused { peer: String, reason: JoinRefusal },
    #[error("joining through {peer} failed")]
    Join {
        peer: String,
        #[source]
        source: SourceError,
    },
    #[error("could not sign the request to join")]
    JoinProof(#[source] SourceError),
    #[error("could not write the events of the new device")]
    JoinAuthoring(#[source] SourceError),
}

/// How the endpoint finds and reaches its peers.
#[derive(Clone, Debug, Default)]
pub enum Network {
    /// Relay servers and address lookup from n0, or the given relay instead of theirs.
    #[default]
    Internet,
    InternetWithRelay(RelayUrl),
    /// Direct connections to the addresses given only: no relay, no address lookup.
    Direct,
}

/// How the traffic of a connection travels. A connection may start relayed and become direct once
/// hole punching has worked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// Straight to an address of the peer.
    Direct,
    /// Through a relay server, encrypted end to end.
    Relayed,
}

impl Route {
    /// The route `connection` sends on right now, if it has settled on one.
    fn of(connection: &Connection) -> Option<Self> {
        connection
            .paths()
            .iter()
            .find(|path| path.is_selected())
            .and_then(|path| Self::to(path.remote_addr()))
    }

    fn to(address: &TransportAddr) -> Option<Self> {
        match address {
            TransportAddr::Ip(_) => Some(Self::Direct),
            TransportAddr::Relay(_) => Some(Self::Relayed),
            // No endpoint here has a custom transport; the wildcard is for kinds iroh may add.
            TransportAddr::Custom(_) | _ => None,
        }
    }
}

/// One sync with a peer: what it changed here, and how it travelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exchange {
    pub report: SyncReport,
    /// The route when the sync ended.
    pub route: Option<Route>,
}

/// Waits for the peer to close the connection, which tells us it has read what we sent. A peer
/// that never does is let go of after [`IDLE_TIMEOUT`].
pub(crate) async fn linger(connection: &Connection) {
    let _ = tokio::time::timeout(IDLE_TIMEOUT, connection.closed()).await;
}

#[derive(Debug, thiserror::Error)]
#[error("timed out")]
struct TimedOut;

/// Closes a connection whose peer could not be checked because the log could not be read: the
/// peer is not told that it is no member.
fn close_unreadable(connection: &Connection, error: LogError) -> AcceptError {
    connection.close(FAILED.into(), b"log unreadable");
    AcceptError::from_err(error)
}

fn connect_error(peer: &str, source: impl Into<SourceError>) -> NetError {
    NetError::Connect {
        peer: peer.to_string(),
        source: source.into(),
    }
}

/// Why something over `connection` failed: `error`, unless `peer` closed it to say that this device
/// was removed.
fn failed_over(connection: &Connection, peer: &str, error: NetError) -> NetError {
    match Refusal::received(connection) {
        Some(Refusal::Removed(removal)) => NetError::Removed {
            peer: peer.to_string(),
            removal: Box::new(removal),
        },
        Some(Refusal::NotAMember) | None => error,
    }
}

/// Whether the peer ended the handshake because it does not speak the protocol it was dialed for.
fn speaks_another_version(error: &ConnectError) -> bool {
    let (ConnectError::Connecting {
        source: ConnectingError::ConnectionError { source, .. },
        ..
    }
    | ConnectError::Connection { source, .. }) = error
    else {
        return false;
    };
    matches!(source, ConnectionError::ConnectionClosed(close)
        if close.error_code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL))
}

/// Where to dial a device. Fails for a key that is no valid public key: one from an invite code
/// or the log is not checked when it is read.
pub fn endpoint_id(device: DeviceKey) -> Result<EndpointId, NetError> {
    EndpointId::from_bytes(device.as_bytes())
        .map_err(|_| NetError::InvalidDevice(KeyError::Malformed))
}

/// The devices that can be dialed: one with an invalid key does not keep the others apart.
pub(crate) fn endpoint_ids(devices: &[DeviceKey]) -> Vec<EndpointId> {
    devices
        .iter()
        .filter_map(|device| endpoint_id(*device).ok())
        .collect()
}

pub fn device_key(endpoint: EndpointId) -> DeviceKey {
    DeviceKey::from_bytes(endpoint.as_bytes()).expect("an endpoint id is a valid device key")
}

/// The workforces this endpoint serves, by id.
pub(crate) struct Registry<L>(Arc<RwLock<BTreeMap<WorkforceId, L>>>);

impl<L> Clone for Registry<L> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<L: SyncLog + Clone> Registry<L> {
    fn new() -> Self {
        Self(Arc::new(RwLock::new(BTreeMap::new())))
    }

    fn insert(&self, workforce: WorkforceId, log: L) {
        self.0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(workforce, log);
    }

    pub(crate) fn get(&self, workforce: &WorkforceId) -> Option<L> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(workforce)
            .cloned()
    }

    fn logs(&self) -> Vec<L> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Whether a workforce served here answers the device.
    pub(crate) async fn is_member(&self, device: DeviceKey) -> Result<bool, LogError> {
        self.any(device, |standing| match standing {
            Standing::Bound => true,
            Standing::Removed(_) | Standing::Unknown => false,
        })
        .await
    }

    /// Whether the device is or was bound in any workforce served here. One that was removed may
    /// still name the workforce it asks for, to be told so.
    async fn has_heard_of(&self, device: DeviceKey) -> Result<bool, LogError> {
        self.any(device, |standing| match standing {
            Standing::Bound | Standing::Removed(_) => true,
            Standing::Unknown => false,
        })
        .await
    }

    /// Whether the standing of the device in any workforce served here `matches`. A log that
    /// cannot be read is an error, not a no, unless another log says yes.
    async fn any(
        &self,
        device: DeviceKey,
        matches: impl Fn(&Standing) -> bool,
    ) -> Result<bool, LogError> {
        let mut unreadable = None;
        for log in self.logs() {
            match log.standing_of(device).await {
                Ok(standing) if matches(&standing) => return Ok(true),
                Ok(_) => {}
                Err(error) => unreadable = Some(error),
            }
        }
        unreadable.map_or(Ok(false), Err)
    }
}

struct SyncHandler<L>(Registry<L>);

impl<L> std::fmt::Debug for SyncHandler<L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SyncHandler")
    }
}

impl<L: SyncLog + Clone + 'static> ProtocolHandler for SyncHandler<L> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = device_key(connection.remote_id());
        match self.0.has_heard_of(remote).await {
            Ok(true) => {}
            Ok(false) => {
                Refusal::NotAMember.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(AcceptError::from_err)?;
        let workforce = read_open(&mut recv, IDLE_TIMEOUT)
            .await
            .map_err(AcceptError::from_err)?;
        let Some(log) = self.0.get(&workforce) else {
            connection.close(NOT_SERVED.into(), b"workforce not served");
            return Ok(());
        };
        match admit(&log, remote).await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => {
                refusal.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        // Before its events arrive, which may give this device a reason to take its sessions over.
        log.hear(remote);
        let result = respond(tokio::io::join(&mut recv, &mut send), &log).await;
        match result {
            Ok(_) => {
                let _ = send.finish();
                linger(&connection).await;
                Ok(())
            }
            Err(error) => {
                connection.close(FAILED.into(), b"sync failed");
                Err(AcceptError::from_err(error))
            }
        }
    }
}

/// Where the daemon's answers to requests for work come from, once it has set one.
type QuerySlot = Arc<RwLock<Option<Arc<dyn QuerySource>>>>;

struct QueryHandler<L> {
    registry: Registry<L>,
    source: QuerySlot,
}

impl<L> std::fmt::Debug for QueryHandler<L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("QueryHandler")
    }
}

impl<L: SyncLog + Clone + 'static> ProtocolHandler for QueryHandler<L> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = device_key(connection.remote_id());
        match self.registry.has_heard_of(remote).await {
            Ok(true) => {}
            Ok(false) => {
                Refusal::NotAMember.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(AcceptError::from_err)?;
        let request = read_query(&mut recv, IDLE_TIMEOUT)
            .await
            .map_err(AcceptError::from_err)?;
        let workforce = request.workforce();
        let source = self
            .source
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(log) = self.registry.get(&workforce) else {
            connection.close(NOT_SERVED.into(), b"workforce not served");
            return Ok(());
        };
        match admit(&log, remote).await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => {
                refusal.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        let Some(source) = source else {
            connection.close(NOT_SERVED.into(), b"workforce not served");
            return Ok(());
        };
        match query::respond(tokio::io::join(&mut recv, &mut send), request, &*source).await {
            Ok(()) => {
                let _ = send.finish();
                linger(&connection).await;
                Ok(())
            }
            Err(error) => {
                connection.close(FAILED.into(), b"query failed");
                Err(AcceptError::from_err(error))
            }
        }
    }
}

/// Where the daemon's `git upload-pack` comes from, once it has set one.
type GitSlot = Arc<RwLock<Option<Arc<dyn GitSource>>>>;

/// How many `git upload-pack` one device is served at once; more are refused, so that one device
/// cannot hold every process of this one.
const UPLOADS_PER_PEER: usize = 4;

struct GitHandler<L> {
    registry: Registry<L>,
    source: GitSlot,
    /// How many `git upload-pack` each device is being served.
    serving: Arc<std::sync::Mutex<BTreeMap<DeviceKey, usize>>>,
}

/// One `git upload-pack` served to a device, counted until it is dropped.
struct Serving {
    serving: Arc<std::sync::Mutex<BTreeMap<DeviceKey, usize>>>,
    device: DeviceKey,
}

impl Serving {
    /// Counts one more for `device`, unless it has [`UPLOADS_PER_PEER`] already.
    fn start(
        serving: &Arc<std::sync::Mutex<BTreeMap<DeviceKey, usize>>>,
        device: DeviceKey,
    ) -> Option<Self> {
        let mut counts = serving
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = counts.entry(device).or_default();
        if *count >= UPLOADS_PER_PEER {
            return None;
        }
        *count += 1;
        Some(Self {
            serving: Arc::clone(serving),
            device,
        })
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let mut counts = self
            .serving
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = counts.get_mut(&self.device) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.device);
            }
        }
    }
}

impl<L> std::fmt::Debug for GitHandler<L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("GitHandler")
    }
}

impl<L: SyncLog + Clone + 'static> ProtocolHandler for GitHandler<L> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote = device_key(connection.remote_id());
        match self.registry.has_heard_of(remote).await {
            Ok(true) => {}
            Ok(false) => {
                Refusal::NotAMember.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        let (mut send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(AcceptError::from_err)?;
        let request = read_git_request(&mut recv, IDLE_TIMEOUT)
            .await
            .map_err(AcceptError::from_err)?;
        let source = self
            .source
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(log) = self.registry.get(&request.workforce) else {
            connection.close(NOT_SERVED.into(), b"workforce not served");
            return Ok(());
        };
        match admit(&log, remote).await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => {
                refusal.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        let Some(source) = source else {
            connection.close(NOT_SERVED.into(), b"workforce not served");
            return Ok(());
        };
        let Some(_serving) = Serving::start(&self.serving, remote) else {
            connection.close(BUSY.into(), b"too many fetches at once");
            return Ok(());
        };
        let stream = tokio::io::join(&mut recv, &mut send);
        match git::respond(stream, request, &*source, IDLE_TIMEOUT).await {
            Ok(()) => {
                let _ = send.finish();
                linger(&connection).await;
                Ok(())
            }
            Err(error @ GitError::Process(_)) => {
                // git refused, and said why on the stream; let that arrive before closing.
                let _ = send.finish();
                linger(&connection).await;
                Err(AcceptError::from_err(error))
            }
            Err(error) => {
                connection.close(FAILED.into(), b"git failed");
                Err(AcceptError::from_err(error))
            }
        }
    }
}

/// Lets a protocol handler through only for devices that a workforce served here answers.
struct MembersOnly<H, L> {
    inner: H,
    registry: Registry<L>,
}

impl<H: std::fmt::Debug, L> std::fmt::Debug for MembersOnly<H, L> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MembersOnly({:?})", self.inner)
    }
}

impl<H: ProtocolHandler, L: SyncLog + Clone + 'static> ProtocolHandler for MembersOnly<H, L> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        match self
            .registry
            .is_member(device_key(connection.remote_id()))
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                Refusal::NotAMember.close(&connection);
                return Ok(());
            }
            Err(error) => return Err(close_unreadable(&connection, error)),
        }
        self.inner.accept(connection).await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

pub struct Node<L: SyncLog + Clone + 'static> {
    router: Router,
    registry: Registry<L>,
    query_source: QuerySlot,
    git_source: GitSlot,
    gossip: iroh_gossip::Gossip,
    signer: DeviceSigner,
    lookup: MemoryLookup,
    connect_timeout: Duration,
}

impl<L: SyncLog + Clone + 'static> Node<L> {
    pub async fn start(device: &DeviceSigner, network: Network) -> Result<Self, NetError> {
        let lookup = MemoryLookup::new();
        let connect_timeout = match network {
            Network::Direct => DIRECT_CONNECT_TIMEOUT,
            Network::Internet | Network::InternetWithRelay(_) => CONNECT_TIMEOUT,
        };
        let builder = match network {
            Network::Internet => Endpoint::builder(presets::N0),
            Network::InternetWithRelay(url) => {
                Endpoint::builder(presets::N0).relay_mode(RelayMode::custom([url]))
            }
            Network::Direct => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
        }
        .secret_key(SecretKey::from_bytes(&device.to_bytes()))
        .address_lookup(lookup.clone());
        let endpoint = builder
            .bind()
            .await
            .map_err(|error| NetError::Bind(error.into()))?;
        let registry = Registry::new();
        let query_source = QuerySlot::default();
        let git_source = GitSlot::default();
        let gossip = iroh_gossip::Gossip::builder().spawn(endpoint.clone());
        let router = Router::builder(endpoint)
            .accept(SYNC_ALPN, SyncHandler(registry.clone()))
            .accept(
                QUERY_ALPN,
                QueryHandler {
                    registry: registry.clone(),
                    source: Arc::clone(&query_source),
                },
            )
            .accept(
                GIT_ALPN,
                GitHandler {
                    registry: registry.clone(),
                    source: Arc::clone(&git_source),
                    serving: Arc::default(),
                },
            )
            .accept(
                GOSSIP_ALPN,
                MembersOnly {
                    inner: gossip.clone(),
                    registry: registry.clone(),
                },
            )
            .accept(
                JOIN_ALPN,
                JoinHandler {
                    registry: registry.clone(),
                    reservations: Reservations::default(),
                },
            )
            .spawn();
        Ok(Self {
            router,
            registry,
            query_source,
            git_source,
            gossip,
            signer: device.clone(),
            lookup,
            connect_timeout,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        self.router.endpoint()
    }

    pub fn device(&self) -> DeviceKey {
        device_key(self.endpoint().id())
    }

    /// Where this endpoint can be dialed on this machine, for peers that cannot look it up: each
    /// bound socket at the loopback address of its own family. The port of the IPv6 socket on
    /// the IPv4 loopback would be another process's, which may answer with the same key.
    pub fn local_addr(&self) -> EndpointAddr {
        self.endpoint().bound_sockets().into_iter().fold(
            EndpointAddr::new(self.endpoint().id()),
            |addr, socket| {
                let loopback: std::net::IpAddr = match socket {
                    std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                    std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
                };
                addr.with_ip_addr(std::net::SocketAddr::new(loopback, socket.port()))
            },
        )
    }

    /// Remembers where a device can be reached, for peers address lookup does not know.
    pub fn remember(&self, addr: EndpointAddr) {
        self.lookup.add_endpoint_info(addr);
    }

    /// Joins the heads topic of a workforce, starting from `peers`.
    pub async fn heads_topic(
        &self,
        workforce: &WorkforceId,
        peers: &[DeviceKey],
    ) -> Result<HeadsTopic, NetError> {
        let log = self
            .registry
            .get(workforce)
            .ok_or(NetError::NotServed(*workforce))?;
        let topic = topic_id(workforce);
        let bootstrap = endpoint_ids(peers);
        let (sender, receiver) = self
            .gossip
            .subscribe(topic, bootstrap)
            .await
            .map_err(|error| NetError::Gossip(error.into()))?
            .split();
        Ok(HeadsTopic::new(
            topic,
            sender,
            receiver,
            self.signer.clone(),
            log,
        ))
    }

    pub fn serve(&self, workforce: WorkforceId, log: L) {
        self.registry.insert(workforce, log);
    }

    /// Answers the requests for the work of items from `source`. Until then they are refused.
    pub fn serve_query(&self, source: Arc<dyn QuerySource>) {
        *self
            .query_source
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// Serves `git upload-pack` from `source` to the other devices. Until then they are refused.
    pub fn serve_git(&self, source: Arc<dyn GitSource>) {
        *self
            .git_source
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// Connects to `peer`, called `name` in errors, and opens a stream of `protocol`.
    async fn dial(
        &self,
        peer: EndpointAddr,
        name: &str,
        protocol: &[u8],
    ) -> Result<(Connection, SendStream, RecvStream), NetError> {
        let connection = tokio::time::timeout(
            self.connect_timeout,
            self.endpoint().connect(peer, protocol),
        )
        .await
        .map_err(|_| connect_error(name, TimedOut))?
        .map_err(|error| {
            if speaks_another_version(&error) {
                NetError::OtherVersion {
                    peer: name.to_string(),
                    protocol: String::from_utf8_lossy(protocol).into_owned(),
                }
            } else {
                connect_error(name, error)
            }
        })?;
        let (send, recv) = connection
            .open_bi()
            .await
            .map_err(|error| failed_over(&connection, name, connect_error(name, error)))?;
        Ok((connection, send, recv))
    }

    /// Opens a stream to the repository of `workforce` on a device and pipes it to `local`, the
    /// side of `git fetch`. Returns when git has finished with it.
    pub async fn git_connect<Local>(
        &self,
        peer: impl Into<EndpointAddr>,
        workforce: WorkforceId,
        local: Local,
    ) -> Result<(), NetError>
    where
        Local: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let peer: EndpointAddr = peer.into();
        let name = device_key(peer.id).fmt_short();
        let (connection, mut send, mut recv) = self.dial(peer, &name, GIT_ALPN).await?;
        let result = git::initiate(
            tokio::io::join(&mut recv, &mut send),
            &GitRequest { workforce },
            local,
            IDLE_TIMEOUT,
        )
        .await;
        let result = result.map_err(|source| {
            let peer = name.clone();
            failed_over(&connection, &name, NetError::Git { peer, source })
        });
        let _ = send.finish();
        connection.close(DONE.into(), b"done");
        result
    }

    /// Asks a device for the diff of an item, which it answers from its agent repository.
    pub async fn query_diff(
        &self,
        peer: impl Into<EndpointAddr>,
        workforce: WorkforceId,
        item: TaskId,
        since: Option<WorkAt>,
    ) -> Result<DiffAnswer, NetError> {
        let request = DiffRequest {
            workforce,
            item,
            since,
        };
        self.query(peer, &request).await
    }

    /// Asks a device for the work on an item at a snapshot of one of its sessions.
    pub async fn query_snapshot(
        &self,
        peer: impl Into<EndpointAddr>,
        workforce: WorkforceId,
        item: TaskId,
        at: CommentSnapshot,
    ) -> Result<DiffAnswer, NetError> {
        let request = SnapshotRequest {
            workforce,
            item,
            at,
        };
        self.query(peer, &request).await
    }

    /// Asks a device what a snapshot of one of its sessions changed against the one before.
    pub async fn query_changes(
        &self,
        peer: impl Into<EndpointAddr>,
        request: ChangesRequest,
    ) -> Result<ChangesAnswer, NetError> {
        self.query(peer, &request).await
    }

    /// Asks a device for the transcript of one of its sessions from byte `from` on.
    pub async fn query_transcript(
        &self,
        peer: impl Into<EndpointAddr>,
        workforce: WorkforceId,
        session: SessionId,
        from: u64,
    ) -> Result<TranscriptAnswer, NetError> {
        let request = TranscriptRequest {
            workforce,
            session,
            from,
        };
        self.query(peer, &request).await
    }

    async fn query<R: QueryRequest>(
        &self,
        peer: impl Into<EndpointAddr>,
        request: &R,
    ) -> Result<R::Answer, NetError> {
        let peer: EndpointAddr = peer.into();
        let name = device_key(peer.id).fmt_short();
        let (connection, mut send, mut recv) = self.dial(peer, &name, QUERY_ALPN).await?;
        let answer = query::initiate(tokio::io::join(&mut recv, &mut send), request)
            .await
            .map_err(|source| {
                let peer = name.clone();
                failed_over(&connection, &name, NetError::Query { peer, source })
            })?;
        let _ = send.finish();
        connection.close(DONE.into(), b"done");
        Ok(answer)
    }

    /// Syncs one workforce with a peer. `peer` may be a bare device key when address lookup is on.
    pub async fn sync_with(
        &self,
        workforce: WorkforceId,
        peer: impl Into<EndpointAddr>,
    ) -> Result<Exchange, NetError> {
        let log = self
            .registry
            .get(&workforce)
            .ok_or(NetError::NotServed(workforce))?;
        let peer: EndpointAddr = peer.into();
        let device = device_key(peer.id);
        let name = device.fmt_short();
        let (connection, mut send, mut recv) = self.dial(peer, &name, SYNC_ALPN).await?;
        log.hear(device);
        let report = initiate(tokio::io::join(&mut recv, &mut send), workforce, &log)
            .await
            .map_err(|source| {
                let peer = name.clone();
                failed_over(&connection, &name, NetError::Sync { peer, source })
            })?;
        let route = Route::of(&connection);
        let _ = send.finish();
        connection.close(DONE.into(), b"done");
        Ok(Exchange { report, route })
    }

    /// Redeems an invite with the member at `peer`. The log of the workforce arrives in `log`,
    /// then `author` writes the events of this device into it, and they are sent back.
    pub async fn join<Fut>(
        &self,
        code: &InviteCode,
        peer: impl Into<EndpointAddr>,
        log: &L,
        author: impl FnOnce() -> Fut,
    ) -> Result<(), NetError>
    where
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
    {
        let peer: EndpointAddr = peer.into();
        let name = device_key(peer.id).fmt_short();
        let (connection, mut send, mut recv) = self.dial(peer, &name, JOIN_ALPN).await?;
        let proof = code
            .prove(self.device())
            .map_err(|error| NetError::JoinProof(error.into()))?;
        let request = JoinRequest {
            workforce: code.workforce,
            invite: code.invite,
            proof,
        };
        let result = run_join(
            &mut tokio::io::join(&mut recv, &mut send),
            request,
            log,
            IDLE_TIMEOUT,
            author,
        )
        .await;
        let _ = send.finish();
        connection.close(DONE.into(), b"done");
        result.map_err(|failure| match failure {
            JoinFailure::Net(source) => NetError::Join {
                peer: name.clone(),
                source,
            },
            JoinFailure::Refused(reason) => NetError::JoinRefused {
                peer: name.clone(),
                reason,
            },
            JoinFailure::Author(error) => NetError::JoinAuthoring(error),
        })
    }

    /// Stops serving and closes the endpoint, for every holder of this node.
    pub async fn shutdown(&self) {
        let _ = self.router.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key as the log or an invite code may hold it: its bytes are not checked when read.
    fn invalid_device() -> DeviceKey {
        (0..=u8::MAX)
            .map(|byte| {
                let mut encoded = vec![32];
                encoded.extend([byte; 32]);
                wf_core::encoding::decode::<DeviceKey>(&encoded).unwrap()
            })
            .find(|key| DeviceKey::from_bytes(key.as_bytes()).is_err())
            .expect("about half of all bytes are no public key")
    }

    #[test]
    fn a_device_key_that_is_no_public_key_is_an_error_and_does_not_hide_the_others() {
        let invalid = invalid_device();
        let valid = DeviceSigner::from_bytes(&[1; 32]).unwrap().key();
        assert!(matches!(
            endpoint_id(invalid),
            Err(NetError::InvalidDevice(_))
        ));
        assert_eq!(
            endpoint_ids(&[invalid, valid]),
            [endpoint_id(valid).unwrap()]
        );
    }

    #[test]
    fn an_ip_address_is_a_direct_route_and_a_relay_url_a_relayed_one() {
        let address = TransportAddr::Ip(([192, 0, 2, 1], 4433).into());
        let relay = TransportAddr::Relay("https://relay.example.org".parse().unwrap());
        assert_eq!(Route::to(&address), Some(Route::Direct));
        assert_eq!(Route::to(&relay), Some(Route::Relayed));
    }

    #[test]
    fn a_peer_that_is_not_reached_is_told_apart_from_why() {
        assert_eq!(
            wf_core::error_messages(&connect_error("the laptop", TimedOut)),
            ["could not reach the laptop", "timed out"]
        );
    }

    #[test]
    fn a_device_is_served_only_so_many_upload_packs_at_once() {
        let serving = Arc::default();
        let device = DeviceSigner::from_bytes(&[1; 32]).unwrap().key();
        let other = DeviceSigner::from_bytes(&[2; 32]).unwrap().key();
        let mut held: Vec<Serving> = (0..UPLOADS_PER_PEER)
            .map(|_| Serving::start(&serving, device).unwrap())
            .collect();
        assert!(Serving::start(&serving, device).is_none());
        assert!(Serving::start(&serving, other).is_some(), "per device");
        held.pop();
        assert!(Serving::start(&serving, device).is_some());
        drop(held);
        assert!(serving.lock().unwrap().is_empty());
    }
}
