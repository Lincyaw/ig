//! What the CLI promises, against a real daemon.
//!
//! Everything here runs with one daemon and no peers, which is what makes it a
//! `cargo test`: no second machine, no outbound network, no shared ports, so it
//! runs in CI on every push instead of by hand when someone remembers. The
//! predecessor was a shell script that stood up two daemons over iroh, and
//! gated all of this behind a discovery dial that needed the internet and could
//! retry for a minute -- so in practice none of it ran, and four of its
//! assertions had been passing vacuously for a long time.
//!
//! The cost of the trade is real and worth naming: nothing below sends a byte
//! through a tunnel. Routing, prefix stripping, Host rewriting, keep-alive, raw
//! tcp and unix forwarding, and the local port remap are exercised only by the
//! unit tests of their own pieces (`service.rs`, `tunnel.rs`) plus whatever a
//! human tries by hand. What is covered here is the layer those pieces hang
//! from: the control socket, the exit codes, and what survives a restart.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

fn ig() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ig"))
}

/// A directory that removes itself, under /tmp rather than the target dir:
/// sockaddr_un caps a path at ~108 bytes and a target path blows through it.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "ig-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Sandbox(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running daemon, killed when it goes out of scope. Tests run in parallel
/// threads, so each one gets its own socket, key and endpoint; nothing here
/// binds a fixed port, because a port is only bound when a peer announces one.
struct Daemon {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

impl Daemon {
    fn start(sandbox: &Sandbox, name: &str, args: &[&str]) -> Self {
        let socket = sandbox.path(&format!("{name}.sock"));
        let key = sandbox.path(&format!("{name}.key"));
        let log = sandbox.path(&format!("{name}.log"));
        Self::start_with_key(&socket, &key, &log, args)
    }

    /// Restarting means the same key path -- the record lives beside it, so a
    /// new key would be a different daemon with nothing to remember.
    fn start_with_key(socket: &Path, key: &Path, log: &Path, args: &[&str]) -> Self {
        let stderr = std::fs::File::create(log).unwrap();
        let child = ig()
            .arg("--socket")
            .arg(socket)
            .arg("daemon")
            .arg("--key")
            .arg(key)
            .args(args)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("failed to spawn ig daemon");

        let daemon = Daemon {
            child,
            socket: socket.to_path_buf(),
            log: log.to_path_buf(),
        };

        // Ready when it answers, not when the socket file appears: it is bound
        // before the accept loop starts.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if daemon.run(&["id"]).status.success() {
                return daemon;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("daemon never became ready. its log:\n{}", daemon.log());
    }

    fn run(&self, args: &[&str]) -> Output {
        ig().arg("--socket")
            .arg(&self.socket)
            .args(args)
            .output()
            .expect("failed to run ig")
    }

