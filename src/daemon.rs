//! Daemon - manages iroh endpoint, peers, and tunnels.

use crate::enroll::{Pins, Tokens};
use crate::exec::ExecRequest;
use crate::grants::Grants;
use crate::peer::{Enrolled, PeerManager};
use crate::protocol::{
    ErrorKind, ExposedInfo, Failure, GrantInfo, Invite, ListInfo, NetInfo, RemapInfo, Request,
    Response, ALPN,
};
use crate::service::Services;
use crate::state::{State, Store};
use crate::tunnel::PeerConnection;
use anyhow::{anyhow, Context, Result};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::QuicTransportConfig;
use iroh::{Endpoint, EndpointId, SecretKey, Watcher};
use std::collections::BTreeSet;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{copy_bidirectional, join, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, RwLock};
use tracing::{error, info, warn};

/// How long a connection may go without a packet from the other side before
/// the transport declares it dead. iroh's default is 30 seconds, and every
/// second of it was a second a client sat on a dead tunnel: a QUIC stream
/// opens locally without the peer's say-so, so nothing failed until this
/// expired. Keep-alives go every 5 seconds, so 15 means three lost in a row.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// How much a single stream may have in flight before the receiver has read
/// it. This is the number that bounds a tunnel's throughput on a long path:
/// bytes per round trip. quinn's default of 1.25MB gave 30 Mbit/s on a
/// 100 Mbit link at 300ms RTT, measured under netem; 16MB gave 75, and 261
/// on a 300 Mbit link where the default managed 31. It is a ceiling, not an
/// allocation: memory is used only for data the reader has not drained yet.
///
/// It is also how far ahead of the link the daemon will read from a local
/// socket, and so how long a closed client keeps the link busy: on a lossy
/// 12 Mbit path 16MB took twenty seconds to drain. 8MB halves that and still
/// allows 200 Mbit/s at 300ms.
const STREAM_WINDOW: u32 = 8 * 1024 * 1024;

/// Streams a peer may have open on one connection at once: one per tunnel,
/// plus the probes. quinn's default of 100 turned a port with a hundred idle
/// clients into a dead connection -- the probe could not open a stream, so
/// it "went unanswered", twice, and the connection was dropped for it.
const MAX_STREAMS: u32 = 4096;

pub struct Daemon {
    /// The iroh endpoint
    endpoint: Endpoint,
    /// Directed grants: which port is exposed to which peer
    grants: Arc<RwLock<Grants>>,
    /// Connected peers
    peers: Arc<PeerManager>,
    /// Enrollment tokens minted by grant-token
    tokens: Arc<Tokens>,
    /// What every service registers against, and what `list` describes from
    services: Arc<Services>,
    /// What the control socket has been told, verbatim -- the thing that is
    /// written out and restored. Deliberately not derived from the live tables
    /// above: those also hold this run's `-e`, `--service` and `--bind`
    /// overlay, and nothing in them says which is which.
    record: RwLock<State>,
    /// Where that record is written so a restart keeps it
    store: Store,
    /// Addresses learned from invites, alongside the usual DNS lookup, so a
    /// `join` dials what the invite said rather than waiting on a lookup
    known_addrs: MemoryLookup,
}

/// Default key location: $XDG_STATE_HOME/ig/key (~/.local/state/ig/key)
fn default_key_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ig").join("key")
}

/// The exclusive claim on a control socket path, held for as long as the daemon
/// runs. Dropping it, or exiting, releases the lock.
struct Claim {
    _lock: std::fs::File,
}

/// Take the claim on `path`, or report who has it.
///
/// The probe below can tell a live daemon from the socket a crash left behind,
/// but "probe, unlink, bind" is three steps and the exclusion has to be one: two
/// daemons starting together can each find nothing alive, each unlink, and each
/// bind, leaving the loser holding a socket that no path reaches -- which is the
/// exact failure the probe exists to prevent. flock(2) settles it in a single
/// step, and the kernel drops it when the process dies, so a crash leaves
/// nothing to clean up and no stale lock to reason about.
///
/// 0600 like everything else here: the lock sits beside a socket that is already
/// the whole control plane.
fn claim_socket_path(path: &Path) -> Result<Claim> {
    use std::os::unix::io::AsRawFd;

    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock = opts
        .open(&lock_path)
        .with_context(|| format!("failed to open {}", lock_path.display()))?;

    // Safety: flock on a descriptor this function owns and has not shared.
    let taken = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if !taken {
        return Err(Failure::new(
            ErrorKind::Conflict,
            format!(
                "a daemon is already listening on {}; stop it first, or pass \
                 a different --socket",
                path.display()
            ),
        )
        .into());
    }
    Ok(Claim { _lock: lock })
}

