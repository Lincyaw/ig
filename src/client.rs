//! CLI client - sends a command to the daemon and renders the reply.
//!
//! Two rules shape everything here:
//!
//! - **stdout carries results, stderr carries everything else.** `ig ... >/dev/null`
//!   must isolate the data, so status lines never go to stdout. A command whose
//!   result is an action rather than a value writes nothing to stdout in text
//!   mode.
//! - **The exit code says what happened.** The daemon classifies each failure
//!   once, and every caller maps it the same way, so nobody has to grep the
//!   message to decide whether to retry.

use crate::autostart;
use crate::protocol::{
    ErrorKind, Failure, ListInfo, NetInfo, PeerInfo, PingInfo, Request, Response,
};
use crate::service::{self, BackendSpec};
use crate::{read_token, Command, Format, PeerCmd};
use anyhow::Result;
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub async fn run(socket_path: &Path, command: Command, format: Format, quiet: bool) -> Result<i32> {
    let request = build_request(command)?;
    let view = ListView::of(&request);
    let response = send(socket_path, &request).await?;
    render(response, view, format, quiet)
}

/// `ig ping`: one request per probe, a second apart, so a peer that answers
/// intermittently shows as such rather than as one number. Every probe is
/// printed as it comes back; the exit code is the last one's.
pub async fn ping(socket_path: &Path, peer: &str, count: u32, format: Format) -> Result<i32> {
    let mut code = 0;
    for n in 0..count.max(1) {
        if n > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let request = Request::Ping {
            peer: peer.to_string(),
        };
        code = render(
            send(socket_path, &request).await?,
            ListView::None,
            format,
            false,
        )?;
    }
    Ok(code)
}

/// Which slice of `ListInfo` a listing command wants. The daemon always returns
/// the whole picture; picking a view here lets one request type serve `status`,
/// `peer ls`, and `serve`.
#[derive(Clone, Copy, PartialEq)]
enum ListView {
    All,
    Peers,
    Ports,
    None,
}

impl ListView {
    fn of(request: &Request) -> Self {
        match request {
            Request::List => ListView::All,
            Request::ListPeers => ListView::Peers,
            Request::ListPorts => ListView::Ports,
            _ => ListView::None,
        }
    }
}

fn build_request(command: Command) -> Result<Request> {
    Ok(match command {
        Command::Id => Request::Ticket,
        Command::Status => Request::List,
        Command::Netcheck => Request::NetReport,

        Command::Invite { label, ports, exec } => Request::Invite {
            label,
            ports,
            exec: exec.map(default_shell),
        },
        Command::Join { invite, dry_run } => Request::Join { invite, dry_run },

        Command::Peer { cmd } => match cmd {
            PeerCmd::Add {
                key,
                enroll_file,
                enroll,
                dry_run,
            } => Request::AddPeer {
                ticket: key,
                enroll: match enroll_file {
                    Some(path) => Some(read_token(&path)?),
                    None => enroll,
                },
                dry_run,
            },
            PeerCmd::Rm { key, dry_run } => Request::RemovePeer {
                ticket: key,
                dry_run,
            },
            PeerCmd::Ls => Request::ListPeers,
            PeerCmd::Pin {
                key,
                label,
                dry_run,
            } => Request::Pin {
                key,
                label,
                dry_run,
            },
            PeerCmd::Token { label, ports } => Request::GrantToken {
                label,
                ports,
                exec: None,
            },
        },

        Command::ExecGrant { key, run, dry_run } => Request::ExecGrant {
            key,
            command: default_shell(run),
            dry_run,
        },
        Command::ExecRevoke { key, dry_run } => Request::ExecRevoke { key, dry_run },

        Command::Serve {
            port,
            to,
            upstream,
            unix,
            routes,
            dry_run,
        } => {
            let Some(port) = port else {
                // Listing takes no options; a backend with no port to attach
                // it to is a mistake worth naming.
                if !to.is_empty() || upstream.is_some() || unix.is_some() || routes.is_some() {
                    return Err(Failure::new(
                        ErrorKind::Invalid,
                        "ig serve needs a port to serve; with no port it lists what is served",
                    )
                    .into());
                }
                return Ok(Request::ListPorts);
            };
            // The route table is parsed here, not in the daemon, so a bad
            // table is reported against the file the user just pointed at.
            let backend = match (upstream, unix, routes) {
                (Some(upstream), None, None) => Some(BackendSpec::Tcp { upstream }),
                (None, Some(path), None) => Some(BackendSpec::Unix { path }),
                (None, None, Some(file)) => Some(BackendSpec::Http {
                    routes: service::load_routes(&file)?,
                }),
                _ => None,
            };
            Request::Expose {
                port,
                to,
                backend,
                dry_run,
            }
        }
        Command::Unserve { port, to, dry_run } => Request::Unexpose { port, to, dry_run },
        // clap guarantees exactly one of --local / --clear is present.
        Command::Bind {
            port,
            local,
            clear,
            dry_run,
        } => Request::Bind {
            port,
            local: if clear { None } else { local },
            dry_run,
        },

        Command::Daemon(_)
        | Command::Completion { .. }
        | Command::Up { .. }
        | Command::Down { .. }
        | Command::Restart { .. }
        | Command::Update { .. }
        | Command::Ping { .. }
        | Command::Exec { .. }
        | Command::Send { .. }
        | Command::Recv { .. } => {
            unreachable!("handled before reaching the client")
        }
    })
}

