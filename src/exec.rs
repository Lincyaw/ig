//! The `exec` backend -- run a command on the serving machine for a peer.
//!
//! This is the same deal as every other backend kind: a port is exposed and
//! granted to a named peer, and default deny still holds -- no grant, no
//! access. The only difference is what sits behind the port. Where `tcp`
//! forwards to a socket, `exec` spawns a process and wires the tunnel to its
//! stdio. The grant *is* the "this peer may run this" decision; there is no
//! second gate, and nothing here re-checks it, because `handle_bi_stream`
//! already refused an ungranted port before the stream reached a backend.
//!
//! Shaped for an agent driving it, not a human at a terminal, which is why it
//! is pipes and not a pty: the child sees `isatty()==false`, so tools stay in
//! machine mode -- no pager, no colour, no cooked echo -- and stdout, stderr
//! and the exit code come back as separate, framed things a caller can parse
//! instead of one scraped blob. One stream is one command: state does not
//! persist between calls, so a caller passes an explicit `cwd` rather than
//! relying on a `cd` from a previous run.
//!
//! Wire format, after the 2-byte port the daemon prepends transparently:
//!
//! ```text
//! caller -> server:  [u32 len][json ExecRequest]   then raw stdin until EOF
//! server -> caller:  MAGIC                          announces the exec protocol
//!                    ([u8 tag][u32 len][payload])*  tag 1=stdout, 2=stderr
//!                    [3][u32 4][i32 code]           exit, then close
//! ```
//!
//! The magic goes out before any child output so a caller that pointed `ig
//! exec` at a plain `tcp`/`unix` port -- which would forward the request bytes
//! to an upstream that knows nothing of this protocol -- fails fast with a
//! clear error instead of parsing forwarded bytes as frames.
//!
//! Streaming falls out of this for free: output is framed and flushed as it is
//! read, never buffered to completion, so `tail -f` reaches the caller line by
//! line and the exit frame simply never arrives until the process ends. The one
//! caveat is libc's block buffering of a non-tty stdout: a program that batches
//! its own output (many do off a tty) will still batch it here. Wrap it in
//! `stdbuf -oL` on the serving side if that matters.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tracing::debug;

use crate::protocol::{ErrorKind, Failure, Request, Response};

/// The peer opens the exec bi-stream with this in place of a port number. It is
/// never a real port (`serve 0` is meaningless and default-deny refuses it
/// anyway), so intercepting it ahead of the grant check is unambiguous. Probes
/// share it, and lead with `peer::PROBE_MAGIC` where an exec request leads
/// with its length prefix.
pub const SENTINEL_PORT: u16 = 0;

/// The peer's exec handler writes this before any child output. The daemon
/// proxies it through, so `ig exec` reads it as "the peer accepted and is
/// running" -- a peer that refused (not exec-granted) closes with no magic.
const MAGIC: &[u8; 4] = b"IGE1";

const TAG_STDOUT: u8 = 1;
const TAG_STDERR: u8 = 2;
const TAG_EXIT: u8 = 3;

/// A request would have to be malformed to exceed this; a genuine one is a few
/// hundred bytes. Bounds what a peer can make the server allocate up front.
const MAX_REQUEST: u32 = 64 * 1024;

/// Read/forward granularity. Also the ceiling on one frame's payload.
const CHUNK: usize = 64 * 1024;

/// What `ig exec` sends ahead of any stdin. `args` are appended to the base
/// command the service declared, so the service decides the program and the
/// caller decides the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    #[serde(default)]
    pub args: Vec<String>,
    /// Directory to run in. Absent runs in the daemon's working directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

// ============================================================================
// Server side -- called from service.rs for an `exec` backend
// ============================================================================

/// Kill the child's whole process group when this future is dropped -- which
/// happens the moment the peer connection tears down and the spawned
/// `handle_bi_stream` task is aborted. Without it, a `journalctl -f` outlives
/// the tunnel that asked for it. The group (not just the child) so a
/// `bash -c "a | b"` does not leak `b`.
struct KillGroup(Option<u32>);