    /// stdout of a command that must succeed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "`ig {}` failed with {:?}: {}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn code(&self, args: &[&str]) -> i32 {
        self.run(args).status.code().expect("killed by a signal")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ============================================================================
// What the control socket was told outlives the process
// ============================================================================

/// A restart used to drop every grant, backend and remap in silence, while
/// `status` had shown them a moment earlier.
#[test]
fn what_the_socket_was_told_comes_back() {
    let sandbox = Sandbox::new();
    let (socket, key, log) = (
        sandbox.path("a.sock"),
        sandbox.path("a.key"),
        sandbox.path("a.log"),
    );
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    d.ok(&[
        "serve",
        "17001",
        "--to",
        peer,
        "--upstream",
        "kept.internal:1",
    ]);
    d.ok(&["serve", "17002", "--to", peer]);
    d.ok(&["unserve", "17002"]);
    d.ok(&["bind", "17003", "--local", "17004"]);
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    let ports = d.ok(&["serve", "--format", "json"]);
    assert!(
        ports.contains("\"port\": 17001"),
        "a grant did not come back: {ports}"
    );
    assert!(
        ports.contains("tcp kept.internal:1"),
        "the backend did not come back: {ports}"
    );
    assert!(
        !ports.contains("17002"),
        "a revoke did not stick across the restart: {ports}"
    );
    assert!(
        d.ok(&["status", "--format", "json"])
            .contains("\"local\": 17004"),
        "a remap did not come back"
    );
}

/// The overlay must not join the record. Each assertion turns on there having
/// been a mutation over the socket first: that is what writes the record out,
/// and it is how `-e`, `--service` and `--bind` used to get themselves adopted.
/// Without the mutation the daemon never saves anything and a leak looks
/// exactly like no leak.
#[test]
fn startup_declarations_do_not_join_the_record() {
    let sandbox = Sandbox::new();
    let (socket, key, log) = (
        sandbox.path("b.sock"),
        sandbox.path("b.key"),
        sandbox.path("b.log"),
    );
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    let services = sandbox.path("services.toml");
    std::fs::write(
        &services,
        "[[service]]\nkind = \"tcp\"\nport = 15432\nupstream = \"db.internal:5432\"\n",
    )
    .unwrap();

    let d = Daemon::start_with_key(
        &socket,
        &key,
        &log,
        &[
            "-e",
            "17009",
            "-a",
            peer,
            "--service",
            services.to_str().unwrap(),
            "--bind",
            "17010:17011",
        ],
    );
    let ports = d.ok(&["serve", "--format", "json"]);
    assert!(
        ports.contains("17009"),
        "-e did not apply for this run: {ports}"
    );
    assert!(
        ports.contains("15432"),
        "--service did not apply for this run"
    );
    // The mutation. Anything that writes the record will do.
    d.ok(&["bind", "17005", "--local", "17006"]);
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    let ports = d.ok(&["serve", "--format", "json"]);
    let status = d.ok(&["status", "--format", "json"]);
    assert!(
        !ports.contains("17009"),
        "-e persisted itself: removing it from a unit file would not remove the port.\n{ports}"
    );
    assert!(
        !ports.contains("15432"),
        "--service persisted itself:\n{ports}"
    );
    assert!(
        !status.contains("17011"),
        "--bind persisted itself:\n{status}"
    );
    assert!(
        status.contains("\"local\": 17006"),
        "the mutation beside the overlay was lost:\n{status}"
    );
}

/// A `--service` file is what the operator just edited, so it wins for that
/// run -- without overwriting what the socket had been told about the same port,
/// which is what dropping the flag again has to bring back.
#[test]
fn a_service_file_wins_for_the_run_without_replacing_the_record() {
    let sandbox = Sandbox::new();
    let (socket, key, log) = (
        sandbox.path("c.sock"),
        sandbox.path("c.key"),
        sandbox.path("c.log"),
    );
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    let over = sandbox.path("over.toml");
    std::fs::write(
        &over,
        "[[service]]\nkind = \"tcp\"\nport = 17001\nupstream = \"from-file:1\"\n",
    )
    .unwrap();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    d.ok(&[
        "serve",
        "17001",
        "--to",
        peer,
        "--upstream",
        "kept.internal:1",
    ]);
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &["--service", over.to_str().unwrap()]);
    assert!(
        d.ok(&["serve", "--format", "json"])
            .contains("tcp from-file:1"),
        "the edited file did not win"
    );
    d.ok(&["bind", "17007", "--local", "17008"]);
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    assert!(
        d.ok(&["serve", "--format", "json"])
            .contains("tcp kept.internal:1"),
        "the record adopted the overlay, so the declaration it held is gone for good"
    );
}

#[test]
fn peer_add_is_persistent_dial_intent() {
    let sandbox = Sandbox::new();
    let (socket, key, log) = (
        sandbox.path("d.sock"),
        sandbox.path("d.key"),
        sandbox.path("d.log"),
    );
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    d.ok(&["peer", "add", peer]);
    assert!(
        d.ok(&["peer", "ls", "--format", "json"]).contains(peer),
        "peer add did not show up in the live peer table"
    );
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    assert!(
        d.ok(&["peer", "ls", "--format", "json"]).contains(peer),
        "peer add did not survive a restart"
    );

    d.ok(&["peer", "rm", peer]);
    d.stop();

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    assert!(
        !d.ok(&["peer", "ls", "--format", "json"]).contains(peer),
        "peer rm left a dial peer behind"
    );
}

#[test]
fn peer_add_promotes_a_pinned_peer() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "promote", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    d.ok(&["peer", "pin", peer, "--label", "laptop"]);
    d.ok(&["peer", "add", peer]);

    let peers = d.ok(&["peer", "ls", "--format", "json"]);
    assert!(peers.contains(peer), "the pinned peer disappeared: {peers}");
    assert!(
        peers.contains("\"label\": \"laptop\""),
        "promoting a pin should keep its label: {peers}"
    );
}

