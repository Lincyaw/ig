//! Protocol definitions for daemon<->client and peer<->peer communication.

use crate::service::BackendSpec;
use iroh::EndpointAddr;
use iroh_tickets::Ticket;
use serde::{Deserialize, Serialize};

/// ALPN protocol identifier.
///
/// Deliberately still pai-sho's: the peer-to-peer messages in this file are
/// unchanged from upstream, so the two remain wire compatible. Everything this
/// fork adds -- what a port is backed by, where it binds locally -- is decided
/// on one side and never crosses the link. Change this only when that stops
/// being true.
pub const ALPN: &[u8] = b"PAI_SHO/1";

// ============================================================================
// Client <-> Daemon (over Unix socket)
// ============================================================================

/// Request from CLI client to daemon
#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    AddPeer {
        ticket: String,
        /// Enrollment token to present while connecting, when the peer has not
        /// pinned this daemon yet.
        enroll: Option<String>,
        dry_run: bool,
    },
    RemovePeer {
        ticket: String,
        dry_run: bool,
    },
    /// Grant `port` to `to`; empty `to` grants to all currently known peers.
    /// `backend` declares what the port is served by; absent keeps whatever is
    /// already declared, or the `--host:<port>` default.
    Expose {
        port: u16,
        to: Vec<String>,
        backend: Option<BackendSpec>,
        dry_run: bool,
    },
    /// Bind a peer's `port` to a different local port. `local` of None clears
    /// the override, and 0 asks the OS for any free port.
    Bind {
        port: u16,
        local: Option<u16>,
        dry_run: bool,
    },
    /// Revoke grants for `port`; `to` limits it to one grantee
    Unexpose {
        port: u16,
        to: Option<String>,
        dry_run: bool,
    },
    /// Everything: peers, exposed ports, bindings
    List,
    /// Peers only
    ListPeers,
    /// Exposed ports and their grants only
    ListPorts,
    Ticket,
    /// Mint a one-time enrollment token. `ports` are granted to whoever
    /// claims it, and `exec` lets them exec here, so one token can carry
    /// everything a new peer is meant to get.
    GrantToken {
        label: String,
        #[serde(default)]
        ports: Vec<u16>,
        #[serde(default)]
        exec: Option<Vec<String>>,
    },
    /// The same, wrapped with this daemon's address into one string the other
    /// side can `join` with.
    Invite {
        label: String,
        ports: Vec<u16>,
        exec: Option<Vec<String>>,
    },
    /// Dial the daemon an invite names, presenting its token.
    Join {
        invite: String,
        dry_run: bool,
    },
    /// One application round trip to a connected peer
    Ping {
        peer: String,
    },
    /// What the endpoint knows about its own network
    NetReport,
    /// Permit `key` to run `command` over `ig exec`. Replaces any command that
    /// peer already had. Default deny: a peer not granted cannot exec.
    ExecGrant {
        key: String,
        command: Vec<String>,
        dry_run: bool,
    },
    /// Withdraw a peer's permission to exec.
    ExecRevoke {
        key: String,
        dry_run: bool,
    },
    /// Run a command on a connected peer and stream its stdio back. Unlike
    /// every other request this does not get a single JSON reply: the daemon
    /// answers one `Response` line (the `Done` ack, or an `Error`), and on the
    /// ack the same connection carries the exec byte stream -- stdin up,
    /// stdout/stderr/exit down.
    Exec {
        /// The peer to run on: a full key, a key prefix, or an enrolment label.
        peer: String,
        /// Appended to the command the peer's exec grant declared.
        args: Vec<String>,
        /// Directory to run in on the peer.
        cwd: Option<String>,
    },
    /// Pin a peer's key under a label without a token (host-attested)
    Pin {
        key: String,
        label: String,
        dry_run: bool,
    },
}

/// Why a request failed, in the terms a caller can act on.
///
/// This is what the client turns into an exit code. Without it every caller
/// has to classify failures by grepping the message, which breaks the moment
/// the wording changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The request was malformed: an unparseable key, a bad backend spec
    Invalid,
    /// The thing named does not exist, or could not be reached
    NotFound,
    /// It already exists, or something else holds it
    Conflict,
    /// Refused on authorization grounds
    Denied,
    /// The daemon could not be reached at all
    Unavailable,
    /// Anything else
    Internal,
}