/// Claim the control socket, or refuse to start.
///
/// Taking over a path a live daemon is bound to is worse than failing: unlinking
/// it does not stop that process, which keeps its peers and its bound ports and
/// simply becomes unreachable by path. What looked like a restart is then two
/// daemons serving the same ports, and `ig status` only ever shows one of them.
/// connect(2) is what separates that from the socket a crash left behind -- a
/// dead one refuses. It runs before the lock so that an unusable path, and a
/// daemon from a build that predates the lock, are both reported for what they
/// are rather than as a lock nobody can explain.
///
/// The bound socket is 0600 because anything that can reach it can expose ports
/// and mint enrollment tokens. The default path lives in /tmp, where the umask
/// would otherwise leave the control plane open to every local user -- which
/// would make a rather poor showing for a tool whose whole claim is that a port
/// goes to exactly the peer you name.
fn bind_control_socket(path: &Path) -> Result<(UnixListener, Claim)> {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => {
            return Err(Failure::new(
                ErrorKind::Conflict,
                format!(
                    "a daemon is already listening on {}; stop it first, or pass \
                     a different --socket",
                    path.display()
                ),
            )
            .into())
        }
        // Nothing there, or nothing alive behind it. The socket is not unlinked
        // yet: that is the step the lock below has to come before.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        // The path itself cannot hold a socket -- too long for sockaddr_un, or
        // a component that is not a directory. There is no ambiguity about who
        // holds it to report, and it is the argument that is wrong, so say so
        // and exit 2 rather than 1.
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            return Err(Failure::new(
                ErrorKind::Invalid,
                format!("{} cannot be a socket path: {e}", path.display()),
            )
            .into())
        }
        Err(e) => {
            return Err(anyhow!(
                "cannot tell whether a daemon holds {}: {e}",
                path.display()
            ))
        }
    }

    // From here on this process is the only one that may touch the path.
    let claim = claim_socket_path(path)?;
    let _ = std::fs::remove_file(path);

    let listener =
        UnixListener::bind(path).with_context(|| format!("failed to bind {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict {}", path.display()))?;
    }

    Ok((listener, claim))
}

/// Load the secret key from `path`, or generate one and persist it there.
/// The key file is 32 raw bytes, created with mode 0600.
fn load_or_create_key(path: &Path) -> Result<SecretKey> {
    if path.exists() {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read key file {}", path.display()))?;
        let bytes: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("key file {} is not 32 bytes", path.display()))?;
        return Ok(SecretKey::from_bytes(&bytes));
    }

    let key = SecretKey::generate(&mut rand::rng());

    if let Some(parent) = path.parent() {
        // 0700 on anything created here. The key beside it is 0600 already, but
        // the pin file is not secret and is still worth protecting: a pin is an
        // authorization, so somewhere another user can write one is somewhere
        // they can grant themselves a peer. A directory that already exists is
        // left as the user set it up.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    let mut file = opts
        .open(path)
        .with_context(|| format!("failed to create key file {}", path.display()))?;
    file.write_all(&key.to_bytes())
        .with_context(|| format!("failed to write key file {}", path.display()))?;

    info!("generated new key at {}", path.display());
    Ok(key)
}

impl Daemon {
    pub async fn new(key_path: &Path, services: Services, record: State) -> Result<Arc<Self>> {
        let secret_key = load_or_create_key(key_path)?;

        let idle = IDLE_TIMEOUT
            .try_into()
            .map_err(|e| anyhow!("idle timeout out of range: {e}"))?;
        // Congestion control stays quinn's Cubic. BBR and a laxer loss
        // threshold were both tried under netem with random loss: results
        // swung fifteenfold between identical runs, and BBR could lose a
        // clean 100 Mbit link to a few Mbit. Nothing that erratic is a
        // default. Random loss remains the one condition where a tunnel is
        // far slower than plain TCP would be, and that is the transport's to
        // fix, not this daemon's.
        let transport = QuicTransportConfig::builder()
            .max_idle_timeout(Some(idle))
            .stream_receive_window(STREAM_WINDOW.into())
            .max_concurrent_bidi_streams(MAX_STREAMS.into())
            // Unacknowledged bytes across every stream. Twice one stream's
            // window rather than quinn's eight times: this is also how much
            // the daemon will absorb from a local socket ahead of the link,
            // and a closed client should not leave the link busy for long.
            .send_window(u64::from(STREAM_WINDOW) * 2)
            .build();
        let known_addrs = MemoryLookup::new();
        let build = |port: u16| {
            let mut builder = Endpoint::builder(iroh::endpoint::presets::N0)
                .secret_key(secret_key.clone())
                .alpns(vec![ALPN.to_vec()])
                .transport_config(transport.clone())
                .address_lookup(known_addrs.clone());
            if port != 0 {
                builder = builder
                    .clear_ip_transports()
                    .bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
                    .context("bind address")?
                    .bind_addr(std::net::SocketAddr::from((
                        std::net::Ipv6Addr::UNSPECIFIED,
                        port,
                    )))
                    .context("bind address")?;
            }
            Ok::<_, anyhow::Error>(builder)
        };
        // The same UDP port every run, so the direct addresses peers already
        // hold for this daemon stay good across a restart. A fresh port each
        // time meant every cached address went stale at once, and a peer with
        // no lookup service in reach had no way back. Chosen here rather than
        // left to the kernel even the first time: asked for port 0, the v4 and
        // v6 sockets come back on two different ports, and only one of them
        // can be remembered.
        let port_path = PathBuf::from(format!("{}.port", key_path.display()));
        let remembered = std::fs::read_to_string(&port_path)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok());
        let mut candidates: Vec<u16> = remembered.into_iter().collect();
        candidates.extend((0..4).map(|_| rand::random_range(49152..=65535u16)));
        candidates.push(0);
        let mut endpoint = None;
        for (i, port) in candidates.iter().copied().enumerate() {
            match build(port)?.bind().await {
                Ok(ep) => {
                    endpoint = Some(ep);
                    break;
                }
                Err(e) if i + 1 < candidates.len() => {
                    warn!("cannot bind port {port} ({e}); trying another");
                }
                Err(e) => return Err(anyhow!("failed to create iroh endpoint: {e}")),
            }
        }
        let endpoint = endpoint.ok_or_else(|| anyhow!("failed to create iroh endpoint"))?;
        let wanted = remembered.unwrap_or(0);
        if let Some(bound) = endpoint.bound_sockets().first().map(|a| a.port()) {
            if bound != wanted {
                if let Err(e) = std::fs::write(&port_path, format!("{bound}\n")) {
                    warn!(
                        "cannot remember port {bound} in {}: {e}",
                        port_path.display()
                    );
                }
            }
        }