#[test]
fn peer_pin_updates_an_existing_peer() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "pin", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    d.ok(&["peer", "add", peer]);
    d.ok(&["peer", "pin", peer, "--label", "old"]);
    d.ok(&["peer", "pin", peer, "--label", "new"]);

    let peers = d.ok(&["peer", "ls", "--format", "json"]);
    assert!(
        peers.contains("\"label\": \"new\""),
        "pinning an existing peer did not update its label: {peers}"
    );
    assert!(
        !peers.contains("\"label\": \"old\""),
        "the old label leaked through after re-pinning: {peers}"
    );
}

// ============================================================================
// The control socket
// ============================================================================

#[test]
fn the_socket_is_not_readable_by_other_users() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "a", &[]);
    // Anything that reaches this socket can expose a port and mint an
    // enrollment token, and the default path is in /tmp.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&d.socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Unlinking a live daemon's socket does not stop it: it keeps its peers and its
/// bound ports and just stops being reachable, so what looked like a restart
/// would be two daemons serving the same ports.
#[test]
fn a_second_daemon_on_one_socket_refuses() {
    let sandbox = Sandbox::new();
    let first = Daemon::start(&sandbox, "a", &[]);
    let id = first.ok(&["id"]);

    let out = ig()
        .arg("--socket")
        .arg(&first.socket)
        .arg("daemon")
        .arg("--key")
        .arg(sandbox.path("dup.key"))
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(5), "want a conflict exit");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already listening"),
        "it refused without saying why"
    );
    assert_eq!(first.ok(&["id"]), id, "the first daemon was disturbed");
}

/// The probe above answers "is someone listening", which is not the same
/// question as "may I have this path". Unlinking the socket makes the first
/// answer no while the daemon holding it is still very much alive and still
/// serving its peers -- and the second daemon that then bound the path was the
/// two-daemons-one-path failure the probe exists to prevent, arrived at through
/// the probe. The lock is what closes it.
#[test]
fn a_second_daemon_refuses_even_with_the_socket_unlinked() {
    let sandbox = Sandbox::new();
    let first = Daemon::start(&sandbox, "a", &[]);

    std::fs::remove_file(&first.socket).unwrap();

    let out = ig()
        .arg("--socket")
        .arg(&first.socket)
        .arg("daemon")
        .arg("--key")
        .arg(sandbox.path("dup.key"))
        .output()
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(5),
        "a second daemon took a path a live one holds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Too long for sockaddr_un. The argument is wrong, which is not the same thing
/// as the daemon being down -- telling someone to start one sends them the wrong
/// way.
#[test]
fn a_path_that_cannot_be_a_socket_is_invalid_not_unavailable() {
    let sandbox = Sandbox::new();
    let long = sandbox.path(&format!("{}.sock", "x".repeat(120)));

    let client = ig()
        .arg("--socket")
        .arg(&long)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(client.status.code(), Some(2), "client should exit 2");

    let daemon = ig()
        .arg("--socket")
        .arg(&long)
        .arg("daemon")
        .arg("--key")
        .arg(sandbox.path("k"))
        .output()
        .unwrap();
    assert_eq!(daemon.status.code(), Some(2), "daemon should exit 2");
}

// ============================================================================
// The contract: what each port is backed by, dry runs, exit codes
// ============================================================================

#[test]
fn list_names_what_backs_each_port() {
    let sandbox = Sandbox::new();
    let routes = sandbox.path("routes.toml");
    std::fs::write(
        &routes,
        "[[route]]\nprefix = \"/a\"\nupstream = \"a.internal:80\"\n\
         [[route]]\nprefix = \"/b\"\nupstream = \"b.internal:80\"\n",
    )
    .unwrap();

    let d = Daemon::start(&sandbox, "a", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    d.ok(&["peer", "pin", peer, "--label", "outside"]);
    d.ok(&[
        "serve",
        "18080",
        "--to",
        peer,
        "--routes",
        routes.to_str().unwrap(),
    ]);
    d.ok(&[
        "serve",
        "15500",
        "--to",
        peer,
        "--upstream",
        "localhost:9201",
    ]);
    d.ok(&["serve", "16000", "--to", peer, "--unix", "/run/docker.sock"]);
    d.ok(&["serve", "19000", "--to", peer]);

    let l = d.ok(&["serve", "--format", "json"]);
    assert!(l.contains("\"backend\": \"http (2 routes)\""), "{l}");
    assert!(l.contains("\"backend\": \"tcp localhost:9201\""), "{l}");
    assert!(l.contains("\"backend\": \"unix /run/docker.sock\""), "{l}");
    assert!(
        l.contains("\"backend\": \"default 127.0.0.1:19000\""),
        "an undeclared port should say so rather than name its equivalent: {l}"
    );
}

/// Revoking the one remaining grantee by name reaches the same state as
/// revoking them all, so it has to land the same way.
#[test]
fn unexpose_retires_the_service_however_it_is_spelled() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "a", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    for spelling in [
        vec!["unserve", "16000", "--to", peer],
        vec!["unserve", "16000"],
    ] {
        d.ok(&["serve", "16000", "--to", peer, "--unix", "/run/docker.sock"]);
        assert!(d
            .ok(&["serve", "--format", "json"])
            .contains("unix /run/docker.sock"));

        d.ok(&spelling);
        let l = d.ok(&["serve", "--format", "json"]);
        assert!(
            !l.contains("/run/docker.sock"),
            "`ig {}` left a backend behind for a port nobody can reach: {l}",
            spelling.join(" ")
        );
    }
}

/// `peer rm` can leave a port with no grantee, and the rule for that port is the
/// same one `unexpose` follows: nobody can reach it, so it keeps no backend.
/// This path used to skip it, and the backend stayed registered somewhere
/// nothing lists -- so the next `expose` of that port silently served the
/// removed peer's upstream to whoever was granted it next, and a restart
/// disagreed with the running daemon because the record had retired it already.
#[test]
fn removing_a_peer_retires_the_ports_only_it_could_reach() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "rm", &[]);
    let gone = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    let other = "2ecee2029149000000000000000000000000000000000000000000000000abce";

    d.ok(&["peer", "add", gone]);
    d.ok(&[
        "serve",
        "17100",
        "--to",
        gone,
        "--upstream",
        "secret.internal:1",
    ]);
    d.ok(&["peer", "rm", gone]);

    d.ok(&["peer", "add", other]);
    d.ok(&["serve", "17100", "--to", other]);

    let ports = d.ok(&["serve", "--format", "json"]);
    assert!(
        !ports.contains("secret.internal:1"),
        "a removed peer's upstream was served to a peer that was never granted it: {ports}"
    );
    assert!(
        ports.contains("default 127.0.0.1:17100"),
        "an undeclared port should fall back to the default: {ports}"
    );
}

