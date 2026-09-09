# ig

Reach a machine's internal network from outside it -- an internal site, a
database on another internal host, a Unix socket -- as ordinary ports on
`localhost`. Neither machine needs an open inbound port, a public IP, or a relay
you run; both sides dial out and [iroh](https://github.com/n0-computer/iroh)
handles discovery, NAT traversal, and relay fallback.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/Lincyaw/ig/main/install.sh | sh
```

That picks the binary for your platform, checks it against the release's
`SHA256SUMS`, and puts it in `~/.local/bin`. No account, and nothing to install
first. `IG_VERSION=v0.5.0` pins a version, `IG_INSTALL_DIR` puts it elsewhere.

If you would rather not pipe a script into a shell — reasonable — read it first
(`curl -fsSL .../install.sh | less`), or do it by hand:

```sh
base=https://github.com/Lincyaw/ig/releases/latest/download
curl -fsSLO $base/ig-x86_64-unknown-linux-gnu   # or ig-aarch64-apple-darwin
curl -fsSLO $base/SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS         # shasum -a 256 -c on macOS
install -m 755 ig-x86_64-unknown-linux-gnu ~/.local/bin/ig
```

Keep the asset's published name until after the checksum: `SHA256SUMS` lists it
under that name, so renaming first leaves nothing to check.

Builds exist for x86_64 Linux and both Macs. On anything else — ARM Linux
included, for now — build it: `cargo install --git https://github.com/Lincyaw/ig`.

`ig update` replaces the binary later, and needs no account either.

Or build it: `cargo build --release`. There is no Windows build.

## Send someone a file

No daemon, no setup, nothing granted in advance. On one machine:

```sh
ig send report.pdf
# blobabvzqa2pu5lmxupyd6x2kaukacraebj6adnx6xy...
```

On the other, with that ticket:

```sh
ig recv blobabvzqa2pu5lmxupyd6x2kaukacraebj6adnx6xy...
```

It keeps offering until you stop it. The transfer is
[iroh-blobs](https://github.com/n0-computer/iroh-blobs): every chunk is verified
against its BLAKE3 tree as it arrives, an interrupted fetch resumes, and neither
side holds the file in memory. Note the ticket *is* the authorization — anyone
who has it can fetch that one file, which is the opposite of how the ports below
work, and the point of it.

## Quickstart

Two machines, one daemon each. The machine *inside* the network declares what
is worth reaching and mints an invite:

```sh
ig up                                           # daemon under systemd/launchd
ig serve 5432 --upstream db.internal:5432       # a database only it can reach
ig serve 6000 --unix /var/run/docker.sock       # its docker socket
ig serve 8080 --routes sites.toml               # internal sites, reverse-proxied
ig invite --label laptop --port 5432,6000,8080
# igidczygtsqeuiewopwnl34uleb2woi4dbbitnyp37uwhiap52o...
```

The machine *outside* joins with that one string:

```sh
ig up
ig join igidczygtsqeuiewopwnl34uleb2woi4dbbitnyp37uwhiap52o...
```

The ports show up on its `localhost`:

```sh
psql -h 127.0.0.1 -p 5432             # the internal database
curl http://localhost:6000/version    # the other machine's docker socket
curl http://localhost:8080/gitlab/    # the internal site
```

The invite carries the inside daemon's address, a single-use token good for
five minutes, and the list of ports it grants. Access is default-deny per peer,
so nobody else can reach any of it. Close the laptop, open it again, and the
connection restores on its own.

## Seeing what is going on

```sh
ig status
```

```
id      8445c4a4c6211fa30a23da773a80314a1404552fe1a783c13bacbd3b56c16f50
relay   https://use1-1.relay.n0.iroh-canary.iroh.link./
service running under systemd (user)

peers
  d89e137b29a8  laptop      online   direct 10.0.42.1:39407   2.8ms  ↑110.9K  ↓106.4K  1 tunnel  up 3h12m  offers -

served
  5432    tcp db.internal:5432            to d89e137b29a8

bindings
  (none)
```

Each peer shows whether it is up, the path in use (direct, or which relay),
the last probe's round trip, traffic on the connection, open tunnels, and how
long it has been connected. An offline peer shows when it was last seen and
why it went away. A port that could not be bound locally says so, with the
`ig bind` that moves it.

`ig ping laptop` round-trips a probe through the peer's daemon and reports the
path. `ig netcheck` is this machine's own view: public address, whether the NAT
allows hole punching, and the latency to each relay. Every command takes
`--format json`.

## Keeping it running

`ig up` writes a systemd user unit or a LaunchAgent, starts it, and enables it
at login; everything after `--` is handed to `ig daemon`:

```sh
ig up -- --service ~/.config/ig/services.toml
```

Peers you join and ports you serve are restored from the daemon's state file,
so they do not need to be repeated in the unit. `ig restart` picks up an
`ig update` or an edited service file; `ig down` stops and removes it.

Ports can also be declared in a file, the `--service` above:

```toml
# services.toml
[[service]]
kind = "tcp"
port = 5432
upstream = "db.internal:5432"

[[service]]
kind = "http"
port = 8080

  [[service.route]]
  prefix = "/gitlab"
  upstream = "gitlab.internal:80"
  strip_prefix = true
```

A file says what serves a port; who may reach it is still a grant, from
`ig invite --port` or `ig serve <port> --to <key>`.

## More

`ig --help` walks the command tree. `ig peer` is the manual path for when an
invite does not fit -- pinning a key you already have, dialing a peer that
pinned yours, minting a bare token for a pipeline.

[docs/CONTRACT.md](docs/CONTRACT.md) is the reference for driving `ig` from a
program: streams, exit codes, JSON shapes, environment variables.

## Credit

Forked from [cablehead/pai-sho](https://github.com/cablehead/pai-sho) by Andy
Gayton, MIT licensed. The peer mesh -- stable identity, directed grants, token
enrollment, auto-binding, reconnection -- is his work. Maintained separately
here; it does not track upstream.
