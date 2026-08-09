//! `ig send` / `ig recv` -- hand a file to someone with a ticket.
//!
//! The rest of `ig` is a daemon with a default-deny control plane, where reach
//! is granted to a proven peer key and cannot be handed out by leaking a string.
//! This works the other way round: the ticket *is* the authorization, so whoever
//! holds it gets the file. That is the point of it -- sending a colleague a file
//! should not require enrolling their machine first -- but it is a real
//! exception, so it is kept as small as it can be. A foreground process, its own
//! ephemeral identity, its own ALPN. No daemon is involved, so nothing here
//! widens what a running daemon will do, and nothing that reaches the control
//! socket can mint a ticket.
//!
//! The transfer itself is `iroh-blobs`, not something written here. The first
//! attempt at this file was a hand-rolled protocol over one bi stream, and it
//! cost four bugs in an afternoon: an offer spent by a receiver that declined,
//! two thirty-second stalls waiting out QUIC idle timeouts, and five seconds per
//! refused attempt that was still there when it was thrown away. `iroh-blobs`
//! brings what that was slowly reinventing, and more: BLAKE3 verified streaming,
//! so each chunk is checked as it arrives rather than the whole file at the end;
//! an outboard, so an interrupted transfer resumes instead of restarting;
//! content addressing, so the hash in the ticket *is* the name of the bytes; and
//! `BlobTicket`, a ticket format that already exists and that other tools
//! already parse.
//!
//! Two things here are still ours, because they are about this CLI rather than
//! the transfer. The file name travels in a one-entry `Collection`, since a blob
//! is opaque bytes and something has to say what to call it. And the addresses
//! in a ticket are trimmed, because on a machine with thirty virtual interfaces
//! the untrimmed form ran to 1473 characters and nobody would paste that.

use crate::protocol::{ErrorKind, Failure};
use crate::Format;
use anyhow::{Context, Result};
use iroh::{protocol::Router, Endpoint, EndpointAddr, SecretKey};
use iroh_blobs::{
    api::blobs::{AddPathOptions, ExportOptions},
    api::proto::{ExportMode, ImportMode},
    format::collection::Collection,
    store::fs::FsStore,
    ticket::BlobTicket,
    BlobFormat, BlobsProtocol,
};
use serde_json::json;
use std::path::{Path, PathBuf};

/// How long to wait for a relay before publishing a ticket without one.
///
/// A relay is what lets the receiver be somewhere else, so it is worth waiting
/// for -- but never required: two machines on a LAN with no internet need only
/// the direct addresses, and blocking here would mean the offline case never
/// even prints a ticket.
const RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// At most this many direct addresses in a ticket, when they are needed at all.
const MAX_DIRECT: usize = 8;

/// Keep a ticket short enough that someone will paste it.
///
/// A relay is all the receiver needs in order to be somewhere else: iroh dials
/// through it and holepunches to a direct path on its own. So when there is one,
/// the direct addresses buy a slightly faster first connection at the cost of
/// making the ticket unpasteable -- this machine offers thirty of them, one per
/// bridge and virtual interface, which came to 1473 characters.
///
/// With no relay they are the only way in, so then they stay: capped, and with
/// loopback last, since it is the least use to anyone else and so the first
/// thing worth dropping.
fn trim_addrs(mut addr: EndpointAddr) -> EndpointAddr {
    use iroh::TransportAddr;

    if addr
        .addrs
        .iter()
        .any(|a| matches!(a, TransportAddr::Relay(_)))
    {
        addr.addrs.retain(|a| !matches!(a, TransportAddr::Ip(_)));
        return addr;
    }

    let mut ips: Vec<TransportAddr> = Vec::new();
    let mut rest: Vec<TransportAddr> = Vec::new();
    for a in std::mem::take(&mut addr.addrs) {
        match a {
            TransportAddr::Ip(_) => ips.push(a),
            other => rest.push(other),
        }
    }
    ips.sort_by_key(|a| match a {
        TransportAddr::Ip(socket) => (socket.ip().is_loopback(), socket.to_string()),
        _ => (true, String::new()),
    });
    ips.truncate(MAX_DIRECT);
    addr.addrs = ips.into_iter().chain(rest).collect();
    addr
}