#[test]
fn a_dry_run_reports_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "a", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    d.ok(&["peer", "pin", peer, "--label", "outside"]);

    let before = d.ok(&["serve", "--format", "json"]);
    let out = d.ok(&[
        "serve",
        "17999",
        "--to",
        peer,
        "--upstream",
        "localhost:9201",
        "--dry-run",
        "--format",
        "json",
    ]);
    assert!(out.contains("\"dry_run\": true"), "{out}");
    assert_eq!(
        before,
        d.ok(&["serve", "--format", "json"]),
        "a dry run changed something"
    );
}

#[test]
fn the_exit_code_says_what_happened() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "a", &[]);
    let unknown = "2ecee2029149000000000000000000000000000000000000000000000000abcd";

    assert_eq!(
        d.code(&["serve", "17998", "--to", "deadbeef"]),
        2,
        "a bad key is invalid"
    );
    assert_eq!(
        d.code(&["unserve", "17997", "--dry-run"]),
        0,
        "a dry run that would have succeeded exits 0"
    );
    // Naming a peer that is not there is an ordinary outcome, not an internal
    // error: it used to arrive as exit 1 with kind "internal".
    assert_eq!(
        d.code(&["peer", "rm", unknown]),
        3,
        "an unknown peer is not found"
    );
    let json =
        String::from_utf8(d.run(&["--format", "json", "peer", "rm", unknown]).stdout).unwrap();
    assert!(json.contains("\"kind\": \"not_found\""), "{json}");

    let down = ig()
        .arg("--socket")
        .arg(sandbox.path("nobody.sock"))
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(down.status.code(), Some(7), "no daemon is unavailable");
}

// ============================================================================
// Stream hygiene
// ============================================================================

