//! Peer management - connections, port announcements, auto-binding, reconnection.
//!
//! Access is default deny: an incoming connection is served only if its key
//! is already known (added by ticket, or pinned at enrollment) or it presents
//! a valid enrollment token. Anyone else is refused -- no announcement, no
//! tunnel.

use crate::enroll::{Claim, Pins, Tokens};
use crate::grants::Grants;
use crate::protocol::{BindingInfo, ErrorKind, Failure, PeerInfo, PeerMessage, PingInfo, ALPN};
use crate::service::Services;
use crate::tunnel::{self, PeerConnection};
use anyhow::{anyhow, Context, Result};
use dashmap::DashMap;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointId, TransportAddr, Watcher};

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, Notify, RwLock};
use tracing::{debug, error, info, warn};

const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// The cap on the pause between dial attempts. It used to be a minute, which
/// was the single biggest contributor to "the laptop woke up and the port did
/// not come back for ages": once the pause had grown that long, a network that
/// returned right after an attempt sat unused for the whole minute. Network
/// changes now kick the dialer straight away (see `kick_dialers`), so the cap
/// only bounds the polling rate against a peer that is genuinely down.
const BACKOFF_MAX: Duration = Duration::from_secs(6);
/// How long one dial attempt may take. Without this a dial to an unreachable
/// peer blocks for the whole QUIC handshake timeout, which is the idle timeout
/// again -- so every retry cost 30 seconds before the backoff even started.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// A connection that lived at least this long counts as having worked, and
/// resets the dial backoff. One that died sooner did not -- the peer took the
/// handshake and then hung up, as it does for a token it will not honour or a
/// port it will not share -- and redialing at once just does it again. That
/// was a storm of hundreds of refusals a second, on both sides' logs.
const STABLE_AFTER: Duration = Duration::from_secs(10);
/// How long an unknown incoming peer gets to present its enrollment token
const ENROLL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a probed connection gets to prove it is alive
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a live connection is probed end to end. QUIC keep-alives only
/// prove the transport is passing packets; a probe proves the peer's daemon is
/// answering streams, which is the thing a tunnel actually needs. Two lost
/// probes in a row close the connection so the dialer replaces it, instead of
/// every new tunnel hanging on a connection nobody is answering.
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_MISSES_TO_DROP: u32 = 2;
/// A tunnel opened on a connection that has not heard from the peer this
/// recently sends a probe alongside it. If the probe goes unanswered the
/// connection is closed, and the tunnel with it, after `PROBE_TIMEOUT` --
/// rather than after the transport's own idle timeout, which is the delay a
/// client sees when it connects to a port whose peer has just gone away.
const PROBE_IF_UNSEEN_FOR: Duration = Duration::from_secs(3);
/// A probe opens its stream the way exec does, with the sentinel port, and
/// then says which it is. The sentinel is the one value that is never a
/// port, and exec already owns it on the wire, so the two share it and the
/// bytes after it tell them apart: a probe leads with this magic, an exec
/// request with a length prefix that can never spell it. An older peer that
/// knows nothing of probes treats one as a malformed exec and closes the
/// stream -- which still counts as an answer.
pub(crate) const PROBE_MAGIC: &[u8; 4] = b"IGP1";

/// Info about a connected peer
pub(crate) struct Peer {
    endpoint_id: EndpointId,
    /// Label assigned at enrollment (None for peers added by ticket)
    label: RwLock<Option<String>>,
    /// Whether we dial this peer to reconnect. A pinned peer starts as
    /// wait-only, but `peer add` can promote it to a dial target later.
    dial: AtomicBool,
    /// Token to present on connect (workload side, from --enroll)
    enroll_token: RwLock<Option<String>>,
    connection: RwLock<Option<Connection>>,
    /// Ports this peer exposes
    exposed_ports: RwLock<Vec<u16>>,
    /// Active bindings (announced port -> live listener)
    bindings: DashMap<u16, Binding>,
    /// Notified when a new connection replaces the current one
    conn_notify: Notify,
    /// Notified when something learned the current connection is no good, or
    /// the network changed: the dialer drops its backoff and tries now.
    dial_kick: Notify,
    /// Last measured application round trip, in microseconds; 0 when unknown
    rtt_micros: AtomicU64,
    /// Tunnels currently open through this connection, both directions
    tunnels: AtomicU32,
    /// When the peer last proved it was there: a probe answered, a message
    /// arrived, a tunnel was opened
    last_seen: RwLock<Option<Instant>>,
    /// When the current connection was established
    connected_since: RwLock<Option<Instant>>,
    /// Why the last connection ended, or why the last dial failed. Cleared on
    /// a successful connection. This is the line `status` shows for an offline
    /// peer, so that "offline" comes with a reason rather than a log to read.
    last_error: RwLock<Option<String>>,
    /// Announced ports that could not be bound here, with the reason. A bind
    /// failure used to exist only as a log line; `status` reads this.
    bind_errors: DashMap<u16, String>,
    /// Set when peer is removed; signals connection loop to exit
    removed: AtomicBool,
}

/// A live local listener forwarding to one of a peer's announced ports.
struct Binding {
    /// The port actually listening locally. Differs from the announced port
    /// when remapped by `bind`, or when the OS picked one.
    local: u16,
    handle: tokio::task::JoinHandle<()>,
}

impl Peer {
    fn new(
        endpoint_id: EndpointId,
        label: Option<String>,
        dial: bool,
        enroll_token: Option<String>,
        connection: Option<Connection>,
    ) -> Arc<Self> {
        Arc::new(Self {
            endpoint_id,
            label: RwLock::new(label),
            dial: AtomicBool::new(dial),
            enroll_token: RwLock::new(enroll_token),
            connection: RwLock::new(connection),
            exposed_ports: RwLock::new(Vec::new()),
            bindings: DashMap::new(),
            conn_notify: Notify::new(),
            dial_kick: Notify::new(),
            rtt_micros: AtomicU64::new(0),
            tunnels: AtomicU32::new(0),
            last_seen: RwLock::new(None),
            connected_since: RwLock::new(None),
            last_error: RwLock::new(None),
            bind_errors: DashMap::new(),
            removed: AtomicBool::new(false),
        })
    }

    async fn seen(&self) {
        *self.last_seen.write().await = Some(Instant::now());
    }

    async fn set_error(&self, error: impl Into<String>) {
        *self.last_error.write().await = Some(error.into());
    }

    /// The live connection, if there is one. `close_reason` is the cheap test:
    /// a connection the transport has already given up on must not be handed
    /// to a new tunnel, which would then sit on it until its own timeout.
    async fn live_connection(&self) -> Option<Connection> {
        let guard = self.connection.read().await;
        guard
            .as_ref()
            .filter(|c| c.close_reason().is_none())
            .cloned()
    }