/// An endpoint with no long-term identity.
///
/// The daemon's key is deliberately not reused: two endpoints cannot share one
/// identity, so it would collide with a running daemon, and an offer that
/// carries no long-term identity cannot be tied to the machine's other traffic.
async fn ephemeral_endpoint() -> Result<Endpoint> {
    Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(SecretKey::generate(&mut rand::rng()))
        .bind()
        .await
        .context("failed to create an endpoint")
}

/// Wait a little for a relay, and say so if there is not one: that is the
/// difference between a ticket that works anywhere and one that works here.
async fn wait_for_relay(endpoint: &Endpoint, warn: bool) {
    if tokio::time::timeout(RELAY_WAIT, endpoint.online())
        .await
        .is_err()
        && warn
    {
        eprintln!(
            "no relay yet, so this ticket carries only direct addresses -- \
             it will work from this network, maybe not beyond it"
        );
    }
}

/// A directory that removes itself.
///
/// The store needs somewhere to keep its index and the BLAKE3 outboards. Neither
/// outlives the command, so neither belongs anywhere permanent.
struct Scratch(PathBuf);

impl Scratch {
    /// Beside `near`, when a rename between the two has to work: `TryReference`
    /// moves the finished blob to its destination, and a move across filesystems
    /// is a copy, silently. The state file is written the same way and for the
    /// same reason.
    fn beside(near: &Path) -> Result<Self> {
        let parent = near.parent().filter(|p| !p.as_os_str().is_empty());
        let dir = parent
            .unwrap_or(Path::new("."))
            .join(format!(".ig-recv-{}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        Ok(Scratch(dir))
    }

    /// Anywhere will do: the sender's store holds only an index and an outboard,
    /// because the file itself is referenced where it already is.
    fn anywhere() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(".ig-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        Ok(Scratch(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ============================================================================
// Sending
// ============================================================================

pub async fn send(path: &Path, dry_run: bool, format: Format, quiet: bool) -> Result<i32> {
    let meta = std::fs::metadata(path).map_err(|e| {
        Failure::new(
            ErrorKind::NotFound,
            format!("cannot send {}: {e}", path.display()),
        )
    })?;
    if meta.is_dir() {
        return Err(Failure::new(
            ErrorKind::Invalid,
            format!("{} is a directory; send one file", path.display()),
        )
        .into());
    }
    let name = file_name(path)?;
    let len = meta.len();

    if dry_run {
        let detail = format!("offer {name} ({})", human(len));
        match format {
            Format::Text => eprintln!("would: {detail}"),
            Format::Json => println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true, "dry_run": true, "detail": detail,
                    "name": name, "len": len,
                }))?
            ),
        }
        return Ok(0);
    }