impl ErrorKind {
    /// Every kind. `--dump-schema` walks this instead of carrying its own copy
    /// of the exit code table, which could drift from `exit_code` below.
    pub const ALL: [ErrorKind; 6] = [
        ErrorKind::Internal,
        ErrorKind::Invalid,
        ErrorKind::NotFound,
        ErrorKind::Denied,
        ErrorKind::Conflict,
        ErrorKind::Unavailable,
    ];

    /// Exit code for this failure. 0-9 are kept portable; see docs/CONTRACT.md.
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorKind::Invalid => 2,
            ErrorKind::NotFound => 3,
            ErrorKind::Denied => 4,
            ErrorKind::Conflict => 5,
            ErrorKind::Unavailable => 7,
            ErrorKind::Internal => 1,
        }
    }

    /// One line, for the schema. Exhaustive on purpose: a new kind cannot be
    /// added without deciding what to call it here.
    pub fn describe(self) -> &'static str {
        match self {
            ErrorKind::Invalid => "invalid arguments or request",
            ErrorKind::NotFound => "not found",
            ErrorKind::Denied => "denied",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Unavailable => "daemon unavailable",
            ErrorKind::Internal => "internal error",
        }
    }
}

/// An error carrying its kind, so the daemon classifies once and every caller
/// agrees. Attached to `anyhow` chains and recovered by downcast.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The kind of an arbitrary error: whatever it was tagged with, or
    /// Internal if it was never classified.
    pub fn kind_of(err: &anyhow::Error) -> ErrorKind {
        err.chain()
            .find_map(|e| e.downcast_ref::<Failure>())
            .map(|f| f.kind)
            .unwrap_or(ErrorKind::Internal)
    }
}

/// Response from daemon to CLI client
#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    /// An action completed (or, with `dry_run`, would have). `detail` is a
    /// one-line human summary; it is not a stable field to parse.
    Done {
        dry_run: bool,
        detail: String,
    },
    Ticket(String),
    List(ListInfo),
    Token(String),
    Invite(String),
    Ping(PingInfo),
    NetReport(NetInfo),
    Error {
        kind: ErrorKind,
        message: String,
    },
}

impl Response {
    /// An action that ran (or would have, under `dry_run`).
    pub fn done(dry_run: bool, detail: impl Into<String>) -> Self {
        Response::Done {
            dry_run,
            detail: detail.into(),
        }
    }