impl KillGroup {
    /// Stop guarding: the child was reaped, and its pid may now be recycled.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // Safety: sending a signal to a process group; the worst a stale
            // pid can do is nothing, which is why we disarm after reaping.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

/// Serve one exec stream: read the request, spawn the command, and shuttle
/// stdio until it exits. Generic over the stream halves so an in-memory pipe
/// can stand in for QUIC in tests, exactly as `tunnel::forward_bidirectional`
/// is.
pub async fn serve<S, R>(base: &[String], mut send: S, mut recv: R) -> Result<()>
where
    S: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let req = read_request(&mut recv).await?;

    // A service with an empty base command is rejected at registration, so
    // base[0] is always present here; guard anyway rather than index blindly.
    let program = base
        .first()
        .ok_or_else(|| Failure::new(ErrorKind::Internal, "exec backend has no command"))?;

    let mut cmd = Command::new(program);
    cmd.args(&base[1..]);
    cmd.args(&req.args);
    // Run where the caller asked, else in the daemon user's home rather than
    // wherever the daemon happens to sit -- a service started by systemd or
    // launchd inherits `/`, which is a surprising place to land a command.
    // Mirrors what `ssh host cmd` does. Falls back to the inherited directory
    // only if HOME is unset.
    match &req.cwd {
        Some(dir) => {
            cmd.current_dir(dir);
        }
        None => {
            if let Some(home) = std::env::var_os("HOME") {
                cmd.current_dir(home);
            }
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so it is isolated from the daemon's signals and can be
        // killed as a unit.
        .process_group(0);

    // Announce the protocol before anything can go wrong with the spawn, so a
    // mis-targeted `ig exec` learns it is not talking to an exec port.
    send.write_all(MAGIC).await.context("writing exec magic")?;

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            // A missing or unrunnable program is the caller's mistake, not a
            // daemon failure: answer like a shell would and exit 127.
            let msg = format!("ig exec: cannot run {program}: {e}\n");
            let _ = write_frame(&mut send, TAG_STDERR, msg.as_bytes()).await;
            let _ = write_exit(&mut send, 127).await;
            return Ok(());
        }
    };

    let mut guard = KillGroup(child.id());
    debug!("exec spawned {program} (pid {:?})", child.id());