        let grants = Arc::new(RwLock::new(Grants::default()));
        let tokens = Arc::new(Tokens::default());

        // Pins live next to the key: <key>.peers.json
        let pins = Pins::new(PathBuf::from(format!("{}.peers.json", key_path.display())));
        let pinned = pins.load()?;

        let (enrolled_tx, enrolled_rx) = mpsc::unbounded_channel();
        let services = Arc::new(services);
        let daemon = Arc::new(Self {
            peers: Arc::new(PeerManager::new(
                endpoint.clone(),
                grants.clone(),
                tokens.clone(),
                pins,
                services.clone(),
                enrolled_tx,
            )),
            endpoint,
            grants,
            tokens,
            services,
            record: RwLock::new(record),
            store: Store::new(key_path),
            known_addrs,
        });

        for pin in pinned {
            if let Err(e) = daemon.peers.add_pinned(&pin.key, &pin.label).await {
                error!("failed to load pinned peer {}: {}", pin.key, e);
            }
        }

        tokio::spawn(daemon.clone().apply_enrollments(enrolled_rx));
        tokio::spawn(daemon.clone().watch_network());

        Ok(daemon)
    }

    /// Grant what an invite promised, once the peer it was for has enrolled.
    ///
    /// This is the one path other than a control-socket request that edits the
    /// record, and it is still the socket's doing: the grants were declared
    /// there, in `invite`, and only their grantee was unknown until now.
    async fn apply_enrollments(self: Arc<Self>, mut enrolled: mpsc::UnboundedReceiver<Enrolled>) {
        while let Some(Enrolled {
            key,
            label,
            ports,
            exec,
        }) = enrolled.recv().await
        {
            let key_str = key.to_string();
            for &port in &ports {
                if let Err(e) = self.expose(port, &[key]).await {
                    error!("granting {port} to enrolled peer {key}: {e:#}");
                }
            }
            if let Some(command) = &exec {
                if let Err(e) = self.peers.set_exec_grant(&key_str, command.clone()) {
                    error!("exec grant for enrolled peer {key}: {e:#}");
                }
            }
            let result = self
                .remember(|r| {
                    for &port in &ports {
                        r.grant(port, std::slice::from_ref(&key_str), None);
                    }
                    if let Some(command) = &exec {
                        r.exec_grant(&key_str, command.clone());
                    }
                })
                .await;
            match result {
                Ok(()) => info!(
                    "\"{label}\" ({key}) enrolled with port(s) {ports:?}{}",
                    if exec.is_some() { " and exec" } else { "" }
                ),
                Err(e) => error!("recording what \"{label}\" was granted: {e:#}"),
            }
            // The grants landed after the announcement that went out on
            // enrollment; tell the peer again so it binds them now.
            self.peers.broadcast_grants().await;
        }
    }

    /// Kick every dialer whenever this endpoint's own addresses change. That
    /// is the signal that the machine's network changed -- woke up, moved
    /// Wi-Fi, got a relay back -- and the moment a stalled reconnect should
    /// stop waiting out its backoff.
    async fn watch_network(self: Arc<Self>) {
        let mut addrs = self.endpoint.watch_addr();
        loop {
            match addrs.updated().await {
                Ok(addr) => {
                    info!(
                        "network changed: {} address(es), relay {}",
                        addr.addrs.len(),
                        addr.relay_urls()
                            .next()
                            .map(|u| u.to_string())
                            .unwrap_or_else(|| "none".into())
                    );
                    self.peers.kick_dialers();
                }
                Err(_) => return,
            }
        }
    }

    /// Everything the endpoint has learned about the network it is on.
    fn net_info(&self) -> NetInfo {
        let addr = self.endpoint.addr();
        let mut info = NetInfo {
            relay: addr.relay_urls().next().map(|u| u.to_string()),
            addrs: addr.ip_addrs().map(|a| a.to_string()).collect(),
            ..NetInfo::default()
        };
        if let Some(report) = self.endpoint.net_report().get() {
            info.reported = true;
            info.udp_v4 = report.udp_v4;
            info.udp_v6 = report.udp_v6;
            info.global_v4 = report.global_v4.map(|a| a.to_string());
            info.global_v6 = report.global_v6.map(|a| a.to_string());
            info.mapping_varies_by_dest = report.mapping_varies_by_dest();
            info.captive_portal = report.captive_portal;
            info.relay_latency_ms = report
                .relay_latency
                .iter()
                .map(|(_, url, latency)| (url.to_string(), latency.as_secs_f64() * 1000.0))
                .collect();
            info.relay_latency_ms
                .sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            info.relay_latency_ms.dedup_by(|a, b| a.0 == b.0);
        }
        info
    }

    /// Mint an invite: this daemon's address and a token that grants `ports`.
    fn invite(&self, label: String, ports: Vec<u16>, exec: Option<Vec<String>>) -> String {
        let token = self.tokens.mint(label, ports, exec);
        Invite {
            // Trimmed the way `send` trims its ticket: with a relay in it the
            // direct addresses only make the string unpasteable.
            addr: crate::transfer::trim_addrs(self.endpoint.addr()),
            token,
            name: hostname(),
        }
        .to_string()
    }

    /// The bare key. An address with relay and direct addresses is what an
    /// invite carries; by itself the key is enough to dial, via lookup.
    pub fn ticket(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// Edit the record and write it out, as one step.
    ///
    /// Only the control socket reaches this. A failure is returned rather than
    /// logged: the change did take effect in memory, but reporting success for
    /// something that will vanish at the next restart is precisely the bug the
    /// state file exists to close.
    ///
    /// Everything a request changes about the record goes through here, so
    /// "what is remembered" is a short list of call sites rather than a
    /// property of whatever the live tables happen to hold.
    async fn remember(&self, edit: impl FnOnce(&mut State)) -> Result<()> {
        let mut record = self.record.write().await;
        edit(&mut record);
        // The write ends in fsync, so it goes to a blocking thread: a runtime
        // thread parked on a busy disk is a runtime thread not copying bytes for
        // every tunnel this daemon is carrying. The record lock is deliberately
        // held across it -- it is the only thing keeping two edits from reaching
        // the file in the opposite order to the one they were made in.
        let state = record.clone();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.save(&state))
            .await
            .context("the state write did not finish")?
    }

    /// Apply the restored record to the live tables. Runs before any startup
    /// declaration, so `--service`, `-e` and `--bind` layer over it for this run
    /// without joining it.
    async fn apply_record(&self) -> Result<()> {
        let record = self.record.read().await.clone();
        if !record.is_empty() {
            info!(
                "restored {} grant(s), {} service(s), {} bind(s)",
                record.grants.len(),
                record.services.len(),
                record.binds.len()
            );
        }
        for (port, spec) in record.services {
            // A --service file already claimed this port: it is what the
            // operator just edited, so it wins over what an earlier run
            // happened to be told. The record keeps its own version, so
            // dropping --service later brings that one back.
            if !self.services.contains(port) {
                self.services.register(port, spec)?;
            }
        }
        {
            let mut grants = self.grants.write().await;
            for (port, key) in &record.grants {
                match parse_key(key) {
                    Ok(id) => grants.add(*port, id),
                    Err(e) => warn!("dropping unreadable grant for port {port}: {e}"),
                }
            }
        }
        for (port, local) in record.binds {
            self.peers.set_bind(port, Some(local)).await;
        }
        for (_, addr) in record.known_addrs {
            self.known_addrs.add_endpoint_info(addr);
        }
        for peer in record.dial_peers {
            match parse_key(&peer) {
                Ok(id) => self.peers.ensure_dial_peer(id, None).await,
                Err(e) => warn!("dropping unreadable dial peer {peer}: {e}"),
            }
        }
        for (key, command) in record.exec_grants {
            if let Err(e) = self.peers.set_exec_grant(&key, command) {
                warn!("dropping unreadable exec grant for {key}: {e}");
            }
        }
        Ok(())
    }

    /// Grant `port` to each peer in `to` and re-announce
    pub async fn expose(&self, port: u16, to: &[EndpointId]) -> Result<()> {
        {
            let mut grants = self.grants.write().await;
            for grantee in to {
                grants.add(port, *grantee);
            }
        }
        self.peers.broadcast_grants().await;
        info!("exposed port {} to {} peer(s)", port, to.len());
        Ok(())
    }

    /// Revoke grants for `port` (all of them, or just `to`) and re-announce.
    ///
    /// A port whose last grantee goes away retires its service with it: the
    /// port is gone, and leaving a backend registered for it would be a
    /// half-deleted thing `list` cannot show. The rule is on the state, not on
    /// the command -- revoking the one remaining grantee by name reaches the
    /// same place as revoking them all, and must land the same way.
    pub async fn unexpose(&self, port: u16, to: Option<EndpointId>) -> Result<()> {
        let ungranted = {
            let mut grants = self.grants.write().await;
            grants.remove(port, to);
            !grants.ports().contains(&port)
        };
        if ungranted && self.services.remove(port) {
            info!("retired service on port {}", port);
        }
        self.peers.broadcast_grants().await;
        info!("unexposed port {}", port);
        Ok(())
    }

    pub async fn list(&self) -> ListInfo {
        let grants = self.grants.read().await;
        let addr = self.endpoint.addr();
        let relay = addr.relay_urls().next().map(|u| u.to_string());
        let addrs = addr.ip_addrs().map(|a| a.to_string()).collect();
        let peers = self.peers.list().await;
        let bindings = self.peers.list_bindings().await;
        ListInfo {
            me: self.endpoint.id().to_string(),
            relay,
            addrs,
            peers,
            i_expose: grants
                .ports()
                .into_iter()
                .map(|port| ExposedInfo {
                    backend: self.services.describe(port),
                    port,
                })
                .collect(),
            grants: grants
                .all()
                .into_iter()
                .map(|(port, to)| GrantInfo {
                    port,
                    to: to.to_string(),
                })
                .collect(),
            bindings,
            remaps: self
                .peers
                .binds_snapshot()
                .into_iter()
                .map(|(port, local)| RemapInfo { port, local })
                .collect(),
        }
    }

    /// Accept incoming peer connections
    pub async fn accept_loop(self: Arc<Self>) {
        loop {
            match self.endpoint.accept().await {
                Some(incoming) => {
                    let this = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = this.handle_incoming(incoming).await {
                            error!("error handling incoming connection: {}", e);
                        }
                    });
                }
                None => {
                    info!("endpoint closed");
                    break;
                }
            }
        }
    }

    async fn handle_incoming(&self, incoming: iroh::endpoint::Incoming) -> Result<()> {
        let conn = incoming.accept()?.await?;
        self.peers.handle_connection(conn).await
    }

    /// Handle a request from the CLI client.
    ///
    /// Every mutating arm validates fully before it changes anything, so
    /// `dry_run` can return the same verdict the real run would reach by
    /// stopping just short of the mutation. That is only trustworthy because
    /// validation comes first everywhere -- keep it that way.
    pub async fn handle_request(self: &Arc<Self>, request: Request) -> Response {
        match request {
            Request::AddPeer {
                ticket,
                enroll,
                dry_run,
            } => {
                let id = match parse_key(&ticket) {
                    Ok(id) => id,
                    Err(e) => return Response::error(e),
                };
                if dry_run {
                    return Response::done(true, format!("dial peer {id}"));
                }
                match self.peers.add_peer(&ticket, enroll).await {
                    Ok(()) => match self.remember(|r| r.dial_peer(&id.to_string())).await {
                        Ok(()) => Response::done(false, format!("dialing peer {ticket}")),
                        Err(e) => Response::error(e),
                    },
                    Err(e) => Response::error(e),
                }
            }

            Request::RemovePeer { ticket, dry_run } => {
                // Recorded under the key's own spelling, not the one that was
                // typed, so an uppercase ticket still revokes what a lowercase
                // one granted.
                let id = match parse_key(&ticket) {
                    Ok(id) => id.to_string(),
                    Err(e) => return Response::error(e),
                };
                if dry_run {
                    return Response::done(true, format!("disconnect from peer {id}"));
                }
                match self.peers.remove_peer(&ticket).await {
                    // remove_peer revokes that peer's grants, so the record has
                    // to follow or a restart would hand them back. A runtime
                    // eviction deliberately does not come through here: it did
                    // not mean "forget this peer", so the record keeps its
                    // grants and a restart restores them.
                    Ok(()) => match self.remember(|r| r.forget_peer(&id)).await {
                        Ok(()) => Response::done(false, format!("removed peer {ticket}")),
                        Err(e) => Response::error(e),
                    },
                    Err(e) => Response::error(e),
                }
            }

            Request::Expose {
                port,
                to,
                backend,
                dry_run,
            } => {
                // Resolve grantees before registering: a typo in --to must not
                // leave a backend declared for a port nobody can reach.
                let grantees: Result<Vec<EndpointId>> = if to.is_empty() {
                    let ids = self.peers.peer_ids();
                    if ids.is_empty() {
                        Err(Failure::new(
                            ErrorKind::Invalid,
                            "no peers to grant to; use --to <key>",
                        )
                        .into())
                    } else {
                        Ok(ids)
                    }
                } else {
                    to.iter().map(|k| parse_key(k)).collect()
                };
                let grantees = match grantees {
                    Ok(g) => g,
                    Err(e) => return Response::error(e),
                };

                // Validating the spec here is what lets --dry-run reject a bad
                // route table without registering it.
                if let Some(spec) = &backend {
                    if let Err(e) = spec.validate(port) {
                        return Response::error(e);
                    }
                }
                let served = match &backend {
                    Some(spec) => spec.describe(),
                    None => self.services.describe(port),
                };
                let detail = format!(
                    "expose {port} to {} peer(s), served by {served}",
                    grantees.len()
                );
                if dry_run {
                    return Response::done(true, detail);
                }

                if let Some(spec) = &backend {
                    if let Err(e) = self.services.register(port, spec.clone()) {
                        return Response::error(e);
                    }
                }
                let keys: Vec<String> = grantees.iter().map(EndpointId::to_string).collect();
                match self.expose(port, &grantees).await {
                    Ok(()) => match self
                        .remember(|r| r.grant(port, &keys, backend.as_ref()))
                        .await
                    {
                        Ok(()) => Response::done(false, detail),
                        Err(e) => Response::error(e),
                    },
                    Err(e) => Response::error(e),
                }
            }

            Request::Unexpose { port, to, dry_run } => {
                let grantee = match to.as_deref().map(parse_key).transpose() {
                    Ok(g) => g,
                    Err(e) => return Response::error(e),
                };
                let detail = match grantee {
                    Some(g) => format!("revoke {port} from {g}"),
                    None => format!("revoke every grant for {port}"),
                };
                if dry_run {
                    return Response::done(true, detail);
                }
                let key = grantee.map(|g| g.to_string());
                match self.unexpose(port, grantee).await {
                    Ok(()) => match self.remember(|r| r.revoke(port, key.as_deref())).await {
                        Ok(()) => Response::done(false, detail),
                        Err(e) => Response::error(e),
                    },
                    Err(e) => Response::error(e),
                }
            }

            Request::Bind {
                port,
                local,
                dry_run,
            } => {
                let detail = match local {
                    Some(0) => format!("bind peer port {port} on a free local port"),
                    Some(l) => format!("bind peer port {port} on local port {l}"),
                    None => format!("bind peer port {port} on {port} again"),
                };
                if dry_run {
                    return Response::done(true, detail);
                }
                self.peers.set_bind(port, local).await;
                match self.remember(|r| r.remap(port, local)).await {
                    Ok(()) => Response::done(false, detail),
                    Err(e) => Response::error(e),
                }
            }

            Request::Pin {
                key,
                label,
                dry_run,
            } => {
                match parse_key(&key) {
                    Err(e) => return Response::error(e),
                    Ok(id) if dry_run => {
                        return Response::done(true, format!("pin {id} as \"{label}\""))
                    }
                    Ok(_) => {}
                }
                match self.peers.pin_peer(&key, &label).await {
                    Ok(()) => Response::done(false, format!("pinned {key} as \"{label}\"")),
                    Err(e) => Response::error(e),
                }
            }

            Request::List | Request::ListPeers | Request::ListPorts => {
                Response::List(self.list().await)
            }
            Request::Ticket => Response::Ticket(self.ticket()),
            Request::GrantToken { label, ports, exec } => {
                Response::Token(self.tokens.mint(label, ports, exec))
            }
            Request::Invite { label, ports, exec } => {
                if let Some(command) = &exec {
                    if command.is_empty() || command[0].is_empty() {
                        return Response::error(
                            Failure::new(ErrorKind::Invalid, "exec grant needs a command").into(),
                        );
                    }
                }
                Response::Invite(self.invite(label, ports, exec))
            }

            Request::Join { invite, dry_run } => {
                let invite: Invite = match invite.parse() {
                    Ok(i) => i,
                    Err(e) => {
                        return Response::error(
                            Failure::new(ErrorKind::Invalid, format!("not an invite: {e}")).into(),
                        )
                    }
                };
                let id = invite.addr.id;
                if id == self.endpoint.id() {
                    return Response::error(
                        Failure::new(ErrorKind::Invalid, "that invite is from this daemon").into(),
                    );
                }
                if dry_run {
                    return Response::done(true, format!("join {id}"));
                }
                // The addresses are a head start for the dial; the id is what
                // it is to, so a stale address still resolves the usual way.
                self.known_addrs.add_endpoint_info(invite.addr.clone());
                match self
                    .peers
                    .add_peer_named(&id.to_string(), Some(invite.token), invite.name)
                    .await
                {
                    Ok(()) => match self
                        .remember(|r| {
                            r.dial_peer(&id.to_string());
                            r.know_addr(invite.addr);
                        })
                        .await
                    {
                        Ok(()) => Response::done(false, format!("joining {id}")),
                        Err(e) => Response::error(e),
                    },
                    Err(e) => Response::error(e),
                }
            }

            Request::Ping { peer } => match self.peers.ping(&peer).await {
                Ok(info) => Response::Ping(info),
                Err(e) => Response::error(e),
            },

            Request::NetReport => Response::NetReport(self.net_info()),

            Request::ExecGrant {
                key,
                command,
                dry_run,
            } => {
                if command.is_empty() || command[0].is_empty() {
                    return Response::error(
                        Failure::new(ErrorKind::Invalid, "exec grant needs a command").into(),
                    );
                }
                if let Err(e) = parse_key(&key) {
                    return Response::error(e);
                }
                let summary = format!("allow {key} to exec `{}`", command.join(" "));
                if dry_run {
                    return Response::done(true, summary);
                }
                if let Err(e) = self.peers.set_exec_grant(&key, command.clone()) {
                    return Response::error(e);
                }
                if let Err(e) = self.remember(|s| s.exec_grant(&key, command)).await {
                    return Response::error(e);
                }
                Response::done(false, summary)
            }

            Request::ExecRevoke { key, dry_run } => {
                if let Err(e) = parse_key(&key) {
                    return Response::error(e);
                }
                if dry_run {
                    return Response::done(true, format!("revoke exec from {key}"));
                }
                let had = match self.peers.remove_exec_grant(&key) {
                    Ok(had) => had,
                    Err(e) => return Response::error(e),
                };
                if let Err(e) = self.remember(|s| s.exec_revoke(&key)).await {
                    return Response::error(e);
                }
                let detail = if had {
                    format!("revoked exec from {key}")
                } else {
                    format!("{key} had no exec grant")
                };
                Response::done(false, detail)
            }

            // Exec is a stream, not a single reply; handle_client intercepts it
            // before this point. Reaching here means a caller sent it on the
            // plain request path, which cannot carry the byte stream.
            Request::Exec { .. } => Response::error(
                Failure::new(ErrorKind::Internal, "exec must be run through `ig exec`").into(),
            ),
        }
    }
}

