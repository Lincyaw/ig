# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

`ig` is a single Rust binary crate (edition 2021, flat `src/*.rs`, no workspace):
encrypted peer-to-peer port forwarding over [iroh](https://github.com/n0-computer/iroh),
where an exposed port is backed by a reverse proxy (pingora as a library), a tcp
forward, or a unix socket. Default deny — every port is granted to a named peer key.

## Verifying a change

What CI runs, and the bar for calling a change done:

```sh
cargo fmt --check
cargo build
cargo test
cargo clippy --all-targets --all-features -- -D warnings
```

Clippy runs with `-D warnings`, so a warning is a failure. `cargo test` is the
whole suite — unit tests plus `tests/cli.rs`, which drives the built binary
against a real daemon. Nothing needs the network or a fixed port, and it takes
about three seconds, so there is no separate manual pass to remember.

What no test covers: a byte crossing a tunnel. Routing, Host rewriting,
keep-alive, tcp/unix forwarding, cross-peer port collisions, probing and
reconnection are only exercised as their own units. Touching `service.rs`
routing, `tunnel.rs`, or the connection loop in `peer.rs` means trying it by
hand against two daemons — and prefer adding to `tunnel.rs`'s tests over
`cli.rs`, since both sides of the copy loop are generic so an in-memory pipe
can stand in for QUIC. See `tests/README.md` for why it is this way. After
touching reconnection, probing, or the transport config, run `tests/netem.sh`
(two daemons in a private netns under `tc netem`, no root needed, four
minutes) and compare its table with the last run; it is what found the probe
deadlock, the stream cap, and the reconnect storm.

## Error handling drives the exit code

Every failure path must be tagged, or it silently becomes exit 1:

```rust
return Err(Failure::new(ErrorKind::Conflict, "peer already exists").into());
```

`anyhow::Result` everywhere; a `protocol::Failure { kind, message }` is attached
into the chain, and `Failure::kind_of(&err)` downcasts it back out to pick the
exit code (`Internal` if nothing tagged it). The daemon classifies once and the
client agrees — never re-derive a kind from message text.

No `unwrap()`/`expect()` in the CLI, network, or peer paths — `client.rs`,
`peer.rs`, `grants.rs`, `tunnel.rs`, `exec.rs`, `protocol.rs`, `autostart.rs`,
`upgrade.rs` and `schema.rs` have none, and new code there should keep it that
way. The
exceptions are deliberate and narrow: `Mutex`/`RwLock` poison propagation in
`service.rs` and `enroll.rs`, and one static tracing directive in `main.rs`.
Two `expect()`s in `service.rs::upstream_peer` encode invariants held by
`request_filter` and `validate()`; if you touch either, re-check them.

## Invariants that are easy to break

- **Only the control socket writes state.** The daemon holds one `State` — the
  record of what the socket was told — and `Daemon::remember` is the only thing
  that edits it. Startup declarations (`-e`, `--service`, `--bind`) go to the
  live tables and never to the record, so dropping `-e 22` from a unit file
  drops the port, and a `--service` file wins for that run without overwriting
  what the socket had declared. The one indirect writer is
  `Daemon::apply_enrollments`: an invite's grants were declared over the
  socket and only their grantee was unknown, so they are recorded when the
  invited peer enrolls. Nothing else may reach `remember`. Do not reintroduce
  a `snapshot()` that derives the record from the live grant/service/bind
  tables: those hold the overlay too, nothing in them says which is which, and
  the first `serve` after boot then adopts the whole unit file. Three tests in `tests/cli.rs` pin this; each
  one makes a socket mutation during the overlay run, because without one the
  daemon never saves anything and a leak looks exactly like no leak.
- **File modes are asserted in tests.** Key, `<key>.state.json`,
  `<key>.peers.json`, and the control socket are 0600; a state dir that `ig`
  creates is 0700, one that already exists is left alone. State writes are
  write-then-rename.
- **`ig daemon` never forks.** systemd and launchd must own the process. Do not
  add self-daemonizing or a pidfile.
- **Keep `restore_sigpipe()` in `main.rs`.** Without it
  `ig completion bash | head -1` panics (exit 101) instead of dying on SIGPIPE
  (141). There is a regression test.
- **No Windows support, by design** — AF_UNIX control socket, unix sockets as a
  backend kind, SIGPIPE through libc. Release targets are linux-gnu x86_64 and
  both macOS arches.
- `build.rs` exports `IG_TARGET` so `ig update` can only request the release
  asset for its own triple.

## The CLI is a contract

`docs/CONTRACT.md` is versioned with the crate: flags, subcommand names, exit
codes and JSON shapes are promises; `detail` strings, `backend` strings, and
error messages are human-facing and explicitly not parseable. Read it before
changing any of the former, and classify the change as minor (additions) or
major (removals, changed meanings).

Hold the line on: stdout carries results only and stderr everything else (an
action prints nothing to stdout in text mode); `--dry-run` exists on every
mutating command and validates everything the real call would; nothing prompts
or reads stdin. `--dump-schema` is generated by walking clap's own definition,
so it cannot drift — leave it that way.

When the CLI surface changes, update `.claude/skills/ig/SKILL.md` in the same
change so the usage skill does not document flags that no longer exist.

The command vocabulary follows tailscale where it fits (`up`, `down`, `status`,
`ping`, `netcheck`, `serve`, `update`), and `invite`/`join` is the pairing
flow; `ig peer` is the manual path. Do not add a second spelling of any of
these.

## Conventions

Comments and commit bodies are rationale-first prose: module `//!` headers
explain why the design is what it is, and inline comments name the failure they
prevent. Match that register rather than narrating what the code does.

Commits are conventional, lowercase, imperative, no scopes — `feat:`, `fix:`,
`docs:`, `ci:`, `refactor!:` for breaking. The subject is a declarative sentence
("fix: ig up must replace a running daemon"), and the body explains
the failure, why it mattered, and how it was found.

Releases, when asked: bump `Cargo.toml`, commit `release: X.Y.Z` with a body
justifying the semver choice against `docs/CONTRACT.md`, push, then tag
`vX.Y.Z` and push the tag — that is what "release" means here, and the tag is
what triggers the release workflow (`.github/workflows/release.yml`, on `v*`).
"Cut a release" includes the tag; do not stop at the commit.

Stale names and dead references (`iroh-gate`, `pai-sho`) can be fixed in passing
when already editing nearby.