    /// The path the connection is currently sending on, as one line, with
    /// the round trip, loss and congestion window the transport reports for
    /// it. The transport's smoothed RTT rather than the last probe's: a probe
    /// that happened to straddle a blackout reports seconds, and would keep
    /// saying so until the next one.
    fn describe_path(conn: &Connection) -> Option<(String, Option<Duration>, u64, u64)> {
        let paths = conn.paths().get();
        let selected = paths
            .iter()
            .find(|p| p.is_selected() && !p.is_closed())
            .or_else(|| paths.iter().find(|p| !p.is_closed()))?;
        let described = match selected.remote_addr() {
            TransportAddr::Ip(addr) => format!("direct {addr}"),
            TransportAddr::Relay(url) => format!("relay {url}"),
            other => format!("{other:?}"),
        };
        let (lost, cwnd) = selected
            .stats()
            .map(|s| (s.lost_packets, s.cwnd))
            .unwrap_or((0, 0));
        Some((described, selected.rtt(), lost, cwnd))
    }
}

/// What a newly enrolled peer was promised by the invite it presented. The
/// manager cannot record grants itself -- the record belongs to the daemon --
/// so it reports the enrollment and the daemon grants and remembers.
#[derive(Debug)]
pub struct Enrolled {
    pub key: EndpointId,
    pub label: String,
    pub ports: Vec<u16>,
    pub exec: Option<Vec<String>>,
}

pub struct PeerManager {
    /// Peers by endpoint ID
    peers: DashMap<EndpointId, Arc<Peer>>,
    /// Our endpoint (for outbound reconnection)
    endpoint: Endpoint,
    /// Directed grants: which port is exposed to which peer
    grants: Arc<RwLock<Grants>>,
    /// Enrollment tokens we minted (operator side)
    tokens: Arc<Tokens>,
    /// Peers pinned at enrollment, persisted across restarts
    pins: Pins,
    /// What each exposed port is backed by, including the default forward
    services: Arc<Services>,
    /// Announced port -> local port to bind it on. A port with no entry binds
    /// on itself; 0 asks the OS for any free port. Exists because the peer
    /// chooses the number and the number may already be taken here.
    binds: DashMap<u16, u16>,
    /// Serializes binding creation/teardown so cross-peer port collision
    /// checks and the binds that follow them are atomic
    bind_lock: Mutex<()>,
    /// Grantee -> the command it may run over `ig exec`. Default deny: a peer
    /// not here cannot exec. Behind an `Arc` so the accept loop can hand a clone
    /// to each per-stream task, the way `grants` and `services` are.
    exec_grants: Arc<DashMap<EndpointId, Vec<String>>>,
    /// Where a completed enrollment is reported, so the daemon can apply what
    /// the invite promised
    enrolled: mpsc::UnboundedSender<Enrolled>,
}

impl PeerManager {
    pub fn new(
        endpoint: Endpoint,
        grants: Arc<RwLock<Grants>>,
        tokens: Arc<Tokens>,
        pins: Pins,
        services: Arc<Services>,
        enrolled: mpsc::UnboundedSender<Enrolled>,
    ) -> Self {
        Self {
            peers: DashMap::new(),
            endpoint,
            grants,
            tokens,
            pins,
            services,
            binds: DashMap::new(),
            bind_lock: Mutex::new(()),
            exec_grants: Arc::new(DashMap::new()),
            enrolled,
        }
    }

    /// Close every connection with a reason the other side can show. The
    /// endpoint close that follows would say only "0"; this says why.
    pub async fn close_all(&self, reason: &str) {
        for entry in self.peers.iter() {
            if let Some(conn) = entry.value().live_connection().await {
                conn.close(0u32.into(), reason.as_bytes());
            }
        }
    }

    /// Tell every dialer to forget its backoff and try now. Called when the
    /// endpoint's own addresses change -- the laptop woke up, the Wi-Fi
    /// switched -- which is exactly when the last attempt's failure stopped
    /// meaning anything.
    pub fn kick_dialers(&self) {
        for entry in self.peers.iter() {
            entry.value().dial_kick.notify_one();
        }
    }

    /// Permit `key` to run `command` over `ig exec`, replacing any command it
    /// had. Parses the key here so a bad one is rejected before it is recorded.
    pub fn set_exec_grant(&self, key: &str, command: Vec<String>) -> Result<()> {
        let endpoint_id: EndpointId = key
            .parse()
            .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid peer key: {e}")))?;
        self.exec_grants.insert(endpoint_id, command);
        Ok(())
    }

    /// Withdraw a peer's permission to exec. Returns whether it had one.
    pub fn remove_exec_grant(&self, key: &str) -> Result<bool> {
        let endpoint_id: EndpointId = key
            .parse()
            .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid peer key: {e}")))?;
        Ok(self.exec_grants.remove(&endpoint_id).is_some())
    }

    /// Resolve a connected peer from a full key, a key prefix, or an enrolment
    /// label. Exec is addressed by peer, so this is where `ig exec <peer>`
    /// becomes a connection. Ambiguity is an error rather than a guess.
    pub async fn resolve_connected(&self, spec: &str) -> Result<Arc<Peer>> {
        let mut matches: Vec<Arc<Peer>> = Vec::new();
        for entry in self.peers.iter() {
            let peer = entry.value().clone();
            let key = peer.endpoint_id.to_string();
            let label = peer.label.read().await.clone();
            if key == spec || key.starts_with(spec) || label.as_deref() == Some(spec) {
                matches.push(peer);
            }
        }
        if matches.len() > 1 {
            return Err(Failure::new(
                ErrorKind::Invalid,
                format!("{spec} matches more than one peer; use a full key"),
            )
            .into());
        }
        let peer = matches
            .into_iter()
            .next()
            .ok_or_else(|| Failure::new(ErrorKind::NotFound, format!("no peer matches {spec}")))?;

        let connected = {
            let conn = peer.connection.read().await;
            conn.as_ref().is_some_and(|c| c.close_reason().is_none())
        };
        if !connected {
            return Err(Failure::new(
                ErrorKind::Unavailable,
                format!("peer {} is offline", peer.endpoint_id),
            )
            .into());
        }
        Ok(peer)
    }

    /// Add a peer to the active dial set. If it is already known because it was
    /// pinned or enrolled, promote it instead of rejecting the command: trust
    /// and dial intent are separate decisions that can be made in either order.
    /// If `enroll_token` is set, present it on every reconnect (the peer
    /// ignores it once we are pinned).
    pub async fn add_peer(
        self: &Arc<Self>,
        ticket: &str,
        enroll_token: Option<String>,
    ) -> Result<()> {
        self.add_peer_named(ticket, enroll_token, None).await
    }