    let mut child_stdin = child.stdin.take();
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| Failure::new(ErrorKind::Internal, "child stdout missing"))?;
    let mut child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| Failure::new(ErrorKind::Internal, "child stderr missing"))?;

    let mut in_buf = vec![0u8; CHUNK];
    let mut out_buf = vec![0u8; CHUNK];
    let mut err_buf = vec![0u8; CHUNK];

    let mut stdin_open = true;
    let mut stdout_open = true;
    let mut stderr_open = true;

    // Drive stdin-in, stdout-out and stderr-out together. No spawn: one writer
    // to `send` means frames can never interleave, and awaiting a frame write
    // backpressures the child through the kernel pipe for free. If a write to
    // `send` fails the caller is gone -- stop, and let the guard kill the child.
    while stdout_open || stderr_open {
        tokio::select! {
            // Caller's stdin -> child. Once it ends, close the child's stdin so
            // a `cat`-shaped command sees EOF and finishes.
            r = recv.read(&mut in_buf), if stdin_open && child_stdin.is_some() => {
                match r {
                    Ok(0) | Err(_) => { stdin_open = false; child_stdin = None; }
                    Ok(n) => {
                        if let Some(si) = child_stdin.as_mut() {
                            if si.write_all(&in_buf[..n]).await.is_err() {
                                stdin_open = false;
                                child_stdin = None;
                            }
                        }
                    }
                }
            }
            r = child_stdout.read(&mut out_buf), if stdout_open => {
                match r {
                    Ok(0) | Err(_) => stdout_open = false,
                    Ok(n) => {
                        if write_frame(&mut send, TAG_STDOUT, &out_buf[..n]).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
            r = child_stderr.read(&mut err_buf), if stderr_open => {
                match r {
                    Ok(0) | Err(_) => stderr_open = false,
                    Ok(n) => {
                        if write_frame(&mut send, TAG_STDERR, &err_buf[..n]).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    let status = child.wait().await.context("waiting for exec child")?;
    guard.disarm();

    let _ = write_exit(&mut send, exit_code(status)).await;
    let _ = send.flush().await;
    Ok(())
}

/// The code a caller should exit with: the process's own, or 128+signal when a
/// signal killed it, mirroring a shell.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(-1)
}

async fn read_request<R: AsyncRead + Unpin>(recv: &mut R) -> Result<ExecRequest> {
    let len = recv
        .read_u32()
        .await
        .context("reading exec request length")?;
    if len > MAX_REQUEST {
        return Err(Failure::new(
            ErrorKind::Invalid,
            format!("exec request of {len} bytes is too large"),
        )
        .into());
    }
    let mut buf = vec![0u8; len as usize];
    recv.read_exact(&mut buf)
        .await
        .context("reading exec request")?;
    serde_json::from_slice(&buf).context("parsing exec request")
}

async fn write_frame<S: AsyncWrite + Unpin>(send: &mut S, tag: u8, data: &[u8]) -> Result<()> {
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    send.write_all(&header).await?;
    send.write_all(data).await?;
    send.flush().await?;
    Ok(())
}

async fn write_exit<S: AsyncWrite + Unpin>(send: &mut S, code: i32) -> Result<()> {
    write_frame(send, TAG_EXIT, &code.to_be_bytes()).await
}

/// Write the wire request header the peer's `serve` reads first. Called by the
/// daemon, which builds it from the `Request::Exec` fields before proxying.
pub(crate) async fn write_request<W: AsyncWrite + Unpin>(
    send: &mut W,
    req: &ExecRequest,
) -> Result<()> {
    let body = serde_json::to_vec(req)?;
    send.write_u32(body.len() as u32).await?;
    send.write_all(&body).await?;
    send.flush().await?;
    Ok(())
}

// ============================================================================
// Client side -- `ig exec`
// ============================================================================

/// Ask the local daemon to run a command on `peer`: send the request over the
/// control socket, and on the daemon's ack let it proxy the exec byte stream.
/// Streams the peer's stdout/stderr to ours and returns its exit code as ours.
pub async fn run(
    socket_path: &Path,
    peer: String,
    cwd: Option<String>,
    args: Vec<String>,
) -> Result<i32> {
    let stream = UnixStream::connect(socket_path).await.map_err(|e| {
        Failure::new(
            ErrorKind::Unavailable,
            format!(
                "cannot reach the daemon at {} ({e}); start it with `ig daemon`",
                socket_path.display()
            ),
        )
    })?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    // The request is one control-socket line. The daemon answers one Response
    // line -- Error if it could not set the stream up, Done once it has -- and
    // on Done the same connection becomes the raw exec stream.
    let request = Request::Exec { peer, args, cwd };
    writer
        .write_all(serde_json::to_string(&request)?.as_bytes())
        .await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;

    let mut line = String::new();
    reader.read_line(&mut line).await?;
    if line.is_empty() {
        anyhow::bail!("daemon closed the connection without replying");
    }
    match serde_json::from_str::<Response>(&line)? {
        Response::Done { .. } => {}
        // The daemon already worded it; print and pass its exit code through
        // rather than re-wrapping, exactly as the control-socket client does.
        Response::Error { kind, message } => {
            eprintln!("error: {message}");
            return Ok(kind.exit_code());
        }
        _ => anyhow::bail!("daemon answered exec with the wrong reply"),
    }

    // Pump our stdin up in the background; half-closing on EOF reaches the
    // child's stdin as an EOF.
    let stdin_pump = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let _ = tokio::io::copy(&mut stdin, &mut writer).await;
        let _ = writer.shutdown().await;
    });

    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic).await.map_err(|_| {
        Failure::new(
            ErrorKind::Denied,
            "peer closed the exec stream -- is exec granted to you there?",
        )
    })?;
    if &magic != MAGIC {
        return Err(
            Failure::new(ErrorKind::Internal, "peer did not speak the exec protocol").into(),
        );
    }

    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    let code = loop {
        let tag = match reader.read_u8().await {
            Ok(tag) => tag,
            Err(_) => {
                return Err(Failure::new(
                    ErrorKind::Internal,
                    "peer closed the stream before reporting an exit code",
                )
                .into())
            }
        };
        let len = reader.read_u32().await.context("reading frame length")? as usize;
        let mut payload = vec![0u8; len];
        reader
            .read_exact(&mut payload)
            .await
            .context("reading frame payload")?;
        match tag {
            TAG_STDOUT => {
                stdout.write_all(&payload).await?;
                stdout.flush().await?;
            }
            TAG_STDERR => {
                stderr.write_all(&payload).await?;
                stderr.flush().await?;
            }
            TAG_EXIT => {
                let bytes: [u8; 4] = payload.as_slice().try_into().map_err(|_| {
                    Failure::new(ErrorKind::Internal, "malformed exit frame from peer")
                })?;
                break i32::from_be_bytes(bytes);
            }
            other => {
                return Err(Failure::new(
                    ErrorKind::Internal,
                    format!("unknown frame tag {other} from peer"),
                )
                .into())
            }
        }
    };

    stdin_pump.abort();
    // A remote exit code is not this process's failure to classify: pass it
    // through as-is so a caller sees what the command returned.
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive `serve` over in-memory pipes as the client would, and read back
    /// the framed answer. A byte crossing the exec path, without a network.
    async fn run_exec(base: &[&str], args: &[&str], stdin: &[u8]) -> (Vec<u8>, Vec<u8>, i32) {
        // caller-writes -> server-recv ; server-send -> caller-reads
        let (mut caller_w, server_r) = tokio::io::duplex(4096);
        let (server_w, mut caller_r) = tokio::io::duplex(4096);

        let base: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        let server = tokio::spawn(async move { serve(&base, server_w, server_r).await });

        let req = ExecRequest {
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: None,
        };
        write_request(&mut caller_w, &req).await.unwrap();
        caller_w.write_all(stdin).await.unwrap();
        caller_w.shutdown().await.unwrap();

        let mut magic = [0u8; 4];
        caller_r.read_exact(&mut magic).await.unwrap();
        assert_eq!(&magic, MAGIC, "server did not announce the exec protocol");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = loop {
            let tag = caller_r.read_u8().await.unwrap();
            let len = caller_r.read_u32().await.unwrap() as usize;
            let mut payload = vec![0u8; len];
            caller_r.read_exact(&mut payload).await.unwrap();
            match tag {
                TAG_STDOUT => out.extend_from_slice(&payload),
                TAG_STDERR => err.extend_from_slice(&payload),
                TAG_EXIT => break i32::from_be_bytes(payload.try_into().unwrap()),
                other => panic!("unexpected tag {other}"),
            }
        };
        server.await.unwrap().unwrap();
        (out, err, code)
    }

    #[tokio::test]
    async fn splits_stdout_stderr_and_reports_exit() {
        let (out, err, code) = run_exec(
            &["sh", "-c", "printf hello; printf oops >&2; exit 3"],
            &[],
            b"",
        )
        .await;
        assert_eq!(out, b"hello");
        assert_eq!(err, b"oops");
        assert_eq!(code, 3);
    }

    #[tokio::test]
    async fn stdin_reaches_the_child() {
        // `cat` only ends -- and only echoes -- if its stdin is forwarded and
        // then closed on our EOF.
        let (out, _err, code) = run_exec(&["cat"], &[], b"piped in").await;
        assert_eq!(out, b"piped in");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn defaults_to_home_when_no_cwd_is_given() {
        let Some(home) = std::env::var_os("HOME") else {
            return; // no HOME to default to; nothing to assert
        };
        let (out, _err, code) = run_exec(&["pwd"], &[], b"").await;
        assert_eq!(code, 0);
        let got = std::fs::canonicalize(String::from_utf8_lossy(&out).trim()).unwrap();
        let want = std::fs::canonicalize(&home).unwrap();
        assert_eq!(got, want, "a command with no cwd did not land in $HOME");
    }

    #[tokio::test]
    async fn caller_args_append_to_the_base_command() {
        let (out, _err, code) = run_exec(&["echo"], &["appended", "words"], b"").await;
        assert_eq!(out, b"appended words\n");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn a_missing_program_is_a_clean_127_not_a_daemon_error() {
        let (_out, err, code) = run_exec(&["definitely-not-a-real-program-xyz"], &[], b"").await;
        assert_eq!(code, 127);
        assert!(
            String::from_utf8_lossy(&err).contains("cannot run"),
            "expected a shell-style message, got {:?}",
            String::from_utf8_lossy(&err)
        );
    }
}