/// This machine's name, for the other side of an invite to show.
fn hostname() -> Option<String> {
    let name = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())?;
    Some(name.split('.').next().unwrap_or(&name).to_string())
}

/// Parse an endpoint id, classified so a typo exits 2 rather than 1.
fn parse_key(key: &str) -> Result<EndpointId> {
    key.parse()
        .map_err(|e| Failure::new(ErrorKind::Invalid, format!("invalid peer key: {e}")).into())
}

/// Everything `ig daemon` was invoked with.
pub struct Options {
    /// Fallback address for ports with no service declared
    pub host: IpAddr,
    /// Peers to add on startup
    pub peers: Vec<String>,
    /// Ports to expose to those peers on startup
    pub ports: Vec<u16>,
    /// Where the secret key lives
    pub key_path: Option<PathBuf>,
    /// One-time enrollment token to present to `peers`
    pub enroll: Option<String>,
    /// REMOTE:LOCAL port remaps to apply on startup
    pub binds: Vec<(u16, u16)>,
    /// Service declarations to apply on startup
    pub service_configs: Vec<PathBuf>,
}

/// Run the daemon
pub async fn run(socket_path: &Path, opts: Options) -> Result<()> {
    let Options {
        host,
        peers,
        ports,
        key_path,
        enroll,
        binds,
        service_configs,
    } = opts;
    // Apply the startup file before touching anything else: it makes the same
    // declarations `expose` makes, and a bad one should fail the daemon at
    // startup rather than on the first request that hits it.
    let services = Services::new(host);
    for path in &service_configs {
        for (port, spec) in crate::service::load_service_file(path)? {
            services
                .register_new(port, spec)
                .with_context(|| format!("in service config {}", path.display()))?;
        }
    }
    // Claimed before anything else runs. The socket is the only thing making
    // two daemons on one path mutually exclusive, so binding it first is what
    // keeps the window between "is anyone there" and "I am now there" from
    // spanning the whole of startup. Nothing is accepted until the loop below,
    // so an early client waits rather than talking to a half-built daemon.
    // `_claim` is the exclusive hold on this path; it lives as long as the
    // daemon does, which is the whole of this function.
    let (listener, _claim) = bind_control_socket(socket_path)?;

    let key_path = key_path.unwrap_or_else(default_key_path);
    // Read before the endpoint is built, so a file this build cannot understand
    // stops the daemon rather than being half-applied and written back.
    let restored = Store::new(&key_path).load()?;
    let daemon = Daemon::new(&key_path, services, restored).await?;

    // What a previous run was told, then this run's declarations over the top.
    // A --service file already applied above keeps its port; everything else
    // comes back exactly as it was left.
    daemon.apply_record().await?;

    for (remote, local) in binds {
        daemon.peers.set_bind(remote, Some(local)).await;
    }

    // After restore, so a service that came back from the file is granted too.
    let service_ports = daemon.services.ports();

    println!("Ticket: {}", daemon.ticket());
    info!("daemon started, host={}, key={}", host, key_path.display());

    // -e ports are granted to the -a peers: expose these ports to those
    // peers, and to no one else. Service ports join them -- declaring a service
    // is already a statement that the port should be served.
    let grantees: Vec<EndpointId> = peers.iter().filter_map(|t| t.parse().ok()).collect();
    let ports: BTreeSet<u16> = ports.into_iter().chain(service_ports).collect();
    if !ports.is_empty() && grantees.is_empty() {
        warn!("nothing to grant to: ports are granted to no one; use -a or expose --to");
    }
    for &port in &ports {
        daemon.expose(port, &grantees).await?;
    }

    // Add peers specified on command line, presenting the enroll token if given
    for ticket in &peers {
        match daemon.peers.add_peer(ticket, enroll.clone()).await {
            Ok(()) => {
                info!("added peer {}", ticket);
            }
            Err(e) => {
                error!("failed to add peer {}: {}", ticket, e);
            }
        }
    }

    // Announce grants to the newly added peers
    if !peers.is_empty() {
        daemon.peers.broadcast_grants().await;
    }

    // Start accepting peer connections
    let accept_daemon = daemon.clone();
    tokio::spawn(async move {
        accept_daemon.accept_loop().await;
    });

    info!("listening on {:?}", socket_path);

    // Leave cleanly on the supervisor's stop signal. A daemon that just dies
    // sends no CONNECTION_CLOSE, so every peer sits on the dead connection
    // until the idle timeout says so; closing the endpoint tells them now,
    // and `ig restart` comes back in a second instead of twenty.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("cannot listen for SIGTERM")?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("cannot listen for SIGINT")?;

    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = terminate.recv() => {
                info!("stopping: SIGTERM");
                break;
            }
            _ = interrupt.recv() => {
                info!("stopping: SIGINT");
                break;
            }
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            // Retry rather than return. Returning ends `run`, which ends the
            // process, so a transient accept failure -- out of descriptors, a
            // client gone between connect and accept -- would drop every peer
            // and every tunnel this daemon is carrying over a condition that
            // clears on its own. `tunnel::serve_listener` treats the same
            // failure the same way, and this is the listener whose loss costs
            // more.
            Err(e) => {
                warn!("accept on the control socket failed, retrying: {e}");
                tokio::time::sleep(crate::tunnel::ACCEPT_RETRY).await;
                continue;
            }
        };
        let daemon = daemon.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, daemon).await {
                error!("client error: {}", e);
            }
        });
    }

    daemon.peers.close_all("daemon stopping").await;
    // Bounded: a peer that is not answering must not hold the stop up.
    let _ = tokio::time::timeout(Duration::from_secs(2), daemon.endpoint.close()).await;
    Ok(())
}