/// An exec grant with no command means `bash -c`, so the caller passes one
/// shell string.
fn default_shell(command: Vec<String>) -> Vec<String> {
    if command.is_empty() {
        vec!["bash".into(), "-c".into()]
    } else {
        command
    }
}

async fn send(socket_path: &Path, request: &Request) -> Result<Response> {
    // A missing socket is an environment problem, not a bad request: its own
    // exit code lets a caller tell "start the daemon" from "fix your arguments".
    // A path that could never hold a socket at all -- too long for sockaddr_un
    // -- is the second of those, and telling someone to start a daemon they
    // could not reach either way just sends them the wrong direction.
    let stream = UnixStream::connect(socket_path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidInput {
            Failure::new(
                ErrorKind::Invalid,
                format!("{} cannot be a socket path: {e}", socket_path.display()),
            )
        } else {
            Failure::new(
                ErrorKind::Unavailable,
                format!(
                    "cannot reach the daemon at {} ({e}); start it with `ig up`",
                    socket_path.display()
                ),
            )
        }
    })?;

    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    writer
        .write_all(serde_json::to_string(request)?.as_bytes())
        .await?;
    writer.write_all(b"\n").await?;

    let mut line = String::new();
    reader.read_line(&mut line).await?;
    if line.is_empty() {
        anyhow::bail!("daemon closed the connection without replying");
    }
    Ok(serde_json::from_str(&line)?)
}

fn render(response: Response, view: ListView, format: Format, quiet: bool) -> Result<i32> {
    match response {
        Response::Error { kind, message } => {
            eprintln!("error: {message}");
            if format == Format::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "error": { "kind": kind, "message": message },
                    }))?
                );
            }
            Ok(kind.exit_code())
        }

        // A value: it is the result, so stdout carries it bare.
        Response::Ticket(id) => {
            emit_value(format, "id", &id)?;
            Ok(0)
        }
        Response::Token(token) => {
            emit_value(format, "token", &token)?;
            Ok(0)
        }
        Response::Invite(invite) => {
            emit_value(format, "invite", &invite)?;
            if format == Format::Text && !quiet {
                eprintln!("on the other machine: ig join {invite}");
                eprintln!("valid for five minutes, once; voided if this daemon restarts");
            }
            Ok(0)
        }
        Response::Ping(info) => {
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&info)?),
                Format::Text => println!("{}", ping_line(&info)),
            }
            Ok(0)
        }
        Response::NetReport(info) => {
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&info)?),
                Format::Text => print!("{}", netcheck_text(&info)),
            }
            Ok(0)
        }

        // An action: nothing belongs on stdout in text mode, so the summary
        // goes to stderr where it cannot corrupt a pipe.
        Response::Done { dry_run, detail } => {
            match format {
                Format::Text => {
                    if !quiet {
                        let prefix = if dry_run { "would: " } else { "" };
                        eprintln!("{prefix}{detail}");
                    }
                }
                Format::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "dry_run": dry_run,
                        "detail": detail,
                    }))?
                ),
            }
            Ok(0)
        }

        Response::List(info) => {
            match format {
                Format::Json => {
                    println!("{}", serde_json::to_string_pretty(&json_view(&info, view))?)
                }
                Format::Text => print!("{}", text_view(&info, view)),
            }
            Ok(0)
        }
    }
}

