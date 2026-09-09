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
use iroh::{
    address_lookup::memory::MemoryLookup, protocol::Router, Endpoint, EndpointAddr, SecretKey,
};
use n0_future::StreamExt;

use iroh_blobs::{
    api::blobs::{AddPathOptions, ExportOptions},
    api::downloader::DownloadProgressItem,
    api::proto::{ExportMode, ImportMode},
    format::collection::Collection,
    store::fs::FsStore,
    ticket::BlobTicket,
    BlobFormat, BlobsProtocol,
};
use serde_json::json;
use std::path::{Path, PathBuf};

/// How long to wait for the store's directory before deciding someone else has
/// it. Short: taking the lock is local and instant unless another process holds
/// it, and if one does, waiting will not help.
const STORE_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many times to try the fetch before giving up.
///
/// A first attempt can fail outright against a sender that is up and serving --
/// a dial that loses its race, a path that does not come together -- and the
/// answer to that should not be an error message telling someone to run the
/// same command again. It is only safe to retry like this because the store
/// persists across attempts: each one resumes from what the last one got, so
/// three attempts cost one transfer rather than three.
const ATTEMPTS: u32 = 3;

/// How long to wait before trying again, doubled each time.
const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// How long to allow with no sign of progress before giving up on a fetch.
///
/// A whole-download timeout would be wrong: a large file legitimately takes as
/// long as it takes, and cutting it off at some number of minutes would fail the
/// transfers that need patience most. What is not legitimate is silence -- no
/// bytes, no provider attempt, nothing -- which means the sender is gone, or was
/// never reachable, or the offer has been stopped. `ig send` serves only while it
/// runs, so a ticket that has outlived its process is the ordinary case, and it
/// has to arrive as an error rather than a command that never returns.
const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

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
pub(crate) fn trim_addrs(mut addr: EndpointAddr) -> EndpointAddr {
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
    build_endpoint(None).await
}

/// The same, but already knowing how to reach `addr`.
///
/// The downloader dials by endpoint id alone, so without this the addresses a
/// ticket carries are never used and reaching the sender rests entirely on the
/// n0 DNS lookup -- which needs the internet. Two machines on a LAN with no
/// route out then cannot transfer at all, which is the exact case `trim_addrs`
/// keeps the direct addresses in a ticket for. Seeding a lookup with them is
/// what connects the two halves.
async fn endpoint_knowing(addr: EndpointAddr) -> Result<Endpoint> {
    build_endpoint(Some(addr)).await
}

async fn build_endpoint(known: Option<EndpointAddr>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(SecretKey::generate(&mut rand::rng()));
    if let Some(addr) = known {
        builder = builder.address_lookup(seeded_lookup(addr));
    }
    builder.bind().await.context("failed to create an endpoint")
}