async fn handle_client(stream: UnixStream, daemon: Arc<Daemon>) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    reader.read_line(&mut line).await?;
    let request: Request = serde_json::from_str(&line)?;

    // Exec is the one request with no single reply: on success this same
    // connection becomes the raw exec byte stream, which the daemon proxies to
    // a sentinel stream on the peer. Everything else is one request, one line.
    if let Request::Exec { peer, args, cwd } = request {
        return proxy_exec(reader, writer, &daemon, peer, args, cwd).await;
    }

    let response = daemon.handle_request(request).await;
    let response_json = serde_json::to_string(&response)?;

    writer.write_all(response_json.as_bytes()).await?;
    writer.write_all(b"\n").await?;

    Ok(())
}

/// Bridge an `ig exec` client to the peer's exec handler. Answers one Response
/// line -- Error if the stream cannot be set up, Done once it is -- and on Done
/// copies bytes both ways until either end closes. The BufReader may already
/// hold stdin the client sent ahead of the ack; copy_bidirectional reads that
/// buffer first, so nothing is lost.
async fn proxy_exec(
    reader: BufReader<OwnedReadHalf>,
    mut writer: OwnedWriteHalf,
    daemon: &Arc<Daemon>,
    peer: String,
    args: Vec<String>,
    cwd: Option<String>,
) -> Result<()> {
    async fn reply_error(writer: &mut OwnedWriteHalf, err: anyhow::Error) -> Result<()> {
        let json = serde_json::to_string(&Response::error(err))?;
        writer.write_all(json.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    let peer = match daemon.peers.resolve_connected(&peer).await {
        Ok(peer) => peer,
        Err(e) => return reply_error(&mut writer, e).await,
    };
    let (mut send, recv) = match peer.open_tunnel(crate::exec::SENTINEL_PORT).await {
        Ok(halves) => halves,
        Err(e) => return reply_error(&mut writer, e).await,
    };
    // The header the peer's serve reads first. Written here, from the request,
    // so the client only has to speak stdin and read output.
    if let Err(e) = crate::exec::write_request(&mut send, &ExecRequest { args, cwd }).await {
        return reply_error(&mut writer, e).await;
    }

    let ack = serde_json::to_string(&Response::done(false, String::new()))?;
    writer.write_all(ack.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;

    let mut client = join(reader, writer);
    let mut remote = join(recv, send);
    // A reset either way is how a client or peer hangs up; not the daemon's
    // problem, and the peer's KillGroup guard reaps the child regardless.
    let _ = copy_bidirectional(&mut client, &mut remote).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_persists_across_loads() {
        let dir = std::env::temp_dir().join(format!("ig-key-test-{}", std::process::id()));
        let path = dir.join("key");

        let first = load_or_create_key(&path).unwrap();
        let second = load_or_create_key(&path).unwrap();
        assert_eq!(first.to_bytes(), second.to_bytes());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_malformed_key_file() {
        let dir = std::env::temp_dir().join(format!("ig-badkey-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::write(&path, b"too short").unwrap();

        assert!(load_or_create_key(&path).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