    // Arm the interrupt before there is anything to clean up. The handler is
    // installed when this future is first polled, so waiting until the end to
    // await it leaves a window where ^C kills the process outright -- and
    // `main` exits through `std::process::exit`, which runs no destructor, so
    // the scratch directory below would simply be left behind. It was, three
    // times out of six, before this moved up here.
    let (interrupted, wait_for_interrupt) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = interrupted.send(());
        }
    });

    // On disk, not in memory: a store that buffers the whole file cannot send
    // one larger than RAM, and this one is meant for exactly the file too big to
    // mail. What lands in it here is only the index and the BLAKE3 outboard --
    // `TryReference` leaves the file itself where it is rather than taking a
    // second copy of it.
    //
    // The cost of referencing is that the file must not change while it is being
    // offered: the hash was taken once, and a reader gets whatever the bytes say
    // later. Verification catches it rather than papering over it -- the receiver
    // finds a chunk that does not match the tree and fails, instead of writing a
    // file that is half one version and half another.
    let scratch = Scratch::anywhere()?;
    let store = FsStore::load(scratch.path())
        .await
        .context("failed to open a local store")?;
    let tag = store
        .add_path_with_opts(AddPathOptions {
            path: std::path::absolute(path)
                .with_context(|| format!("cannot resolve {}", path.display()))?,
            format: BlobFormat::Raw,
            mode: ImportMode::TryReference,
        })
        .await
        .with_context(|| format!("failed to read {}", path.display()))?;

    // A blob is opaque bytes, so a one-entry collection is what carries the
    // name: the receiver writes `report.pdf` rather than a hash.
    let collection: Collection = [(name.clone(), tag.hash)].into_iter().collect();
    let root = collection
        .store(&store)
        .await
        .context("failed to record the file name")?;

    let endpoint = ephemeral_endpoint().await?;
    let router = Router::builder(endpoint.clone())
        .accept(iroh_blobs::ALPN, BlobsProtocol::new(&store, None))
        .spawn();

    wait_for_relay(&endpoint, !quiet && format == Format::Text).await;
    let ticket = BlobTicket::new(
        trim_addrs(endpoint.addr()),
        root.hash(),
        BlobFormat::HashSeq,
    );

    // The ticket is the result, so it goes to stdout bare and now: the caller
    // has to be able to read it while this process keeps running.
    match format {
        Format::Text => {
            println!("{ticket}");
            if !quiet {
                eprintln!("offering {name} ({}). ^C to stop.", human(len));
                eprintln!("  ig recv {ticket}");
            }
        }
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true, "dry_run": false, "ticket": ticket.to_string(),
                "name": name, "len": len, "hash": root.hash().to_string(),
                "detail": format!("offering {name}"),
            }))?
        ),
    }

    // Serve until stopped, not until one fetch completes. A one-shot offer
    // sounds tidier and is not: the sender cannot tell "they have it" from "they
    // took the bytes and then failed to write them", so it either hangs up on
    // someone who needs to retry or keeps offering after a success. Ending on ^C
    // is a rule with no edge cases, and it is what sending one file to two
    // people wants anyway.
    let _ = wait_for_interrupt.await;
    if !quiet && format == Format::Text {
        eprintln!("stopped offering {name}");
    }
    router.shutdown().await.ok();
    // Explicitly, not by falling out of scope: returning from here reaches
    // `std::process::exit`, and it costs nothing to say so rather than rely on
    // a destructor running at the right moment.
    drop(scratch);
    Ok(0)
}

// ============================================================================
// Receiving
// ============================================================================