fn emit_value(format: Format, key: &str, value: &str) -> Result<()> {
    match format {
        Format::Text => println!("{value}"),
        Format::Json => println!("{}", serde_json::to_string_pretty(&json!({ key: value }))?),
    }
    Ok(())
}

fn json_view(info: &ListInfo, view: ListView) -> serde_json::Value {
    match view {
        ListView::Peers => json!({ "peers": info.peers }),
        ListView::Ports => json!({ "served": info.i_expose, "grants": info.grants }),
        _ => json!({
            "id": info.me,
            "relay": info.relay,
            "addrs": info.addrs,
            "service": autostart::supervised(),
            "peers": info.peers,
            "served": info.i_expose,
            "grants": info.grants,
            "bindings": info.bindings,
            "remaps": info.remaps,
        }),
    }
}

fn text_view(info: &ListInfo, view: ListView) -> String {
    let mut out = String::new();

    if view == ListView::All {
        out.push_str(&format!("id      {}\n", info.me));
        out.push_str(&format!(
            "relay   {}\n",
            info.relay.as_deref().unwrap_or("none yet")
        ));
        if let Some(service) = autostart::supervised() {
            out.push_str(&format!(
                "service {} under {}\n",
                service.describe(),
                service.supervisor
            ));
        }
    }

    if matches!(view, ListView::All | ListView::Peers) {
        out.push_str("\npeers\n");
        if info.peers.is_empty() {
            out.push_str("  (none)\n");
        }
        for p in &info.peers {
            out.push_str(&peer_lines(p));
        }
    }

    if matches!(view, ListView::All | ListView::Ports) {
        out.push_str("\nserved\n");
        if info.i_expose.is_empty() {
            out.push_str("  (none)\n");
        }
        for e in &info.i_expose {
            let to: Vec<String> = info
                .grants
                .iter()
                .filter(|g| g.port == e.port)
                .map(|g| short(&g.to))
                .collect();
            out.push_str(&format!(
                "  {:<6}  {:<30}  to {}\n",
                e.port,
                e.backend,
                if to.is_empty() {
                    "(nobody)".to_string()
                } else {
                    to.join(",")
                }
            ));
        }
    }

    if view == ListView::All {
        out.push_str("\nbindings\n");
        if info.bindings.is_empty() {
            out.push_str("  (none)\n");
        }
        for b in &info.bindings {
            let landed = match b.local {
                Some(local) if local == b.port => format!("127.0.0.1:{local}"),
                Some(local) => format!("127.0.0.1:{local} (remapped from {})", b.port),
                None => format!("port {} NOT bound", b.port),
            };
            out.push_str(&format!("  {:<38}  from {}", landed, short(&b.peer)));
            if let Some(error) = &b.error {
                out.push_str(&format!(
                    "\n      {error}; move it with `ig bind {} --local 0`",
                    b.port
                ));
            }
            out.push('\n');
        }

        // A remap nobody is currently offering has no listener to show under
        // bindings, so say it here rather than leaving the user unable to tell
        // whether their `bind` landed.
        let idle: Vec<&crate::protocol::RemapInfo> = info
            .remaps
            .iter()
            .filter(|r| !info.bindings.iter().any(|b| b.port == r.port))
            .collect();
        if !idle.is_empty() {
            out.push_str("\nremaps (waiting for a peer to offer the port)\n");
            for r in idle {
                out.push_str(&format!("  {:<6}  -> 127.0.0.1:{}\n", r.port, r.local));
            }
        }
    }

    out
}