#[test]
fn results_go_to_stdout_and_nothing_else_does() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "a", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    d.ok(&["peer", "pin", peer, "--label", "outside"]);
    d.ok(&[
        "serve",
        "15500",
        "--to",
        peer,
        "--upstream",
        "localhost:9201",
    ]);

    // A listing is a result: stdout carries it, stderr stays clean, so
    // `ig port ls 2>/dev/null` never loses data.
    let out = d.run(&["serve"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("15500"));
    assert!(
        out.stderr.is_empty(),
        "stderr should be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // An action is not a value, so text mode puts nothing on stdout at all and
    // `ig port expose ... >/dev/null` has nothing to discard.
    let out = d.run(&["serve", "19000", "--to", peer]);
    assert!(
        out.stdout.is_empty(),
        "an action wrote to stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        !out.stderr.is_empty(),
        "and it should still say what it did"
    );

    // A value is bare on stdout, so `ID=$(ig id)` needs no parsing.
    let id = d.ok(&["id"]);
    assert_eq!(id.trim().len(), 64, "id should be bare hex: {id:?}");
}

/// `ig completion bash | head -1` must die the way any Unix tool does. Rust
/// ignores SIGPIPE so a write returns EPIPE instead, which surfaces as a panic
/// and exit 101 with a backtrace -- `restore_sigpipe` in main.rs is what stops
/// that, and this is the only thing holding it there.
///
/// The pipe is shrunk deliberately. `completion bash` is about 47KB and a pipe
/// buffer is 64KB, so the obvious spelling of this test lets the child write
/// everything into the buffer and exit 0 having never met a closed reader --
/// which is what the shell version of this check did for its whole life.
#[test]
#[cfg(target_os = "linux")]
fn a_reader_that_hangs_up_early_is_not_an_error() {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::ExitStatusExt;

    let mut fds = [0 as libc::c_int; 2];
    // pipe2 with O_CLOEXEC, not pipe: an inherited read end is still a reader,
    // so the child would block on a full pipe forever instead of ever meeting
    // EPIPE, and this test would hang rather than fail. dup2 onto stdout clears
    // the flag, so the write end still reaches the child.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (read_end, write_end) = (fds[0], fds[1]);
    assert!(
        unsafe { libc::fcntl(write_end, libc::F_SETPIPE_SZ, 4096) } >= 0,
        "could not shrink the pipe"
    );

    let mut child = ig()
        .args(["completion", "bash"])
        .stdout(unsafe { Stdio::from_raw_fd(write_end) })
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Read a little, proving output is flowing, then hang up with most of it
    // still unwritten.
    let mut head = [0u8; 16];
    assert!(unsafe { libc::read(read_end, head.as_mut_ptr().cast(), head.len()) } > 0);
    assert_eq!(unsafe { libc::close(read_end) }, 0);

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();

    assert_eq!(
        status.signal(),
        Some(libc::SIGPIPE),
        "should have died on SIGPIPE, got {status:?}"
    );
    assert!(
        stderr.is_empty(),
        "a closed stdout is not an application error: {stderr}"
    );
}

// ============================================================================
// Logging, and the things that never touch the daemon
// ============================================================================

#[test]
fn rust_log_can_quiet_the_daemon() {
    let sandbox = Sandbox::new();

    let noisy = Daemon::start(&sandbox, "noisy", &[]);
    assert!(
        noisy.log().contains("INFO"),
        "the default should be ig=info:\n{}",
        noisy.log()
    );

    // Ours used to be added on top of RUST_LOG, and for the same target the
    // last one wins, so the variable was documented and inert.
    let socket = sandbox.path("quiet.sock");
    let log = sandbox.path("quiet.log");
    let stderr = std::fs::File::create(&log).unwrap();
    let mut child = ig()
        .env("RUST_LOG", "ig=warn")
        .arg("--socket")
        .arg(&socket)
        .arg("daemon")
        .arg("--key")
        .arg(sandbox.path("quiet.key"))
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && !socket.exists() {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(500));
    let _ = child.kill();
    let _ = child.wait();

    let quiet = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !quiet.contains("INFO"),
        "RUST_LOG did not take effect:\n{quiet}"
    );
}

