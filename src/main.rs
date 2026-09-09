use anyhow::Result;
use clap::{ArgAction, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::io::IsTerminal;
use std::net::IpAddr;
use std::path::PathBuf;

mod autostart;
mod client;
mod daemon;
mod enroll;
mod exec;
mod grants;
mod peer;
mod protocol;
mod schema;
mod service;
mod state;
mod transfer;
mod tunnel;
mod upgrade;

/// How results are written to stdout.
#[derive(Copy, Clone, PartialEq, Eq, Debug, ValueEnum)]
#[value(rename_all = "lower")]
pub enum Format {
    /// For a human: bare values and small tables
    Text,
    /// For a program: a stable object per command
    Json,
}

#[derive(Parser)]
#[command(
    name = "ig",
    about = "Reach a machine's internal network from outside it",
    long_about = "Reach a machine's internal network from outside it.\n\n\
        One daemon per machine. Grant a port to a peer's key and it appears on \
        that peer's localhost. Declare what a port is backed by -- a reverse \
        proxy, a tcp forward, or a unix socket -- and the connection is made by \
        the machine that can reach it.\n\n\
        Non-interactive throughout: no command reads stdin or prompts, so every \
        operation completes in one call. See docs/CONTRACT.md for exit codes \
        and JSON shapes.",
    version
)]
struct Cli {
    /// Path to the daemon's control socket
    #[arg(long, global = true, default_value = "/tmp/ig.sock", env = "IG_SOCKET")]
    socket: PathBuf,