    /// `add_peer`, and call it `name` if it has no label yet. An invite carries
    /// the inviter's hostname so the joining side is not left with hex.
    pub async fn add_peer_named(
        self: &Arc<Self>,
        ticket: &str,
        enroll_token: Option<String>,
        name: Option<String>,
    ) -> Result<()> {
        let endpoint_id: EndpointId = ticket
            .parse()
            .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid ticket: {e}")))?;

        self.ensure_dial_peer(endpoint_id, enroll_token).await;
        if let Some(name) = name {
            if let Some(peer) = self.peers.get(&endpoint_id).map(|e| e.value().clone()) {
                let mut label = peer.label.write().await;
                if label.is_none() {
                    *label = Some(name);
                }
            }
        }
        Ok(())
    }

    pub async fn ensure_dial_peer(
        self: &Arc<Self>,
        endpoint_id: EndpointId,
        enroll_token: Option<String>,
    ) {
        if let Some(entry) = self.peers.get(&endpoint_id) {
            let peer = entry.value().clone();
            drop(entry);

            peer.dial.store(true, Ordering::Relaxed);
            if let Some(token) = enroll_token {
                Self::set_enroll_token(&peer, token).await;
            }
            // A pinned peer may be waiting for an incoming connection; wake it
            // so it notices that `peer add` changed the dial decision.
            peer.conn_notify.notify_one();
            info!("will dial peer {}", endpoint_id);
            return;
        }

        let peer = Peer::new(endpoint_id, None, true, enroll_token, None);
        self.peers.insert(endpoint_id, peer.clone());
        self.spawn_connection_loop(peer);
        info!("will dial peer {}", endpoint_id);
    }

    async fn set_enroll_token(peer: &Arc<Peer>, token: String) {
        *peer.enroll_token.write().await = Some(token.clone());

        let conn = peer.connection.read().await.clone();
        if let Some(conn) = conn.as_ref() {
            let msg = PeerMessage::Enroll { token };
            if let Err(e) = Self::send_message(conn, &msg).await {
                warn!("failed to send enroll token to {}: {}", peer.endpoint_id, e);
            }
        }
    }

    /// Register a peer pinned at a previous enrollment (loaded at startup).
    /// We do not dial a pin by default, but an existing dial target keeps
    /// dialing after it becomes pinned.
    pub async fn add_pinned(self: &Arc<Self>, key: &str, label: &str) -> Result<()> {
        let endpoint_id: EndpointId = key
            .parse()
            .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid peer key: {e}")))?;
        if let Some(entry) = self.peers.get(&endpoint_id) {
            let peer = entry.value().clone();
            drop(entry);
            *peer.label.write().await = Some(label.to_string());
            return Ok(());
        }
        let peer = Peer::new(endpoint_id, Some(label.to_string()), false, None, None);
        self.peers.insert(endpoint_id, peer.clone());
        self.spawn_connection_loop(peer);
        info!("pinned peer {} (\"{}\")", endpoint_id, label);
        Ok(())
    }

    /// Pin a peer by key under a label without a token (host-attested
    /// enrollment): register it live so it is authorized when it phones
    /// home, and persist the pin across restarts. Idempotent.
    pub async fn pin_peer(self: &Arc<Self>, key: &str, label: &str) -> Result<()> {
        self.add_pinned(key, label).await?;
        self.pins.add(key, label)
    }

    /// Send a control message on a new uni stream
    async fn send_message(conn: &Connection, msg: &PeerMessage) -> Result<()> {
        let data = serde_json::to_vec(msg)?;
        let mut send = conn.open_uni().await.context("failed to open stream")?;
        send.write_all(&data).await?;
        send.finish()?;
        Ok(())
    }

    /// Spawn the connection management loop for a peer
    fn spawn_connection_loop(self: &Arc<Self>, peer: Arc<Peer>) {
        let manager = self.clone();
        tokio::spawn(async move {
            Self::peer_connection_loop(manager, peer).await;
        });
    }