/// `--dry-run` prints the unit and touches nothing. `update` is deliberately
/// not exercised anywhere: it needs GitHub and a token, and would fail for
/// reasons that are not about ig.
#[test]
fn up_renders_a_unit_without_touching_the_system() {
    let sandbox = Sandbox::new();
    let socket = sandbox.path("a.sock");
    // The unit `ig up` would write, as the daemon reports it. Read through a
    // daemon because that is where the supervisor's state is shown now.
    let d = Daemon::start(&sandbox, "up", &[]);
    let before = d.ok(&["status", "--format", "json"]);

    let out = ig()
        .arg("--socket")
        .arg(&socket)
        .args(["up", "--dry-run", "--", "--key", "/tmp/x.key"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let unit = String::from_utf8_lossy(&out.stderr);

    // A unit pointing at whatever `ig` is on $PATH at boot is a unit that
    // silently starts a different build than the one you installed.
    assert!(
        unit.contains(env!("CARGO_BIN_EXE_ig")),
        "the unit does not name this binary: {unit}"
    );
    assert!(
        unit.contains(socket.to_str().unwrap()),
        "the socket is not spelled out: {unit}"
    );
    assert!(
        unit.contains("--key") && unit.contains("/tmp/x.key"),
        "arguments after -- were dropped: {unit}"
    );

    let after = d.ok(&["status", "--format", "json"]);
    let service = |s: &str| {
        let v: serde_json::Value = serde_json::from_str(s).unwrap();
        v["service"].clone()
    };
    assert_eq!(
        service(&before),
        service(&after),
        "a dry run installed something"
    );
}

/// An invite is one string that `join` takes whole: the address, the token,
/// and a name for the inviter. Nothing about it needs the network to check --
/// a daemon can mint one before it has a relay, and `join --dry-run` validates
/// the string without dialing.
#[test]
fn an_invite_is_one_string_that_join_accepts() {
    let sandbox = Sandbox::new();
    let inviter = Daemon::start(&sandbox, "inviter", &[]);
    let joiner = Daemon::start(&sandbox, "joiner", &[]);

    let invite = inviter.ok(&["invite", "--label", "laptop", "--port", "5432,8080"]);
    let inviter_id = inviter.ok(&["id"]).trim().to_string();
    assert!(
        invite.starts_with("igi"),
        "an invite should be an iroh-style ticket: {invite}"
    );
    let json = inviter.ok(&["invite", "--label", "ci", "--format", "json"]);
    assert!(json.contains("\"invite\": \"igi"), "{json}");

    // Validated, not dialed: the peer list must not change.
    joiner.ok(&["join", &invite, "--dry-run"]);
    assert!(
        !joiner
            .ok(&["peer", "ls", "--format", "json"])
            .contains(&inviter_id),
        "a dry run recorded the peer"
    );

    // The real thing records dial intent, and the inviter's name comes with
    // it so the joiner is not left with twelve hex characters.
    joiner.ok(&["join", &invite]);
    let peers = joiner.ok(&["peer", "ls", "--format", "json"]);
    assert!(peers.contains(&inviter_id), "{peers}");
    assert!(peers.contains("\"dial\": true"), "{peers}");

    assert_eq!(joiner.code(&["join", "not-an-invite"]), 2);
    assert_eq!(
        inviter.code(&["join", &invite]),
        2,
        "a daemon joining its own invite should be refused as invalid"
    );
}

/// A restart keeps the UDP port, so the direct addresses peers hold for this
/// daemon stay good -- on a network with no lookup service in reach, that is
/// the only way back.
#[test]
fn a_restart_binds_the_same_udp_port() {
    let sandbox = Sandbox::new();
    let (socket, key, log) = (
        sandbox.path("a.sock"),
        sandbox.path("a.key"),
        sandbox.path("a.log"),
    );
    let port_of = |status: &str| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(status).unwrap();
        v["addrs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str()?.rsplit(':').next().map(str::to_string))
            .collect()
    };

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    let first = port_of(&d.ok(&["status", "--format", "json"]));
    d.stop();
    let remembered = std::fs::read_to_string(sandbox.path("a.key.port")).unwrap();
    assert!(!first.is_empty(), "no addresses reported");
    assert!(
        first.contains(&remembered.trim().to_string()),
        "the port file says {remembered} but the daemon reported {first:?}"
    );

    let d = Daemon::start_with_key(&socket, &key, &log, &[]);
    let second = port_of(&d.ok(&["status", "--format", "json"]));
    assert_eq!(first, second, "the port changed across a restart");
}

/// What an invite said about where the inviter is survives a restart, and
/// leaves with the peer when it is removed.
#[test]
fn an_invites_addresses_are_kept_until_the_peer_is_removed() {
    let sandbox = Sandbox::new();
    let inviter = Daemon::start(&sandbox, "inviter", &[]);
    let joiner = Daemon::start(&sandbox, "joiner", &[]);
    let inviter_id = inviter.ok(&["id"]).trim().to_string();
    let invite = inviter.ok(&["invite", "--label", "laptop"]);
    joiner.ok(&["join", &invite]);

    let state = || std::fs::read_to_string(sandbox.path("joiner.key.state.json")).unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&state()).unwrap();
    assert!(
        recorded["known_addrs"][&inviter_id].is_object(),
        "the invite's addresses were not recorded: {}",
        state()
    );

    joiner.ok(&["peer", "rm", &inviter_id]);
    let recorded: serde_json::Value = serde_json::from_str(&state()).unwrap();
    assert!(
        recorded["known_addrs"][&inviter_id].is_null(),
        "removing the peer left its addresses behind: {}",
        state()
    );
}

/// `ig serve` with no port lists; with options and no port there is nothing to
/// attach them to, and saying so beats silently listing.
#[test]
fn serve_without_a_port_lists_and_options_need_one() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "serve", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    d.ok(&["serve", "15600", "--to", peer, "--upstream", "x.internal:1"]);

    let listed = d.ok(&["serve", "--format", "json"]);
    assert!(listed.contains("\"port\": 15600"), "{listed}");
    assert!(listed.contains("\"served\""), "{listed}");

    assert_eq!(d.code(&["serve", "--upstream", "x.internal:1"]), 2);
    assert_eq!(d.code(&["serve", "--to", peer]), 2);
}