    /// Output format for results on stdout
    #[arg(
        long,
        global = true,
        value_enum,
        default_value = "text",
        env = "IG_FORMAT"
    )]
    format: Format,

    /// Suppress status chatter on stderr; results and errors still print
    #[arg(long, short, global = true, env = "IG_QUIET")]
    quiet: bool,

    /// Never prompt or read stdin. Already the default -- accepted so scripts
    /// can assert it, and reserved against any future prompt.
    #[arg(long, global = true, action = ArgAction::SetTrue)]
    no_input: bool,

    /// Print the whole command tree as JSON and exit
    #[arg(long, exclusive = true)]
    dump_schema: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the daemon in the foreground. `ig up` runs it under the platform's
    /// supervisor instead; this is what the supervisor runs.
    Daemon(Box<DaemonArgs>),

    /// Start the daemon under systemd or launchd and keep it running across
    /// logins and reboots. Everything after `--` is passed to `ig daemon`.
    Up {
        /// Arguments for the supervised `ig daemon`, after `--`
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "DAEMON_ARG"
        )]
        args: Vec<String>,
        /// Print the unit that would be written, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Stop the supervised daemon and remove its unit
    Down {
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Restart the supervised daemon, to pick up an update or a changed
    /// --service file
    Restart {
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Print this daemon's key, which is what peers dial and what grants name
    Id,

    /// Everything at a glance: this daemon's relay and addresses, each peer with
    /// its path, latency, traffic and open tunnels, the ports served here, and
    /// where peers' ports land locally
    Status,

    /// Round-trip a probe through a connected peer's daemon and report the path
    /// it took
    Ping {
        /// The peer: a full key, a key prefix, or an enrolment label
        peer: String,
        /// How many probes to send, one per second
        #[arg(short = 'c', long, default_value_t = 1, value_name = "N")]
        count: u32,
    },

    /// What this daemon knows about its network: relay, public address, NAT
    /// behaviour, latency to each relay
    Netcheck,

    /// Mint an invite: one string that lets another machine join this daemon,
    /// with the ports and permissions it should get. Valid for five minutes,
    /// single use, and voided by a restart.
    Invite {
        /// Name the joining peer is pinned under
        #[arg(long)]
        label: String,
        /// Port(s) served here to grant it (repeat or comma-separate). Declare
        /// what serves each with `ig serve` first, or later.
        #[arg(short = 'p', long = "port", value_delimiter = ',', value_name = "PORT")]
        ports: Vec<u16>,
        /// Also let it run a command here over `ig exec`. With no command,
        /// `bash -c`.
        #[arg(long, num_args = 0.., value_name = "CMD")]
        exec: Option<Vec<String>>,
    },

    /// Join the daemon an invite names: dial it, present the token, keep
    /// reconnecting. Its granted ports then appear on localhost here.
    Join {
        /// The invite, as `ig invite` printed it
        invite: String,
        /// Validate without changing state
        #[arg(long)]
        dry_run: bool,
    },

    /// Peers by hand: list, dial by key, remove, pin, or mint a bare token
    Peer {
        #[command(subcommand)]
        cmd: PeerCmd,
    },

    /// Grant a port to peers and declare what serves it. With no port, list
    /// what is served.
    Serve {
        /// The port as peers will see it
        port: Option<u16>,
        /// Peer key(s) to grant to; defaults to every known peer
        #[arg(long = "to", value_name = "KEY")]
        to: Vec<String>,
        /// Serve it by forwarding to any host:port this machine can reach
        #[arg(long, group = "backend", value_name = "HOST:PORT")]
        upstream: Option<String>,
        /// Serve it by forwarding to a Unix socket on this machine
        #[arg(long, group = "backend", value_name = "PATH")]
        unix: Option<PathBuf>,
        /// Serve it by reverse-proxying, using the [[route]] table in FILE
        #[arg(long, group = "backend", value_name = "FILE")]
        routes: Option<PathBuf>,
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Stop serving a port to peers. Revoking the last grant retires its
    /// backend too.
    Unserve {
        port: u16,
        /// Revoke only this peer's grant; defaults to every grant for the port
        #[arg(long = "to", value_name = "KEY")]
        to: Option<String>,
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Land a peer's port on a different local port, for when the number it
    /// announced is already taken here
    Bind {
        /// The port as the peer announces it
        port: u16,
        /// Local port to listen on; 0 asks the OS for any free port
        #[arg(long, required_unless_present = "clear")]
        local: Option<u16>,
        /// Drop the remap and go back to binding the announced port
        #[arg(long, conflicts_with = "local")]
        clear: bool,
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Run a command on a peer that granted you exec, streaming its stdout,
    /// stderr and exit code back. One call is one command; nothing persists
    /// between calls, so pass --cwd rather than relying on a prior cd.
    Exec {
        /// The peer to run on: a full key, a key prefix, or an enrolment label
        peer: String,
        /// Directory to run in on the peer
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        /// Args to pass, after `--`. Appended to the command the peer granted.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARG"
        )]
        args: Vec<String>,
    },

    /// Let a peer run a command here, over its `ig exec`. Default deny -- a peer
    /// with no grant cannot exec. Addressed by peer key, not a port.
    ExecGrant {
        /// The peer's key to permit
        key: String,
        /// The command it may run; the caller's args are appended. After `--`.
        /// Defaults to `bash -c`, so the caller passes one shell string.
        #[arg(
            long,
            num_args = 1..,
            allow_hyphen_values = true,
            value_name = "CMD"
        )]
        run: Vec<String>,
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Withdraw a peer's permission to exec here
    ExecRevoke {
        /// The peer's key
        key: String,
        /// Report what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Offer one file to whoever holds the ticket this prints, and keep offering
    /// until interrupted. Needs no daemon, and no peer set up in advance.
    Send {
        /// The file to offer
        path: PathBuf,
        /// Report what would be offered, and offer nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Fetch the file a ticket names
    Recv {
        /// The ticket `ig send` printed
        ticket: String,
        /// Where to put it: a directory to place it in, or the exact path to
        /// write. Defaults to its own name, here.
        #[arg(long, short, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Replace the destination if it already exists
        #[arg(long)]
        force: bool,
        /// Report what would be fetched, and write nothing. The file is still
        /// transferred: its name travels with the data, so there is nothing to
        /// report until it arrives. What arrives is kept, so a real run
        /// afterwards resumes rather than fetching it twice.
        #[arg(long)]
        dry_run: bool,
    },

    /// Replace this binary with the latest release. A running daemon keeps
    /// the old code until `ig restart`.
    Update {
        /// Report what is available, and change nothing
        #[arg(long)]
        dry_run: bool,
    },

    /// Print a shell completion script
    Completion {
        /// Shell to generate for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Parser)]
pub struct DaemonArgs {
    /// Where ports with no declared service forward to
    #[arg(long, default_value = "127.0.0.1")]
    pub host: IpAddr,
    /// Add peer(s) on startup
    #[arg(short = 'a', long = "add", value_name = "TICKET")]
    pub peers: Vec<String>,
    /// Serve port(s) to the --add peers on startup (repeat or comma-separate)
    #[arg(
        short = 'e',
        long = "expose",
        value_delimiter = ',',
        value_name = "PORT"
    )]
    pub ports: Vec<u16>,
    /// Path to the daemon's secret key (created if missing).
    /// Defaults to $XDG_STATE_HOME/ig/key (~/.local/state/ig/key)
    #[arg(long = "key", value_name = "PATH")]
    pub key_path: Option<PathBuf>,
    /// Read the one-time enrollment token to present from this file.
    /// Prefer this over --enroll: an argv value is visible in the process
    /// table and lands in shell history.
    #[arg(long = "enroll-file", value_name = "PATH", conflicts_with = "enroll")]
    pub enroll_file: Option<PathBuf>,
    /// One-time enrollment token to present to the --add peers.
    /// Leaks through argv; prefer --enroll-file.
    #[arg(long, value_name = "TOKEN")]
    pub enroll: Option<String>,
    /// Bind a peer's port to a different local port, as REMOTE:LOCAL
    /// (repeatable). Same as `ig bind`, applied at startup.
    #[arg(long = "bind", value_name = "REMOTE:LOCAL", value_parser = parse_bind)]
    pub binds: Vec<(u16, u16)>,
    /// Declare what served ports are backed by, from a TOML file (repeatable)
    #[arg(long = "service", value_name = "FILE")]
    pub services: Vec<PathBuf>,
}

#[derive(Subcommand)]
pub enum PeerCmd {
    /// List known peers and the ports they expose to us
    Ls,
    /// Dial a peer by key and keep reconnecting. `ig join` does this with an
    /// invite; this is for a peer that pinned your key already.
    Add {
        /// The peer's key, as printed by `ig id`
        key: String,
        /// Read a one-time enrollment token to present from this file.
        /// Prefer this over --enroll: an argv value is visible in the process
        /// table and lands in shell history.
        #[arg(long = "enroll-file", value_name = "PATH", conflicts_with = "enroll")]
        enroll_file: Option<PathBuf>,
        /// One-time enrollment token to present to the peer.
        /// Leaks through argv; prefer --enroll-file.
        #[arg(long, value_name = "TOKEN")]
        enroll: Option<String>,
        /// Validate without changing state
        #[arg(long)]
        dry_run: bool,
    },
    /// Disconnect from a peer, drop its pin and every grant naming it
    Rm {
        /// The peer's key
        key: String,
        /// Validate without disconnecting
        #[arg(long)]
        dry_run: bool,
    },
    /// Authorize a peer by key, with no token (host-attested enrollment)
    Pin {
        /// The peer's key, e.g. reported by the workload over vsock
        key: String,
        /// Label to pin the peer under
        #[arg(long)]
        label: String,
        /// Validate without pinning
        #[arg(long)]
        dry_run: bool,
    },
    /// Mint a bare one-time enrollment token, valid 5 minutes. `ig invite`
    /// wraps one of these with this daemon's address.
    Token {
        /// Label to pin the enrolling peer under
        #[arg(long)]
        label: String,
        /// Port(s) to grant whoever claims it (repeat or comma-separate)
        #[arg(short = 'p', long = "port", value_delimiter = ',', value_name = "PORT")]
        ports: Vec<u16>,
    },
}

/// Parse a `--bind REMOTE:LOCAL` pair, so a typo is a usage error from clap
/// rather than a failure part-way through daemon startup.
fn parse_bind(arg: &str) -> Result<(u16, u16), String> {
    let (remote, local) = arg
        .split_once(':')
        .ok_or_else(|| format!("wants REMOTE:LOCAL, got {arg}"))?;
    Ok((
        remote
            .parse()
            .map_err(|_| format!("bad remote port {remote}"))?,
        local
            .parse()
            .map_err(|_| format!("bad local port {local}"))?,
    ))
}

/// Read an enrollment token from a file, trimming the newline a shell redirect
/// leaves behind.
pub(crate) fn read_token(path: &std::path::Path) -> Result<String> {
    let token = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read enrollment token {}: {e}", path.display()))?;
    Ok(token.trim().to_string())
}

/// Die quietly when the reader of stdout goes away, as every other Unix tool
/// does. Rust ignores SIGPIPE so that a write returns `EPIPE` instead, which
/// surfaces as a panic and exit 101 -- `ig completion bash | head` should not
/// print a backtrace.
fn restore_sigpipe() {
    // Safety: installing the default disposition for one signal, before any
    // thread has been spawned.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[tokio::main]
async fn main() {
    restore_sigpipe();
    let cli = Cli::parse();

    // The exit code is the contract; see docs/CONTRACT.md.
    let code = match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            protocol::Failure::kind_of(&e).exit_code()
        }
    };
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    if cli.dump_schema {
        println!("{}", schema::dump(&Cli::command())?);
        return Ok(0);
    }

    let Some(command) = cli.command else {
        Cli::command().print_help()?;
        return Ok(protocol::ErrorKind::Invalid.exit_code());
    };

    match command {
        Command::Completion { shell } => {
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_string();
            clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
            Ok(0)
        }
        Command::Daemon(args) => {
            init_logging(cli.quiet);
            let enroll = match &args.enroll_file {
                Some(path) => Some(read_token(path)?),
                None => args.enroll.clone(),
            };
            daemon::run(
                &cli.socket,
                daemon::Options {
                    host: args.host,
                    peers: args.peers,
                    ports: args.ports,
                    key_path: args.key_path,
                    enroll,
                    binds: args.binds,
                    service_configs: args.services,
                },
            )
            .await?;
            Ok(0)
        }
        // None of these talk to the daemon: one drives the platform's
        // supervisor, one drives GitHub, and the two file commands are their own
        // short-lived endpoint with their own identity.
        Command::Send { path, dry_run } => {
            init_logging(cli.quiet);
            transfer::send(&path, dry_run, cli.format, cli.quiet).await
        }
        Command::Recv {
            ticket,
            out,
            force,
            dry_run,
        } => {
            init_logging(cli.quiet);
            transfer::recv(
                &ticket,
                out.as_deref(),
                force,
                dry_run,
                cli.format,
                cli.quiet,
            )
            .await
        }
        Command::Up { args, dry_run } => autostart::install(&cli.socket, args, dry_run, cli.format),
        Command::Down { dry_run } => autostart::uninstall(dry_run, cli.format),
        Command::Restart { dry_run } => autostart::restart(dry_run, cli.format),
        Command::Update { dry_run } => upgrade::run(dry_run, cli.format).await,

        // Repeats a request rather than streaming, so it is its own loop here
        // instead of a single round trip through the client.
        Command::Ping { peer, count } => client::ping(&cli.socket, &peer, count, cli.format).await,

        // Streams bytes rather than exchanging one request/response, so it does
        // not render like the control-socket commands below. It still talks to
        // the daemon over the control socket, which then proxies to the peer.
        Command::Exec { peer, cwd, args } => {
            init_logging(cli.quiet);
            exec::run(&cli.socket, peer, cwd, args).await
        }

        other => client::run(&cli.socket, other, cli.format, cli.quiet).await,
    }
}

/// Does this `RUST_LOG` already say something about our own logs?
///
/// A bare level (`RUST_LOG=debug`) sets the default for everything and so
/// counts; a directive for another crate does not. Without this test, adding our
/// own directive would replace whatever `RUST_LOG` said about `ig` -- same
/// target, last one wins -- and the variable would look supported while doing
/// nothing.
fn covers_us(spec: &str) -> bool {
    spec.split(',').filter(|d| !d.trim().is_empty()).any(|d| {
        match d.split_once('=') {
            Some((target, _)) => {
                let target = target.trim();
                target == "ig" || target.starts_with("ig::")
            }
            // No target: a bare level, which applies to us too.
            None => true,
        }
    })
}

/// Colour only when a human is watching stderr. Piping the daemon's logs into
/// a file should not fill it with escape codes.
fn init_logging(quiet: bool) {
    let ours = if quiet { "ig=warn" } else { "ig=info" };
    // RUST_LOG wins where it speaks, and our default fills in the rest, so
    // `RUST_LOG=iroh=debug` still gets ig's own lines.
    let filter = match std::env::var("RUST_LOG") {
        Ok(spec) if !spec.trim().is_empty() => {
            if covers_us(&spec) {
                tracing_subscriber::EnvFilter::new(spec)
            } else {
                tracing_subscriber::EnvFilter::new(format!("{spec},{ours}"))
            }
        }
        _ => tracing_subscriber::EnvFilter::new(ours),
    };
    tracing_subscriber::fmt()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bind_wants_two_ports() {
        assert_eq!(parse_bind("5432:5433"), Ok((5432, 5433)));
        assert!(parse_bind("5432").is_err());
        assert!(parse_bind("5432:").is_err());
        assert!(parse_bind("nope:5433").is_err());
    }

    #[test]
    fn rust_log_is_honoured_where_it_speaks_for_us() {
        // Ours would otherwise silently replace these.
        assert!(covers_us("ig=debug"));
        assert!(covers_us("ig::peer=trace"));
        assert!(covers_us("debug"), "a bare level applies to ig too");
        assert!(covers_us("iroh=debug,ig=warn"));

        // Nothing here says anything about us, so our default still applies.
        assert!(!covers_us("iroh=debug"));
        assert!(!covers_us("iroh=debug,pingora=info"));
        assert!(!covers_us(""));
        // A crate whose name merely starts with "ig" is not us.
        assert!(!covers_us("ignore=debug"));
    }
}