    /// Long-running task managing a peer's connection lifecycle.
    /// Runs the unified connection handler and reconnects with backoff on failure.
    async fn peer_connection_loop(manager: Arc<PeerManager>, peer: Arc<Peer>) {
        let mut backoff = BACKOFF_INITIAL;

        loop {
            let has_conn = peer.connection.read().await.is_some();
            // Whether the last connection earned a fresh start, or was cut
            // short and should be treated as one more failed attempt.
            let mut short_lived = false;
            if has_conn {
                let since = *peer.connected_since.read().await;
                if let Err(e) = Self::run_connection(&manager, &peer).await {
                    if peer.removed.load(Ordering::Relaxed) {
                        return;
                    }
                    warn!("{} disconnected: {}", peer.endpoint_id, e);
                    // A local close already said why; the transport's word
                    // for it ("closed") would only replace that with less.
                    if peer.last_error.read().await.is_none() {
                        peer.set_error(format!("disconnected: {e:#}")).await;
                    }
                }
                short_lived = since.is_some_and(|t| t.elapsed() < STABLE_AFTER);
                if !short_lived {
                    backoff = BACKOFF_INITIAL;
                }
                *peer.connected_since.write().await = None;
            }

            if peer.removed.load(Ordering::Relaxed) {
                return;
            }

            if !peer.dial.load(Ordering::Relaxed) {
                // This peer phones home; wait for an incoming connection
                peer.conn_notify.notified().await;
                if peer.removed.load(Ordering::Relaxed) {
                    return;
                }
                info!("{} reconnected via incoming connection", peer.endpoint_id);
                continue;
            }

            // Reconnect with exponential backoff. A connection the peer hung
            // up on straight away sits out the current backoff first, the way
            // a failed dial does; only a connection that lasted resets it.
            if short_lived {
                debug!(
                    "{} hung up within {STABLE_AFTER:?}; waiting {backoff:?} before redialing",
                    peer.endpoint_id
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = peer.conn_notify.notified() => {
                        info!("{} reconnected via incoming connection", peer.endpoint_id);
                        continue;
                    }
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
            loop {
                if peer.removed.load(Ordering::Relaxed) {
                    return;
                }

                match Self::dial(&manager.endpoint, peer.endpoint_id).await {
                    Ok(conn) => {
                        info!("reconnected to {}", peer.endpoint_id);
                        Self::install_connection(&peer, conn.clone()).await;
                        // Re-present the enroll token in case the peer never
                        // processed it (it ignores the message once we are pinned)
                        let enroll_token = peer.enroll_token.read().await.clone();
                        if let Some(token) = enroll_token {
                            let msg = PeerMessage::Enroll { token };
                            if let Err(e) = Self::send_message(&conn, &msg).await {
                                warn!("failed to send enroll token: {}", e);
                            }
                        }
                        Self::send_exposed_ports_to_peer(&peer, &manager.grants).await;
                        // Not reset here: the connection has to last before
                        // it counts. See STABLE_AFTER.
                        break;
                    }
                    Err(e) => {
                        warn!("reconnect to {} failed: {}", peer.endpoint_id, e);
                        peer.set_error(format!("dial failed: {e:#}")).await;
                    }
                }

                info!("reconnecting to {} in {:?}", peer.endpoint_id, backoff);

                // Wait for backoff, but wake early if an incoming connection
                // arrives or something asks for a retry now
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {
                        backoff = (backoff * 2).min(BACKOFF_MAX);
                    }
                    _ = peer.conn_notify.notified() => {
                        info!("{} reconnected via incoming connection", peer.endpoint_id);
                        backoff = BACKOFF_INITIAL;
                        break;
                    }
                    _ = peer.dial_kick.notified() => {
                        debug!("retrying {} now", peer.endpoint_id);
                        backoff = BACKOFF_INITIAL;
                    }
                }
            }
        }
    }

    /// One bounded dial attempt.
    async fn dial(endpoint: &Endpoint, id: EndpointId) -> Result<Connection> {
        match tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(id, ALPN)).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(e)) => Err(anyhow!("{e:#}")),
            Err(_) => Err(anyhow!("no answer within {:?}", CONNECT_TIMEOUT)),
        }
    }

    /// Make `conn` the peer's connection and reset what `status` says about it.
    async fn install_connection(peer: &Arc<Peer>, conn: Connection) {
        *peer.connection.write().await = Some(conn);
        *peer.connected_since.write().await = Some(Instant::now());
        *peer.last_error.write().await = None;
        peer.seen().await;
    }

    /// Unified connection handler: accepts both uni streams (control messages)
    /// and bi streams (tunnel requests) on the current connection. Returns
    /// when the connection is unusable.
    ///
    /// The prober runs beside it as its own task, never in this loop. It was
    /// once a `select!` arm here, and that deadlocked two daemons whose timers
    /// fired together: each sat in its probe's await, and while it did the
    /// other side's probe stream went unaccepted -- so both timed out, twice,
    /// and both dropped a perfectly good connection.
    async fn run_connection(manager: &Arc<PeerManager>, peer: &Arc<Peer>) -> Result<()> {
        let conn = {
            let guard = peer.connection.read().await;
            guard.clone().ok_or_else(|| anyhow!("disconnected"))?
        };

        let prober = tokio::spawn(Self::probe_loop(conn.clone(), peer.clone()));
        let served = Self::accept_streams(manager, peer, &conn).await;
        prober.abort();
        served
    }

    async fn accept_streams(
        manager: &Arc<PeerManager>,
        peer: &Arc<Peer>,
        conn: &Connection,
    ) -> Result<()> {
        loop {
            tokio::select! {
                result = conn.accept_uni() => {
                    let recv = result?;
                    peer.seen().await;
                    let manager = manager.clone();
                    let peer = peer.clone();
                    tokio::spawn(async move {
                        Self::handle_uni_stream(&manager, recv, &peer).await;
                    });
                }
                result = conn.accept_bi() => {
                    let (send, recv) = result?;
                    peer.seen().await;
                    let grants = manager.grants.clone();
                    let services = manager.services.clone();
                    let exec_grants = manager.exec_grants.clone();
                    let peer = peer.clone();
                    tokio::spawn(async move {
                        if let Err(e) = Self::handle_bi_stream(&grants, &services, &exec_grants, &peer, send, recv).await {
                            error!("tunnel error: {}", e);
                        }
                    });
                }
            }
        }
    }

    /// Probe `conn` on a timer for as long as it lives. Two misses in a row
    /// close it, which ends `accept_streams` and hands the peer back to the
    /// dialer. The first probe goes out after a second rather than a full
    /// interval, so `status` has a latency to show almost as soon as it shows
    /// online.
    async fn probe_loop(conn: Connection, peer: Arc<Peer>) {
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            PROBE_INTERVAL,
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut misses = 0u32;
        loop {
            timer.tick().await;
            if conn.close_reason().is_some() {
                return;
            }
            match Self::probe(&conn).await {
                Some(rtt) => {
                    misses = 0;
                    peer.rtt_micros
                        .store(rtt.as_micros() as u64, Ordering::Relaxed);
                    peer.seen().await;
                }
                None => {
                    misses += 1;
                    warn!(
                        "{} did not answer a probe ({misses}/{PROBE_MISSES_TO_DROP})",
                        peer.endpoint_id
                    );
                    if misses >= PROBE_MISSES_TO_DROP {
                        peer.set_error(format!("no answer to {misses} probes in a row"))
                            .await;
                        conn.close(0u32.into(), b"probe lost");
                        return;
                    }
                }
            }
        }
    }

    /// One application-level round trip: open a stream, ask for the probe
    /// port, wait for anything back. Returns how long it took, or None.
    ///
    /// Any reply counts, including a bare close: a peer running an older build
    /// refuses port 0 as ungranted, which still proves its daemon is there.
    async fn probe(conn: &Connection) -> Option<Duration> {
        if conn.close_reason().is_some() {
            return None;
        }
        let started = Instant::now();
        let nonce: [u8; 8] = rand::random();
        let exchange = async {
            let (mut send, mut recv) = conn.open_bi().await.ok()?;
            send.write_all(&crate::exec::SENTINEL_PORT.to_be_bytes())
                .await
                .ok()?;
            send.write_all(PROBE_MAGIC).await.ok()?;
            send.write_all(&nonce).await.ok()?;
            let _ = send.finish();
            let _ = recv.read_to_end(64).await;
            Some(())
        };
        let answered = tokio::time::timeout(PROBE_TIMEOUT, exchange)
            .await
            .ok()
            .flatten()
            .is_some();
        (answered && conn.close_reason().is_none()).then(|| started.elapsed())
    }

    /// Probe one connected peer on demand. This is `ig ping`.
    pub async fn ping(&self, spec: &str) -> Result<PingInfo> {
        let peer = self.resolve_connected(spec).await?;
        let conn = peer
            .live_connection()
            .await
            .ok_or_else(|| Failure::new(ErrorKind::Unavailable, "peer is offline"))?;
        let rtt = Self::probe(&conn).await.ok_or_else(|| {
            Failure::new(
                ErrorKind::Unavailable,
                format!(
                    "no answer from {} within {:?}",
                    peer.endpoint_id, PROBE_TIMEOUT
                ),
            )
        })?;
        peer.rtt_micros
            .store(rtt.as_micros() as u64, Ordering::Relaxed);
        peer.seen().await;
        let label = peer.label.read().await.clone();
        Ok(PingInfo {
            key: peer.endpoint_id.to_string(),
            label,
            path: Peer::describe_path(&conn).map(|(p, ..)| p),
            rtt_ms: rtt.as_secs_f64() * 1000.0,
        })
    }

    async fn handle_uni_stream(
        manager: &Arc<PeerManager>,
        mut recv: iroh::endpoint::RecvStream,
        peer: &Arc<Peer>,
    ) {
        let data = match recv.read_to_end(64 * 1024).await {
            Ok(data) => data,
            Err(e) => {
                warn!("uni stream read error: {}", e);
                return;
            }
        };
        let msg: PeerMessage = match serde_json::from_slice(&data) {
            Ok(msg) => msg,
            Err(e) => {
                warn!("uni stream parse error: {}", e);
                return;
            }
        };
        match msg {
            PeerMessage::ExposedPorts(ports) => {
                info!("{} exposed ports: {:?}", peer.endpoint_id, ports);
                manager.update_peer_ports(peer, ports).await;
            }
            PeerMessage::Connect { port: _ } => {
                warn!("unexpected Connect message on control stream");
            }
            PeerMessage::Enroll { .. } => {
                // Peer is already known; nothing to enroll
            }
            PeerMessage::Error(e) => {
                error!("peer error: {}", e);
            }
        }
    }

    async fn handle_bi_stream(
        grants: &Arc<RwLock<Grants>>,
        services: &Arc<Services>,
        exec_grants: &Arc<DashMap<EndpointId, Vec<String>>>,
        peer: &Arc<Peer>,
        send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
    ) -> Result<()> {
        let mut buf = [0u8; 2];
        recv.read_exact(&mut buf).await?;
        let port = u16::from_be_bytes(buf);

        // The sentinel is not a port: it is a probe or an exec request, and
        // the next four bytes say which. Both are intercepted before the
        // grant/services path -- a probe is answered for every connected peer,
        // being connected is its authorization, and exec is authorized per
        // peer rather than per port. Neither ever becomes a local listener.
        if port == crate::exec::SENTINEL_PORT {
            let mut head = [0u8; 4];
            recv.read_exact(&mut head).await?;
            if &head == PROBE_MAGIC {
                let mut send = send;
                let nonce = recv.read_to_end(64).await.unwrap_or_default();
                let _ = send.write_all(&nonce).await;
                let _ = send.finish();
                return Ok(());
            }
            let Some(command) = exec_grants
                .get(&peer.endpoint_id)
                .map(|e| e.value().clone())
            else {
                warn!("refused exec from ungranted peer {}", peer.endpoint_id);
                return Ok(());
            };
            info!("exec request from {}", peer.endpoint_id);
            // The four bytes already read are the start of the request; hand
            // them back ahead of the rest of the stream.
            let recv = tokio::io::AsyncReadExt::chain(std::io::Cursor::new(head), recv);
            return crate::exec::serve(&command, send, recv).await;
        }

        // A tunnel is served only for a port granted to this specific peer.
        // The grant is the only gate, whichever way the port is backed.
        if !grants.read().await.allows(port, &peer.endpoint_id) {
            warn!(
                "refused tunnel to ungranted port {} from {}",
                port, peer.endpoint_id
            );
            return Ok(());
        }
        info!("tunnel request for port {}", port);
        let _open = TunnelGuard::open(peer);
        services.serve(port, peer.endpoint_id, send, recv).await
    }

    /// Update peer's exposed ports and manage bindings.
    ///
    /// Cross-peer port collisions are resolved here, atomically under the
    /// bind lock: if another peer already holds an announced port, probe
    /// it -- a live holder wins and the announcer is dropped for now, a
    /// stale one is dropped instead and the announcer's bind proceeds in
    /// the same pass. Either way both stay authorized; only the connection
    /// and its listeners go.
    async fn update_peer_ports(self: &Arc<Self>, peer: &Arc<Peer>, new_ports: Vec<u16>) {
        let _guard = self.bind_lock.lock().await;

        // Stop bindings for ports no longer announced
        let old_ports = peer.exposed_ports.read().await.clone();
        for port in &old_ports {
            if !new_ports.contains(port) {
                Self::release_binding(peer, *port).await;
            }
        }

        // Create bindings for new ports. A port with no binding is retried
        // on every announce -- a failed bind never leaves a phantom entry.
        for &port in &new_ports {
            if peer.bindings.contains_key(&port) {
                continue;
            }

            if let Some(holder) = self
                .holder_in_the_way(self.local_for(port), &peer.endpoint_id)
                .await
            {
                // Realistic cause: our own launcher double-issued the
                // port number. Be loud, and drop the announcer's
                // connection -- it stays enrolled, so fixing the number
                // is all it takes to get back in.
                let holder_label = Self::label_for(&holder).await;
                error!(
                    "rejected incoming peer {}: port {} already held by connected peer {} (\"{}\")",
                    peer.endpoint_id, port, holder.endpoint_id, holder_label
                );
                self.disconnect(&peer.endpoint_id, "port collision").await;
                return;
            }

            self.create_binding(peer, port).await;
        }

        *peer.exposed_ports.write().await = new_ports;
    }

    /// Bind one announced port locally. Bind before recording anything: the
    /// listener is live from here, and a failed bind must not leave a phantom
    /// entry, since a port with no binding is retried on the next announce.
    async fn create_binding(&self, peer: &Arc<Peer>, port: u16) {
        match self.try_create_binding(peer, port).await {
            Ok(()) => {
                peer.bind_errors.remove(&port);
            }
            Err(e) => {
                error!("binding port {} failed: {:#}", port, e);
                peer.bind_errors.insert(port, format!("{e:#}"));
            }
        }
    }

    async fn try_create_binding(&self, peer: &Arc<Peer>, port: u16) -> Result<()> {
        let listener = tunnel::bind_listener(self.local_for(port)).await?;
        let local = listener.local_addr()?.port();
        let peer_clone = peer.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) = tunnel::serve_listener(listener, port, &peer_clone).await {
                error!("binding port {} failed: {}", port, e);
            }
        });
        peer.bindings.insert(port, Binding { local, handle });
        info!("created binding for port {} on local port {}", port, local);
        Ok(())
    }

    /// Remap an announced port to a different local port, or clear the remap
    /// with `local: None`. Takes effect immediately: any live binding for the
    /// port is torn down and rebuilt, so a busy port can be moved without
    /// waiting for the peer to re-announce.
    pub async fn set_bind(&self, port: u16, local: Option<u16>) {
        let _guard = self.bind_lock.lock().await;

        match local {
            Some(local) => {
                self.binds.insert(port, local);
            }
            None => {
                self.binds.remove(&port);
            }
        }

        let peers: Vec<Arc<Peer>> = self.peers.iter().map(|e| e.value().clone()).collect();
        for peer in &peers {
            Self::release_binding(peer, port).await;
        }
        // The same collision rule an announcement gets. Remapping onto a local
        // port another peer already holds used to reach `bind_listener` and come
        // back as a bare "address in use" in the log, which names neither the
        // peer holding it nor the fact that a stale holder could have been
        // dropped to make room.
        let local = self.local_for(port);
        for peer in &peers {
            if !peer.exposed_ports.read().await.contains(&port) {
                continue;
            }
            if let Some(holder) = self.holder_in_the_way(local, &peer.endpoint_id).await {
                let holder_label = Self::label_for(&holder).await;
                error!(
                    "cannot bind peer port {} on local port {}: held by connected peer {} (\"{}\")",
                    port, local, holder.endpoint_id, holder_label
                );
                continue;
            }
            self.create_binding(peer, port).await;
        }
    }

    /// Every remap, for persisting. Not the ports themselves -- those are the
    /// peer's to announce -- only the decision this side made about where they
    /// land, which is the part that would otherwise be lost on restart.
    pub fn binds_snapshot(&self) -> std::collections::BTreeMap<u16, u16> {
        self.binds
            .iter()
            .map(|entry| (*entry.key(), *entry.value()))
            .collect()
    }

    /// The local port an announced port binds on, before the OS gets a say.
    fn local_for(&self, port: u16) -> u16 {
        self.binds.get(&port).map(|e| *e.value()).unwrap_or(port)
    }

    /// Another peer (not `exclude`) whose binding already occupies local port
    /// `local`.
    ///
    /// Keyed on the local port rather than the announced one: `bind` broke the
    /// identity between the two, so two peers announcing the same port may now
    /// land on different listeners (no collision), and two different announced
    /// ports may be remapped onto the same one (a collision the announced-port
    /// view cannot see). A local port of 0 asks the OS for a free one, which
    /// cannot collide by construction.
    fn find_holder(&self, local: u16, exclude: &EndpointId) -> Option<Arc<Peer>> {
        if local == 0 {
            return None;
        }
        self.peers
            .iter()
            .find(|e| {
                e.key() != exclude && e.value().bindings.iter().any(|b| b.value().local == local)
            })
            .map(|e| e.value().clone())
    }

    /// Whether another peer's binding stands in the way of `claimant` taking
    /// local port `local`, resolving it where that is possible.
    ///
    /// `Some(holder)` means the way is blocked by a peer that answered a probe,
    /// and the caller must not bind; what to do about the claimant is the
    /// caller's decision, because an announcing peer and an operator's `bind`
    /// deserve different answers. `None` means the way is clear -- either
    /// nothing held it, or what held it was stale and has been dropped in this
    /// same pass.
    ///
    /// Callers hold the bind lock.
    async fn holder_in_the_way(&self, local: u16, claimant: &EndpointId) -> Option<Arc<Peer>> {
        let holder = self.find_holder(local, claimant)?;
        if Self::probe_peer(&holder).await {
            return Some(holder);
        }
        let holder_label = Self::label_for(&holder).await;
        warn!(
            "evicting stale peer {} (\"{}\"): local port {} reclaimed by {}",
            holder.endpoint_id, holder_label, local, claimant
        );
        self.disconnect(&holder.endpoint_id, "stale, port reclaimed")
            .await;
        None
    }

    /// Is this peer's connection actually alive? A connection can look
    /// open for a while after the peer dies, so ask, and take the answer as
    /// the peer's latest sighting.
    async fn probe_peer(peer: &Arc<Peer>) -> bool {
        let Some(conn) = peer.live_connection().await else {
            return false;
        };
        match Self::probe(&conn).await {
            Some(rtt) => {
                peer.rtt_micros
                    .store(rtt.as_micros() as u64, Ordering::Relaxed);
                peer.seen().await;
                true
            }
            None => false,
        }
    }

    /// Release one binding, waiting for its task to finish so the
    /// TcpListener is actually dropped before the port is reused
    async fn release_binding(peer: &Arc<Peer>, port: u16) {
        peer.bind_errors.remove(&port);
        if let Some((_, binding)) = peer.bindings.remove(&port) {
            binding.handle.abort();
            let _ = binding.handle.await;
            info!("removed binding for port {}", port);
        }
    }

    /// Take a peer out of service for this run: close its connection and
    /// release every binding it holds, waiting for the listeners to drop.
    ///
    /// Its authorization is untouched -- the pin stays, the grants naming it
    /// stay, and it stays known here, so it is admitted when it comes back. A
    /// port collision or a missed probe is a transient condition, not a
    /// decision to un-enroll a workload: deleting the pin would mean a workload
    /// that once collided on a port number can never reconnect without a fresh
    /// enrollment token, which is a permanent answer to a temporary problem.
    ///
    /// Callers hold the bind lock where it matters.
    async fn disconnect(&self, endpoint_id: &EndpointId, reason: &str) {
        let Some(peer) = self.peers.get(endpoint_id).map(|e| e.value().clone()) else {
            return;
        };

        if let Some(conn) = peer.connection.write().await.take() {
            conn.close(0u32.into(), reason.as_bytes());
        }
        *peer.connected_since.write().await = None;
        peer.set_error(reason).await;

        let ports: Vec<u16> = peer.bindings.iter().map(|e| *e.key()).collect();
        for port in ports {
            Self::release_binding(&peer, port).await;
        }
        // It will announce again when it reconnects, and until then it is
        // offering nothing we can reach.
        peer.exposed_ports.write().await.clear();

        info!("disconnected peer {} ({})", endpoint_id, reason);
    }

    /// Forget a peer: everything `disconnect` does, plus the things that make it
    /// a peer at all -- its entry here, its connection loop, the grants naming
    /// it, and the pin that authorized it. This is `peer rm`, and nothing else
    /// should reach it.
    async fn forget(&self, endpoint_id: &EndpointId) {
        self.disconnect(endpoint_id, "removed").await;

        if let Some((_, peer)) = self.peers.remove(endpoint_id) {
            peer.removed.store(true, Ordering::Relaxed);
            peer.conn_notify.notify_one();
        }

        // Losing a peer can leave a port with no grantee at all, and a port
        // nobody can reach must not keep its backend. `unexpose` has always
        // followed that rule and so has the record, but this path did not: the
        // backend stayed registered where nothing lists it, and the next
        // `expose` of that port served the removed peer's upstream to whoever
        // was granted it next. It also made a restart disagree with the running
        // daemon, since the record had already retired it.
        let orphaned: Vec<u16> = {
            let mut grants = self.grants.write().await;
            let held = grants.ports_for(endpoint_id);
            grants.revoke_grantee(endpoint_id);
            let left = grants.ports();
            held.into_iter().filter(|p| !left.contains(p)).collect()
        };
        for port in orphaned {
            if self.services.remove(port) {
                info!("retired service on port {}", port);
            }
        }

        if let Err(e) = self.pins.remove(&endpoint_id.to_string()) {
            warn!("failed to remove pin for {}: {}", endpoint_id, e);
        }

        info!("removed peer {}", endpoint_id);
    }

    /// Remove a peer by ticket
    pub async fn remove_peer(&self, ticket: &str) -> Result<()> {
        let endpoint_id: EndpointId = ticket
            .parse()
            .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid ticket: {e}")))?;

        if !self.peers.contains_key(&endpoint_id) {
            // Classified, or it would reach the caller as exit 1 -- an internal
            // error -- for the entirely ordinary case of naming a peer that is
            // not there.
            return Err(Failure::new(ErrorKind::NotFound, "peer not found").into());
        }

        let _guard = self.bind_lock.lock().await;
        self.forget(&endpoint_id).await;
        Ok(())
    }

    /// Handle an incoming connection from a peer. Known peers (added by
    /// ticket or pinned) are reconnected; unknown peers must enroll with a
    /// valid token or are refused.
    pub async fn handle_connection(self: &Arc<Self>, conn: Connection) -> Result<()> {
        let remote_id = conn.remote_id();

        let peer = if let Some(peer) = self.peers.get(&remote_id) {
            let mut conn_guard = peer.connection.write().await;

            // Simultaneous open: both sides dialed at once, so we already hold a
            // live connection and another just arrived. Without a tie-break each
            // side keeps replacing the other's connection -- and closing the one
            // the other is using -- so neither ever settles: a permanent
            // reconnect storm. Resolve it the same way on both sides so exactly
            // one connection survives: the lower-id endpoint keeps its own and
            // rejects the duplicate; the higher-id endpoint yields. Only guards
            // a genuinely live connection, so an ordinary reconnect after a drop
            // still replaces.
            if let Some(existing) = conn_guard.as_ref() {
                if existing.close_reason().is_none()
                    && keeps_over_incoming(self.endpoint.id(), remote_id)
                {
                    drop(conn_guard);
                    conn.close(0u32.into(), b"duplicate");
                    debug!("kept existing connection, rejected duplicate from {remote_id}");
                    return Ok(());
                }
            }

            // Known peer reconnecting (or we are the side that yields) -- close
            // old connection, install new one.
            if let Some(old_conn) = conn_guard.take() {
                old_conn.close(0u32.into(), b"replaced");
            }
            *conn_guard = Some(conn.clone());
            drop(conn_guard);
            *peer.connected_since.write().await = Some(Instant::now());
            *peer.last_error.write().await = None;
            peer.seen().await;

            peer.conn_notify.notify_one();
            info!("{} reconnected", remote_id);
            peer.clone()
        } else {
            // Unknown peer: enroll with a valid token, or nothing
            match self.handle_enrollment(conn.clone()).await? {
                Some(peer) => peer,
                None => return Ok(()),
            }
        };

        // Send our exposed ports to this (authorized) peer
        Self::send_exposed_ports_to_peer(&peer, &self.grants).await;

        Ok(())
    }

    /// Wait for an unknown incoming peer to present an enrollment token.
    /// A valid claim pins its key under the token's label and admits it;
    /// anything else -- no token, bad token, timeout, or a port collision
    /// with a live peer -- closes the connection without pinning or
    /// announcing anything.
    async fn handle_enrollment(self: &Arc<Self>, conn: Connection) -> Result<Option<Arc<Peer>>> {
        let remote_id = conn.remote_id();

        // ExposedPorts can arrive before the Enroll message (separate uni
        // streams); hold on to it and apply after a successful enrollment.
        let mut early_ports: Option<Vec<u16>> = None;

        let claim = tokio::time::timeout(ENROLL_TIMEOUT, async {
            loop {
                let mut recv = conn.accept_uni().await?;
                let data = recv.read_to_end(64 * 1024).await?;
                match serde_json::from_slice::<PeerMessage>(&data) {
                    Ok(PeerMessage::Enroll { token }) => {
                        return Ok::<_, anyhow::Error>(self.tokens.claim(&token));
                    }
                    Ok(PeerMessage::ExposedPorts(ports)) => {
                        early_ports = Some(ports);
                    }
                    _ => {}
                }
            }
        })
        .await;

        let Claim {
            label,
            ports: promised,
            exec,
        } = match claim {
            Ok(Ok(Some(claim))) => claim,
            _ => {
                info!("refused unauthorized peer {}", remote_id);
                conn.close(0u32.into(), b"not authorized");
                return Ok(None);
            }
        };

        // Refuse before pinning if an announced port is held by a live
        // peer. (A stale holder is not dropped here; update_peer_ports
        // below handles it under the bind lock in this same pass.)
        if let Some(ports) = &early_ports {
            for &port in ports {
                if let Some(holder) = self.find_holder(self.local_for(port), &remote_id) {
                    if Self::probe_peer(&holder).await {
                        let holder_label = Self::label_for(&holder).await;
                        error!(
                            "rejected incoming peer {}: port {} already held by connected peer {} (\"{}\")",
                            remote_id,
                            port,
                            holder.endpoint_id,
                            holder_label
                        );
                        conn.close(0u32.into(), b"port collision");
                        return Ok(None);
                    }
                }
            }
        }

        info!("enrolled {} as \"{}\"", remote_id, label);
        self.pins.add(&remote_id.to_string(), &label)?;

        // Adopt an entry that appeared while this peer was presenting its token,
        // rather than replacing it. `peer add` for the same key can land inside
        // the enrollment window, and overwriting what it inserted drops its dial
        // intent and orphans its connection loop -- nothing sets `removed` on a
        // peer that was silently dropped from the map, so that loop runs for the
        // life of the daemon against a peer `list`, `disconnect` and `forget` can
        // no longer see, holding bindings none of them can release.
        let enrolled = Peer::new(
            remote_id,
            Some(label.clone()),
            false,
            None,
            Some(conn.clone()),
        );
        let existing = {
            use dashmap::mapref::entry::Entry;
            match self.peers.entry(remote_id) {
                Entry::Occupied(entry) => Some(entry.get().clone()),
                Entry::Vacant(entry) => {
                    entry.insert(enrolled.clone());
                    None
                }
            }
        };

        let peer = match existing {
            Some(peer) => {
                *peer.label.write().await = Some(label.clone());
                if let Some(old) = peer.connection.write().await.replace(conn) {
                    old.close(0u32.into(), b"replaced");
                }
                // Its loop may be waiting on a dial or on an incoming
                // connection; either way it has one now.
                peer.conn_notify.notify_one();
                peer
            }
            None => {
                self.spawn_connection_loop(enrolled.clone());
                enrolled
            }
        };
        *peer.connected_since.write().await = Some(Instant::now());
        *peer.last_error.write().await = None;
        peer.seen().await;

        // What the invite promised is the daemon's to grant and record. It is
        // reported before the announcement below so the grants are in place by
        // the time this peer hears what it may reach.
        if !promised.is_empty() || exec.is_some() {
            let _ = self.enrolled.send(Enrolled {
                key: remote_id,
                label,
                ports: promised,
                exec,
            });
        }

        if let Some(ports) = early_ports {
            self.update_peer_ports(&peer, ports).await;
        }

        Ok(Some(peer))
    }

    /// Announce to a peer the ports granted to it. Always sent, even when
    /// empty, so a revocation tears down the peer's binding.
    async fn send_exposed_ports_to_peer(peer: &Peer, grants: &Arc<RwLock<Grants>>) {
        let ports = grants.read().await.ports_for(&peer.endpoint_id);
        let msg = PeerMessage::ExposedPorts(ports);

        let conn = peer.connection.read().await;
        if let Some(conn) = conn.as_ref() {
            if let Err(e) = Self::send_message(conn, &msg).await {
                warn!("failed to send ports to {}: {}", peer.endpoint_id, e);
            }
        }
    }

    /// Re-announce grants to every connected peer (each gets its own view)
    pub async fn broadcast_grants(&self) {
        for entry in self.peers.iter() {
            Self::send_exposed_ports_to_peer(entry.value(), &self.grants).await;
        }
    }

    /// Keys of all currently known peers
    pub fn peer_ids(&self) -> Vec<EndpointId> {
        self.peers.iter().map(|e| *e.key()).collect()
    }

    /// List all peers, with everything `status` shows about each
    pub async fn list(&self) -> Vec<PeerInfo> {
        let mut result = Vec::new();
        for entry in self.peers.iter() {
            let peer = entry.value();
            let conn = peer.live_connection().await;
            let (path, tx_bytes, rx_bytes) = match &conn {
                Some(conn) => {
                    let stats = conn.stats();
                    (
                        Peer::describe_path(conn),
                        stats.udp_tx.bytes,
                        stats.udp_rx.bytes,
                    )
                }
                None => (None, 0, 0),
            };
            let (path, rtt, lost_packets, cwnd) = match path {
                Some((p, rtt, lost, cwnd)) => (Some(p), rtt, lost, cwnd),
                None => (None, None, 0, 0),
            };
            result.push(PeerInfo {
                key: peer.endpoint_id.to_string(),
                label: peer.label.read().await.clone(),
                online: conn.is_some(),
                dial: peer.dial.load(Ordering::Relaxed),
                path,
                rtt_ms: rtt.map(|d| d.as_secs_f64() * 1000.0),
                tx_bytes,
                rx_bytes,
                tunnels: peer.tunnels.load(Ordering::Relaxed),
                lost_packets,
                cwnd,
                last_seen_secs: peer.last_seen.read().await.map(|t| t.elapsed().as_secs()),
                connected_secs: peer
                    .connected_since
                    .read()
                    .await
                    .map(|t| t.elapsed().as_secs()),
                last_error: peer.last_error.read().await.clone(),
                they_expose: peer.exposed_ports.read().await.clone(),
                exec: self
                    .exec_grants
                    .get(&peer.endpoint_id)
                    .map(|e| e.value().join(" ")),
            });
        }
        result
    }

    /// List all bindings
    pub async fn list_bindings(&self) -> Vec<BindingInfo> {
        let mut result = Vec::new();
        for entry in self.peers.iter() {
            let peer = entry.value();
            for binding in peer.bindings.iter() {
                result.push(BindingInfo {
                    port: *binding.key(),
                    local: Some(binding.value().local),
                    peer: peer.endpoint_id.to_string(),
                    error: None,
                });
            }
            for failed in peer.bind_errors.iter() {
                result.push(BindingInfo {
                    port: *failed.key(),
                    local: None,
                    peer: peer.endpoint_id.to_string(),
                    error: Some(failed.value().clone()),
                });
            }
        }
        result.sort_by_key(|b| b.port);
        result
    }

    async fn label_for(peer: &Arc<Peer>) -> String {
        peer.label
            .read()
            .await
            .clone()
            .unwrap_or_else(|| "-".to_string())
    }
}