pub async fn recv(
    ticket: &str,
    out: Option<&Path>,
    force: bool,
    dry_run: bool,
    format: Format,
    quiet: bool,
) -> Result<i32> {
    let ticket: BlobTicket = ticket.trim().parse().map_err(|e| {
        Failure::new(
            ErrorKind::Invalid,
            format!("not a usable ticket: {e}. Pass the one `ig send` printed."),
        )
    })?;

    let endpoint = ephemeral_endpoint().await?;
    // Beside the destination, so the export below is a rename and not a second
    // full write of the file. The name is not known until the collection
    // arrives, so the directory decides where, and `destination` decides what.
    let anchor = out.unwrap_or(Path::new("."));
    let scratch = Scratch::beside(&anchor.join("x"))?;
    let store = FsStore::load(scratch.path())
        .await
        .context("failed to open a local store")?;
    let downloader = store.downloader(&endpoint);

    if !quiet && format == Format::Text {
        eprintln!("fetching {}", ticket.hash());
    }

    // One call covers dialling, holepunching, the transfer and its verification:
    // every chunk is checked against the BLAKE3 tree as it arrives, so a
    // download that finishes is a download that is right.
    downloader
        .download(ticket.hash_and_format(), Some(ticket.addr().id))
        .await
        .map_err(|e| {
            Failure::new(
                ErrorKind::NotFound,
                format!(
                    "could not fetch it: {e}. \
                     The sender may have stopped -- `ig send` serves only while it runs."
                ),
            )
        })?;

    let collection = Collection::load(ticket.hash(), store.as_ref())
        .await
        .map_err(|e| {
            Failure::new(
                ErrorKind::Invalid,
                format!("the ticket does not name a file this understands: {e}"),
            )
        })?;
    let Some((offered, hash)) = collection.iter().next() else {
        return Err(Failure::new(ErrorKind::Invalid, "the ticket names no file").into());
    };

    // The name comes from the other side, so it is untrusted input used to build
    // a path. Only the final component survives, so nothing the sender says can
    // place a file outside the destination.
    let name = safe_name(offered)?;
    let dest = destination(out, &name)?;

    if dry_run {
        return report_recv(format, true, &dest);
    }
    if dest.exists() && !force {
        return Err(Failure::new(
            ErrorKind::Conflict,
            format!("{} exists; pass --force to replace it", dest.display()),
        )
        .into());
    }

    // Move it into place rather than copy it: the bytes are already whole and
    // verified in the store next door, so a copy would be a second pass over the
    // whole file for nothing.
    store
        .export_with_opts(ExportOptions {
            hash: *hash,
            mode: ExportMode::TryReference,
            target: std::path::absolute(&dest)
                .with_context(|| format!("cannot resolve {}", dest.display()))?,
        })
        .await
        .with_context(|| format!("failed to write {}", dest.display()))?;

    // Before reporting, so a caller that lists the directory afterwards does not
    // find the scratch directory still sitting in it.
    drop(scratch);
    report_recv(format, false, &dest)
}

fn report_recv(format: Format, dry_run: bool, dest: &Path) -> Result<i32> {
    let len = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    let detail = if dry_run {
        format!("receive {}", dest.display())
    } else {
        format!("received {} ({})", dest.display(), human(len))
    };
    match format {
        Format::Text => {
            let prefix = if dry_run { "would: " } else { "" };
            eprintln!("{prefix}{detail}");
        }
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true, "dry_run": dry_run, "detail": detail,
                "path": dest.display().to_string(),
            }))?
        ),
    }
    Ok(0)
}

// ============================================================================
// Names and paths
// ============================================================================

/// The final component of a sender-supplied name, and nothing else.
///
/// This is the one piece of attacker-controlled data that reaches a path.
/// `../../.ssh/authorized_keys`, `/etc/passwd`, or a name that is all separators
/// must not be able to place a file anywhere but the destination directory.
fn safe_name(name: &str) -> Result<String> {
    let bad = |why: &str| -> anyhow::Error {
        Failure::new(
            ErrorKind::Invalid,
            format!("the sender offered an unusable file name ({why}): {name:?}"),
        )
        .into()
    };

    if name.is_empty() {
        return Err(bad("empty"));
    }
    if name.contains('\0') {
        return Err(bad("contains a nul"));
    }
    let last = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| bad("no file name in it"))?;
    if last.is_empty() || last == "." || last == ".." {
        return Err(bad("not a file name"));
    }
    if last.contains('/') || last.contains('\\') {
        return Err(bad("contains a path separator"));
    }
    Ok(last.to_string())
}

/// Where the file lands: a directory to put it in, an exact path, or here.
fn destination(out: Option<&Path>, name: &str) -> Result<PathBuf> {
    match out {
        None => Ok(PathBuf::from(name)),
        Some(out) if out.is_dir() => Ok(out.join(name)),
        Some(out) => {
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    return Err(Failure::new(
                        ErrorKind::NotFound,
                        format!("{} does not exist", parent.display()),
                    )
                    .into());
                }
            }
            Ok(out.to_path_buf())
        }
    }
}

fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_string())
        .ok_or_else(|| {
            Failure::new(
                ErrorKind::Invalid,
                format!("{} has no file name to send it under", path.display()),
            )
            .into()
        })
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr_with(addrs: Vec<iroh::TransportAddr>) -> EndpointAddr {
        let mut addr = EndpointAddr::from(iroh::SecretKey::generate(&mut rand::rng()).public());
        addr.addrs = addrs.into_iter().collect();
        addr
    }

    fn ip(s: &str) -> iroh::TransportAddr {
        iroh::TransportAddr::Ip(s.parse().unwrap())
    }

    /// A ticket gets pasted into a chat window, so its length is a feature. The
    /// untrimmed form on this machine was 1473 characters, being every address
    /// of every virtual interface.
    #[test]
    fn a_relay_makes_the_direct_addresses_unnecessary() {
        let relay = iroh::TransportAddr::Relay("https://relay.example/".parse().unwrap());
        let many: Vec<_> = (0..30)
            .map(|n| ip(&format!("10.0.{n}.5:4123")))
            .chain([relay.clone(), ip("127.0.0.1:4123")])
            .collect();

        let trimmed = trim_addrs(addr_with(many));
        assert_eq!(
            trimmed.addrs.iter().collect::<Vec<_>>(),
            vec![&relay],
            "with a relay to holepunch through, nothing else needs carrying"
        );

        let printed = BlobTicket::new(
            trimmed,
            iroh_blobs::Hash::from_bytes([0u8; 32]),
            BlobFormat::HashSeq,
        )
        .to_string();
        assert!(
            printed.len() < 200,
            "a {}-char ticket: {printed}",
            printed.len()
        );
    }

    /// With no relay the direct addresses are the only way in, so they stay --
    /// capped, and loopback goes first, being the least use to anyone who is not
    /// on this machine.
    #[test]
    fn without_a_relay_the_direct_addresses_stay_but_are_capped() {
        let many: Vec<_> = (0..30)
            .map(|n| ip(&format!("10.0.{n}.5:4123")))
            .chain([ip("127.0.0.1:4123")])
            .collect();

        let trimmed = trim_addrs(addr_with(many));
        assert_eq!(trimmed.addrs.len(), MAX_DIRECT);
        assert!(
            !trimmed.addrs.iter().any(|a| matches!(
                a,
                iroh::TransportAddr::Ip(s) if s.ip().is_loopback()
            )),
            "loopback should be dropped before a routable address"
        );

        // On one machine loopback is all there is, so it must survive then.
        assert_eq!(
            trim_addrs(addr_with(vec![ip("127.0.0.1:4123")]))
                .addrs
                .len(),
            1
        );
    }

    /// The sender picks this string. It must not be able to pick where the file
    /// goes.
    #[test]
    fn a_senders_name_cannot_escape_the_destination() {
        let dir = std::env::temp_dir().join(format!("ig-escape-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        for escape in [
            "../../.ssh/authorized_keys",
            "/etc/passwd",
            "..",
            ".",
            "",
            "a/b",
            "/",
            "///",
            "../",
            "sub/../../x",
        ] {
            if let Ok(name) = safe_name(escape) {
                assert!(
                    !name.contains('/') && name != ".." && name != ".",
                    "{escape:?} was accepted as {name:?}"
                );
                let dest = destination(Some(&dir), &name).unwrap();
                assert_eq!(
                    dest.parent(),
                    Some(dir.as_path()),
                    "{escape:?} landed at {dest:?}, outside {dir:?}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_ordinary_name_survives() {
        assert_eq!(safe_name("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_name("dir/report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_name(".hidden").unwrap(), ".hidden");
        assert_eq!(safe_name("with space.txt").unwrap(), "with space.txt");
    }

    #[test]
    fn sizes_read_the_way_a_person_expects() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1024), "1.0 KiB");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(5 * 1024 * 1024), "5.0 MiB");
    }

    #[test]
    fn a_named_destination_is_used_as_given() {
        assert_eq!(destination(None, "f.txt").unwrap(), PathBuf::from("f.txt"));
        let dir = std::env::temp_dir();
        assert_eq!(destination(Some(&dir), "f.txt").unwrap(), dir.join("f.txt"));
        assert!(destination(Some(Path::new("/nope/nowhere/f.txt")), "f.txt").is_err());
    }
}