    pub fn error(err: anyhow::Error) -> Self {
        Response::Error {
            kind: Failure::kind_of(&err),
            message: format!("{err:#}"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListInfo {
    /// This node's own key (its ticket)
    pub me: String,
    /// The relay this endpoint is homed on, once it has one
    pub relay: Option<String>,
    /// Addresses this endpoint currently advertises
    #[serde(default)]
    pub addrs: Vec<String>,
    pub peers: Vec<PeerInfo>,
    /// Ports this node exposes, and what each is served by
    pub i_expose: Vec<ExposedInfo>,
    /// Who each port is granted to, one row per (port, grantee)
    pub grants: Vec<GrantInfo>,
    pub bindings: Vec<BindingInfo>,
    /// Remaps declared by `port bind`, whether or not a peer is currently
    /// offering the port. A rule with no live listener is invisible in
    /// `bindings`, which made a `bind` against an offline peer impossible to
    /// confirm.
    #[serde(default)]
    pub remaps: Vec<RemapInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RemapInfo {
    /// The port as a peer announces it
    pub port: u16,
    /// Where it is told to land here
    pub local: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExposedInfo {
    pub port: u16,
    /// What serves it: "http (3 routes)", "tcp db.internal:5432",
    /// "unix /run/docker.sock", or "default 127.0.0.1:3002"
    pub backend: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GrantInfo {
    pub port: u16,
    /// Key of the peer this port is granted to
    pub to: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PeerInfo {
    pub key: String,
    /// Label assigned at enrollment (absent for peers added by ticket)
    pub label: Option<String>,
    pub online: bool,
    /// Whether this daemon dials the peer (true) or waits for it (false)
    #[serde(default)]
    pub dial: bool,
    /// The path in use: "direct <ip:port>" or "relay <url>". A summary, not a
    /// parsing target.
    #[serde(default)]
    pub path: Option<String>,
    /// Round trip of the last application-level probe, in milliseconds
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    /// Bytes sent and received on the current connection, at the transport
    #[serde(default)]
    pub tx_bytes: u64,
    #[serde(default)]
    pub rx_bytes: u64,
    /// Tunnels open right now, in both directions
    #[serde(default)]
    pub tunnels: u32,
    /// Packets the transport declared lost on the path in use, and its
    /// current congestion window in bytes. A path that is losing packets
    /// is the usual reason a tunnel is slow, and this is where it shows.
    #[serde(default)]
    pub lost_packets: u64,
    #[serde(default)]
    pub cwnd: u64,
    /// Seconds since the peer last answered anything
    #[serde(default)]
    pub last_seen_secs: Option<u64>,
    /// Seconds the current connection has been up
    #[serde(default)]
    pub connected_secs: Option<u64>,
    /// Why the last connection ended or the last dial failed. Human-facing.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Ports this peer exposes to us
    pub they_expose: Vec<u16>,
    /// The command this peer may run over `ig exec`, if we granted it one.
    /// A human summary ("bash -c"), not a parsing target.
    #[serde(default)]
    pub exec: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BindingInfo {
    /// The port the peer announced
    pub port: u16,
    /// The local port it is actually listening on, which differs from `port`
    /// when overridden by `bind`. Absent when the bind failed.
    pub local: Option<u16>,
    /// Key of the peer this local port tunnels to
    pub peer: String,
    /// Why there is no listener, when there is none. Human-facing.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PingInfo {
    pub key: String,
    pub label: Option<String>,
    /// The path the answer came over; see `PeerInfo::path`
    pub path: Option<String>,
    pub rtt_ms: f64,
}

/// What the endpoint has found out about the network it is on.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct NetInfo {
    /// The relay this endpoint is homed on
    pub relay: Option<String>,
    /// Addresses it currently advertises
    pub addrs: Vec<String>,
    /// Whether a report has completed at all; the fields below are empty until
    /// one has
    pub reported: bool,
    pub udp_v4: bool,
    pub udp_v6: bool,
    /// The public address other machines see, per family
    pub global_v4: Option<String>,
    pub global_v6: Option<String>,
    /// Whether the NAT hands out a different mapping per destination -- the
    /// kind that defeats hole punching, leaving only the relay
    pub mapping_varies_by_dest: Option<bool>,
    pub captive_portal: Option<bool>,
    /// Relay URL and the latency measured to it, in milliseconds
    pub relay_latency_ms: Vec<(String, f64)>,
}

/// One string that carries everything the other side needs to `join`: where
/// this daemon is and the token that lets it in. The address is a courtesy --
/// the id inside it is what the dial is to, and the relay and direct addresses
/// only save the lookup -- so an invite whose addresses have gone stale still
/// resolves the usual way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Invite {
    pub addr: EndpointAddr,
    pub token: String,
    /// What the inviting machine calls itself, so the joining side has a name
    /// for it from the start rather than twelve hex characters
    #[serde(default)]
    pub name: Option<String>,
}

impl Ticket for Invite {
    const KIND: &'static str = "igi";

    fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, iroh_tickets::ParseError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

impl std::fmt::Display for Invite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&Ticket::serialize(self))
    }
}

impl std::str::FromStr for Invite {
    type Err = iroh_tickets::ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ticket::deserialize(s.trim())
    }
}

// ============================================================================
// Peer <-> Peer (over iroh QUIC)
// ============================================================================

/// Message sent between peers over iroh
#[derive(Debug, Serialize, Deserialize)]
pub enum PeerMessage {
    /// Announce exposed ports (sent on connect and when ports change)
    ExposedPorts(Vec<u16>),
    /// Request to connect to a specific port
    Connect { port: u16 },
    /// Present a one-time enrollment token (sent on connect by `--enroll`)
    Enroll { token: String },
    /// Error response
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{SecretKey, TransportAddr};

    #[test]
    fn an_invite_survives_the_trip_through_a_string() {
        let id = SecretKey::from_bytes(&[7; 32]).public();
        let invite = Invite {
            addr: EndpointAddr::from_parts(
                id,
                [TransportAddr::Relay(
                    "https://relay.example/".parse().unwrap(),
                )],
            ),
            token: "deadbeef".into(),
            name: Some("desk".into()),
        };
        let printed = invite.to_string();
        assert!(printed.starts_with("igi"), "{printed}");
        assert_eq!(printed.parse::<Invite>().unwrap(), invite);
        assert!(" igi \n".parse::<Invite>().is_err());
        assert!("blobabc".parse::<Invite>().is_err());
    }
}