/// A lookup that answers for exactly one endpoint: the one a ticket named.
/// Alongside the n0 DNS lookup rather than instead of it, so a ticket whose
/// addresses have gone stale still resolves the usual way.
fn seeded_lookup(addr: EndpointAddr) -> MemoryLookup {
    let lookup = MemoryLookup::new();
    lookup.add_endpoint_info(addr);
    lookup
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

/// What to add to a failure when part of the file is already on disk.
///
/// On a slow link the difference between starting again and carrying on is the
/// difference between finishing and not, and nobody is going to guess that a
/// dotted directory they were never told about is why a retry is cheap. Empty
/// when nothing arrived, because then there is nothing to come back to.
fn resume_hint(received: u64) -> String {
    if received == 0 {
        String::new()
    } else {
        format!(
            "\n  {} is already here; running the same ticket again resumes from there.",
            human(received)
        )
    }
}

/// The directory a received file will land in: what `--out` names if that is a
/// directory, the parent of it if it names a file, and here if it names nothing.
/// Kept next to `destination`, which answers the other half of the same
/// question, so the two cannot drift into disagreeing about where a file goes.
fn anchor_dir(out: Option<&Path>) -> PathBuf {
    match out {
        None => PathBuf::from("."),
        Some(p) if p.is_dir() => p.to_path_buf(),
        Some(p) => p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf(),
    }
}

/// A directory that removes itself.
///
/// The store needs somewhere to keep its index and the BLAKE3 outboards. Neither
/// outlives the command, so neither belongs anywhere permanent.
struct Scratch(PathBuf);

impl Scratch {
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

    // Built knowing the ticket's own addresses, so a sender on this LAN is
    // reachable without asking the internet who it is.
    let endpoint = endpoint_knowing(ticket.addr().clone()).await?;

    // The directory the file will land in. Worked out before anything is
    // transferred, and checked: discovering that the destination does not exist
    // after moving a gigabyte and a half into a temporary beside it is a poor
    // way to find out.
    let anchor = anchor_dir(out);
    if !anchor.is_dir() {
        return Err(Failure::new(
            ErrorKind::NotFound,
            format!("{} is not a directory", anchor.display()),
        )
        .into());
    }

    // Named after what is being fetched rather than after this process, and
    // deliberately left behind on failure. That is the whole of resume: the
    // store keeps the verified ranges and their outboard, `download` asks only
    // for what is missing, so running the same ticket again continues from where
    // it stopped instead of pulling the file twice. Naming it by pid, which is
    // what this did first, made the outboard unreachable and every interruption
    // a restart -- on a slow link, the difference between finishing and not.
    //
    // It sits beside the destination so the export at the end is a rename
    // rather than a second full write, which a different filesystem would
    // silently turn it into.
    let scratch = anchor.join(format!(".ig-recv-{}", &ticket.hash().to_string()[..16]));
    let resuming = scratch.is_dir();
    std::fs::create_dir_all(&scratch)
        .with_context(|| format!("failed to create {}", scratch.display()))?;

    // Said before the store is opened, not after. Opening it takes the lock on
    // that directory, and a second `ig recv` for the same ticket waits for the
    // first to let go -- so a message printed afterwards is a message nobody
    // sees while wondering why nothing is happening.
    if !quiet && format == Format::Text {
        if resuming {
            eprintln!("resuming {}", ticket.hash());
        } else {
            eprintln!("fetching {}", ticket.hash());
        }
    }

    // Bounded, because that wait is otherwise indefinite and silent. Two
    // receivers of one ticket in one directory is a thing people do -- it is
    // what "is it stuck? let me try again in another terminal" looks like -- and
    // the answer has to name the reason rather than hang.
    let store = match tokio::time::timeout(STORE_OPEN_TIMEOUT, FsStore::load(&scratch)).await {
        Ok(store) => store.context("failed to open a local store")?,
        Err(_) => {
            return Err(Failure::new(
                ErrorKind::Conflict,
                format!(
                    "could not get at {} after {}s. Another `ig recv` is probably \
                     fetching this same ticket into the same place; let that one finish.",
                    scratch.display(),
                    STORE_OPEN_TIMEOUT.as_secs()
                ),
            )
            .into())
        }
    };
    let downloader = store.downloader(&endpoint);

    let show = !quiet && format == Format::Text;
    let mut backoff = RETRY_BACKOFF;
    for attempt in 1..=ATTEMPTS {
        match fetch_once(&downloader, &ticket, show).await {
            Ok(()) => break,
            Err(e) if attempt < ATTEMPTS => {
                if show {
                    eprintln!("  {e:#}");
                    eprintln!(
                        "  attempt {attempt} of {ATTEMPTS} failed, trying again in {}s",
                        backoff.as_secs()
                    );
                }
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            Err(e) => return Err(e),
        }
    }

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

    // Only now, with the file in place, is the partial data worth nothing. Shut
    // the store down first so nothing is still writing into what is being
    // removed, and report before checking the result of the removal: a scratch
    // directory that outlives a successful fetch is untidy, not a failure.
    let _ = store.shutdown().await;
    if let Err(e) = std::fs::remove_dir_all(&scratch) {
        tracing::debug!("left {} behind: {e}", scratch.display());
    }
    report_recv(format, false, &dest)
}

/// One attempt at the transfer: dial, fetch, verify, and say how it is going.
///
/// Every chunk is checked against the BLAKE3 tree as it arrives, so a fetch that
/// finishes is a fetch that is right. Streamed rather than awaited as a single
/// call so that a transfer getting nowhere can be told apart from one that is
/// merely slow -- the first is a failure and the second needs patience, and they
/// look identical from the outside.
async fn fetch_once(
    downloader: &iroh_blobs::api::downloader::Downloader,
    ticket: &BlobTicket,
    show: bool,
) -> Result<()> {
    // Streamed rather than awaited as one call, so a fetch that is getting
    // nowhere can be told apart from one that is merely slow. Dialling,
    // holepunching, transfer and verification all happen behind this; every
    // chunk is checked against the BLAKE3 tree as it arrives, so a download that
    // finishes is a download that is right.
    let stalled = |received: u64| {
        Failure::new(
            ErrorKind::NotFound,
            format!(
                "nothing arrived for {}s, so giving up. The sender may have stopped: \
                 `ig send` serves only while it runs.{}",
                STALL_TIMEOUT.as_secs(),
                resume_hint(received)
            ),
        )
    };
    let mut progress = downloader
        .download(ticket.hash_and_format(), Some(ticket.addr().id))
        .stream()
        .await
        .map_err(|e| {
            Failure::new(
                ErrorKind::NotFound,
                format!("could not start the fetch: {e}"),
            )
        })?;

    let mut received = 0u64;
    // Timed from the last *payload*, not from the last event of any kind.
    // Resetting on every event looks equivalent and is not: a fetch that cannot
    // succeed emits provider attempts and provider failures indefinitely, and
    // treating those as signs of life let the clock be pushed back forever. What
    // that bought was the exact hang this timeout exists to prevent, only now
    // with reassuring activity behind it.
    let mut last_payload = std::time::Instant::now();
    loop {
        let left = STALL_TIMEOUT.saturating_sub(last_payload.elapsed());
        if left.is_zero() {
            if show {
                eprintln!();
            }
            return Err(stalled(received).into());
        }
        match tokio::time::timeout(left, progress.next()).await {
            // The stream ending is how a finished download says so.
            Ok(None) => break,
            Ok(Some(DownloadProgressItem::Progress(bytes))) => {
                received = bytes;
                last_payload = std::time::Instant::now();
                if show {
                    // One line, rewritten, so a long transfer does not scroll
                    // the terminal away. stderr, because progress is not a
                    // result.
                    eprint!("\r  {} received", human(bytes));
                }
            }
            Ok(Some(DownloadProgressItem::Error(e))) => {
                if show {
                    eprintln!();
                }
                return Err(Failure::new(
                    ErrorKind::NotFound,
                    format!("the fetch failed: {e}{}", resume_hint(received)),
                )
                .into());
            }
            Ok(Some(DownloadProgressItem::DownloadError)) => {
                if show {
                    eprintln!();
                }
                return Err(stalled(received).into());
            }
            // Trying a provider, having one refuse, finishing a part: worth
            // nothing to the clock, which only moves for bytes that arrived.
            Ok(Some(_)) => {}
            Err(_) => {
                if show {
                    eprintln!();
                }
                return Err(stalled(received).into());
            }
        }
    }
    if show {
        eprintln!();
    }
    Ok(())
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

    /// The addresses in a ticket have to reach the endpoint that dials with it.
    /// They did not: the downloader dials by endpoint id alone, so everything
    /// `trim_addrs` carefully preserves was dropped on the floor and a fetch
    /// rested entirely on the n0 DNS lookup -- which is to say, on the
    /// internet, in the one case the direct addresses exist for.
    #[test]
    fn the_receiver_learns_the_addresses_the_ticket_carries() {
        let addr = addr_with(vec![ip("10.0.0.5:4123"), ip("127.0.0.1:4123")]);
        let id = addr.id;

        let lookup = seeded_lookup(addr);
        let known = lookup
            .get_endpoint_info(id)
            .expect("the ticket's endpoint is unknown to the lookup that was seeded with it");

        let addrs: Vec<String> = known.data.addrs().map(|a| a.to_string()).collect();
        for want in ["10.0.0.5:4123", "127.0.0.1:4123"] {
            assert!(
                addrs.iter().any(|a| a.contains(want)),
                "{want} did not survive into the lookup: {addrs:?}"
            );
        }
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
    fn a_failure_says_what_is_already_here() {
        // Nothing arrived, so there is nothing to come back to and nothing to say.
        assert_eq!(resume_hint(0), "");

        let hint = resume_hint(35 * 1024 * 1024);
        assert!(hint.contains("35.0 MiB"), "{hint}");
        assert!(hint.contains("resumes"), "{hint}");
        // Appended to a message, so it must start its own line rather than run
        // on from the end of the sentence before it.
        assert!(hint.starts_with('\n'), "{hint:?}");
    }

    #[test]
    fn sizes_read_the_way_a_person_expects() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1024), "1.0 KiB");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(5 * 1024 * 1024), "5.0 MiB");
    }

    /// Where the scratch directory goes, which has to be the same filesystem as
    /// the file or the export stops being a rename. Getting this wrong with a
    /// `--out` that names a file used to mean creating a *directory* at the
    /// path the user wanted the file at.
    #[test]
    fn the_scratch_directory_lands_beside_the_file() {
        let dir = std::env::temp_dir();
        // A directory: the file goes inside it, so the scratch does too.
        assert_eq!(anchor_dir(Some(&dir)), dir);
        // A file inside a directory: the scratch belongs in the directory, not
        // in a directory named after the file.
        assert_eq!(anchor_dir(Some(&dir.join("out.bin"))), dir);
        // A bare filename, and nothing at all, are both here.
        assert_eq!(anchor_dir(Some(Path::new("out.bin"))), PathBuf::from("."));
        assert_eq!(anchor_dir(None), PathBuf::from("."));

        // And it agrees with where the file itself will go.
        let dest = destination(Some(&dir.join("out.bin")), "ignored").unwrap();
        assert_eq!(
            dest.parent(),
            Some(anchor_dir(Some(&dir.join("out.bin"))).as_path())
        );
    }

    #[test]
    fn a_named_destination_is_used_as_given() {
        assert_eq!(destination(None, "f.txt").unwrap(), PathBuf::from("f.txt"));
        let dir = std::env::temp_dir();
        assert_eq!(destination(Some(&dir), "f.txt").unwrap(), dir.join("f.txt"));
        assert!(destination(Some(Path::new("/nope/nowhere/f.txt")), "f.txt").is_err());
    }
}