/// Keeps a peer's live tunnel count right for as long as a tunnel is open.
pub struct TunnelGuard(Arc<Peer>);

impl TunnelGuard {
    fn open(peer: &Arc<Peer>) -> Self {
        peer.tunnels.fetch_add(1, Ordering::Relaxed);
        Self(peer.clone())
    }
}

impl Drop for TunnelGuard {
    fn drop(&mut self) {
        self.0.tunnels.fetch_sub(1, Ordering::Relaxed);
    }
}

impl PeerConnection for Arc<Peer> {
    type Guard = TunnelGuard;

    async fn open_tunnel(
        &self,
        port: u16,
    ) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
        // A connection the transport has given up on is refused here, so the
        // client gets a reset now instead of a hang, and the dialer is woken
        // in case it was sitting out a backoff.
        let conn = self.live_connection().await.ok_or_else(|| {
            self.dial_kick.notify_one();
            anyhow!("peer disconnected")
        })?;

        let opened = async {
            let (mut send, recv) = conn.open_bi().await.context("failed to open stream")?;
            // Send the port number as first 2 bytes
            send.write_all(&port.to_be_bytes()).await?;
            Ok::<_, anyhow::Error>((send, recv))
        };
        let streams = match opened.await {
            Ok(streams) => streams,
            Err(e) => {
                self.dial_kick.notify_one();
                return Err(e);
            }
        };