/// `status` answers the questions a person has about a peer without a log to
/// read: is it up, do we dial it, when was it last seen, and why not.
#[test]
fn status_says_why_a_peer_is_offline() {
    let sandbox = Sandbox::new();
    let d = Daemon::start(&sandbox, "why", &[]);
    let peer = "2ecee2029149000000000000000000000000000000000000000000000000abcd";
    d.ok(&["peer", "pin", peer, "--label", "vm"]);
    d.ok(&["peer", "add", peer]);

    let status = d.ok(&["status", "--format", "json"]);
    let v: serde_json::Value = serde_json::from_str(&status).unwrap();
    let p = &v["peers"][0];
    assert_eq!(p["online"], false);
    assert_eq!(p["dial"], true);
    assert_eq!(p["tunnels"], 0);
    assert!(p["last_seen_secs"].is_null(), "never seen, so no timestamp");
    assert!(v["relay"].is_string() || v["relay"].is_null());
    assert!(v["service"].is_object() || v["service"].is_null());

    let text = d.ok(&["status"]);
    assert!(text.contains("offline"), "{text}");
    assert!(text.contains("dialing"), "{text}");
    assert!(text.contains("never seen"), "{text}");

    // netcheck is the endpoint's own view, and answers even before a report
    // has finished.
    let net = d.ok(&["netcheck", "--format", "json"]);
    assert!(net.contains("\"reported\""), "{net}");
}

/// Generated by walking clap's own definition, so it cannot drift from what `ig`
/// accepts. Diffing it between releases is how a breaking change gets caught.
#[test]
fn the_schema_describes_the_command_tree() {
    let out = ig().arg("--dump-schema").output().unwrap();
    assert!(out.status.success());
    let schema: serde_json::Value = serde_json::from_slice(&out.stdout).expect("not valid json");

    assert_eq!(schema["schema_version"], 1);
    let names: Vec<&str> = schema["command"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for want in [
        "daemon",
        "up",
        "down",
        "restart",
        "id",
        "status",
        "ping",
        "netcheck",
        "invite",
        "join",
        "peer",
        "serve",
        "unserve",
        "bind",
        "exec",
        "send",
        "recv",
        "update",
        "completion",
    ] {
        assert!(
            names.contains(&want),
            "the schema is missing {want}: {names:?}"
        );
    }
    // The exit code table is generated from ErrorKind rather than written out
    // beside it, so it cannot disagree with what the client actually returns.
    assert_eq!(schema["exit_codes"]["3"], "not found");
    assert_eq!(schema["exit_codes"]["5"], "conflict");
}