/// One peer, the way `tailscale status` does it: who, how, how well, and
/// what is going through -- then a second line only when something is wrong.
fn peer_lines(p: &PeerInfo) -> String {
    let ports = if p.they_expose.is_empty() {
        "-".to_string()
    } else {
        p.they_expose
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut out = String::new();
    if p.online {
        out.push_str(&format!(
            "  {}  {:<10}  online   {:<28}  {:>7}  {:>8} {:>8}  {} tunnel{}  up {}  offers {}",
            short(&p.key),
            p.label.as_deref().unwrap_or("-"),
            p.path.as_deref().unwrap_or("path pending"),
            p.rtt_ms
                .map(|ms| format!("{ms:.1}ms"))
                .unwrap_or_else(|| "-".into()),
            format!("↑{}", human_bytes(p.tx_bytes)),
            format!("↓{}", human_bytes(p.rx_bytes)),
            p.tunnels,
            if p.tunnels == 1 { "" } else { "s" },
            p.connected_secs
                .map(human_secs)
                .unwrap_or_else(|| "-".into()),
            ports,
        ));
    } else {
        out.push_str(&format!(
            "  {}  {:<10}  offline  {}",
            short(&p.key),
            p.label.as_deref().unwrap_or("-"),
            match p.last_seen_secs {
                Some(secs) => format!("last seen {} ago", human_secs(secs)),
                None => "never seen this run".to_string(),
            },
        ));
        if p.dial {
            out.push_str(", dialing");
        } else {
            out.push_str(", waiting for it to dial");
        }
        if let Some(error) = &p.last_error {
            out.push_str(&format!("\n      {error}"));
        }
    }
    if let Some(cmd) = &p.exec {
        out.push_str(&format!("\n      may exec: {cmd}"));
    }
    out.push('\n');
    out
}

fn ping_line(info: &PingInfo) -> String {
    format!(
        "pong from {} ({}) via {} in {:.1}ms",
        info.label.as_deref().unwrap_or("-"),
        short(&info.key),
        info.path.as_deref().unwrap_or("unknown path"),
        info.rtt_ms
    )
}

fn netcheck_text(info: &NetInfo) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "relay             {}\n",
        info.relay.as_deref().unwrap_or("none yet")
    ));
    // A machine with a bridge per container advertises dozens; the full list
    // is in `--format json`.
    const SHOWN: usize = 6;
    let mut addrs = info.addrs.iter().take(SHOWN).cloned().collect::<Vec<_>>();
    if info.addrs.len() > SHOWN {
        addrs.push(format!("and {} more", info.addrs.len() - SHOWN));
    }
    out.push_str(&format!(
        "local addrs       {}\n",
        if addrs.is_empty() {
            "-".to_string()
        } else {
            addrs.join(", ")
        }
    ));
    if !info.reported {
        out.push_str("net report        not finished yet; try again in a few seconds\n");
        return out;
    }
    out.push_str(&format!(
        "udp               v4 {}  v6 {}\n",
        yes(info.udp_v4),
        yes(info.udp_v6)
    ));
    out.push_str(&format!(
        "public addr       v4 {}  v6 {}\n",
        info.global_v4.as_deref().unwrap_or("-"),
        info.global_v6.as_deref().unwrap_or("-")
    ));
    out.push_str(&format!(
        "nat mapping       {}\n",
        match info.mapping_varies_by_dest {
            Some(true) => "varies by destination (hard NAT: expect the relay)",
            Some(false) => "stable (hole punching should work)",
            None => "unknown",
        }
    ));
    if info.captive_portal == Some(true) {
        out.push_str("captive portal    yes\n");
    }
    out.push_str("relay latency\n");
    if info.relay_latency_ms.is_empty() {
        out.push_str("  (none measured)\n");
    }
    for (url, ms) in &info.relay_latency_ms {
        out.push_str(&format!("  {:>8.1}ms  {url}\n", ms));
    }
    out
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n}B")
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

fn human_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86400, (secs % 86400) / 3600)
    }
}

/// Endpoint ids are 64 hex characters; a prefix is enough to tell peers apart
/// in a table, and the full value is always available from `--format json`.
fn short(key: &str) -> String {
    key.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_seconds_read_at_a_glance() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1023), "1023B");
        assert_eq!(human_bytes(1536), "1.5K");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.0M");
        assert_eq!(human_secs(59), "59s");
        assert_eq!(human_secs(61), "1m");
        assert_eq!(human_secs(3661), "1h1m");
        assert_eq!(human_secs(90000), "1d1h");
    }
}