        // Opening a stream proves nothing: QUIC lets this side open one
        // without the peer's say-so. So if the peer has been quiet, check on
        // it now, and take the connection down if it does not answer -- the
        // tunnel just opened fails with it, which is the fast failure the
        // client wants.
        let quiet_for = self
            .last_seen
            .read()
            .await
            .map(|t| t.elapsed())
            .unwrap_or(Duration::MAX);
        if quiet_for > PROBE_IF_UNSEEN_FOR {
            let peer = self.clone();
            tokio::spawn(async move {
                match PeerManager::probe(&conn).await {
                    Some(rtt) => {
                        peer.rtt_micros
                            .store(rtt.as_micros() as u64, Ordering::Relaxed);
                        peer.seen().await;
                    }
                    None => {
                        warn!(
                            "{} did not answer the probe sent with a tunnel; dropping the connection",
                            peer.endpoint_id
                        );
                        peer.set_error(format!(
                            "no answer within {PROBE_TIMEOUT:?} when a tunnel was opened"
                        ))
                        .await;
                        conn.close(0u32.into(), b"probe lost");
                        peer.dial_kick.notify_one();
                    }
                }
            });
        }
        Ok(streams)
    }

    fn track(&self) -> Self::Guard {
        TunnelGuard::open(self)
    }
}

/// Which side keeps its connection when both dialed at once. Decided by node id
/// so both peers reach the same verdict from opposite seats: the lower id keeps
/// its own and rejects the duplicate, the higher id yields. Distinct ids always
/// disagree here, so exactly one side keeps -- which is what makes the pair
/// converge on a single connection instead of trading replacements forever.
fn keeps_over_incoming(local: EndpointId, remote: EndpointId) -> bool {
    local.as_bytes() < remote.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn key(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn simultaneous_open_leaves_exactly_one_keeper() {
        let (a, b) = (key(1), key(2));
        // Seen from each seat, the verdicts must disagree: one keeps, one
        // yields. If both kept (or both yielded) the pair could never settle.
        assert_ne!(
            keeps_over_incoming(a, b),
            keeps_over_incoming(b, a),
            "both sides made the same choice -- the duel would not converge"
        );
    }

    #[test]
    fn the_lower_id_is_the_keeper() {
        let (lo, hi) = (key(1), key(9));
        assert!(keeps_over_incoming(lo, hi), "lower id should keep its own");
        assert!(!keeps_over_incoming(hi, lo), "higher id should yield");
    }
}
