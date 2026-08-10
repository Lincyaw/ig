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

`ig upgrade` replaces the binary later, and needs no account either.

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

The machine *inside* the network declares what is worth reaching:

```toml
# services.toml
[[service]]
kind = "tcp"
port = 5432
upstream = "db.internal:5432"

[[service]]
kind = "unix"
port = 6000
path = "/var/run/docker.sock"

[[service]]
kind = "http"
port = 8080

  [[service.route]]
  prefix = "/gitlab"
  upstream = "gitlab.internal:80"
  strip_prefix = true
```

```sh
ig daemon --service services.toml
# Ticket: e51a1db43748a73b44c12233239cbb36a763953c7901be97443cf075c02abce2

ig peer token --label desktop > /run/token   # one-time token for the other side
```

The machine *outside* runs its daemon, then dials in with the ticket and the
token:

```sh
ig daemon
ig peer add e51a1db4... --enroll-file /run/token
```

The ports show up on its `localhost`:

```sh
psql -h 127.0.0.1 -p 5432             # the internal database
curl http://localhost:6000/version    # the other machine's docker socket
curl http://localhost:8080/gitlab/    # the internal site
```

Access is default-deny per peer, so nobody else can reach any of it. Close the
laptop, open it again, and the connection restores on its own.

To keep the daemon running:

```sh
ig autostart install -- --service ~/.config/ig/services.toml
```

That writes a systemd user unit or a LaunchAgent, starts it, and enables it at
login. Everything after `--` is handed to `ig daemon`. Peers added with
`ig peer add` are restored from the daemon's state file, so they do not need to
be repeated in the unit.

## More

`ig --help` walks the command tree -- noun first, verb second, so `ig peer
--help` and `ig port --help` list what you can do to each. Ports can also be
declared live with `ig port expose`, without a restart.

[docs/CONTRACT.md](docs/CONTRACT.md) is the reference for driving `ig` from a
program: streams, exit codes, JSON shapes, environment variables.

## Credit

Forked from [cablehead/pai-sho](https://github.com/cablehead/pai-sho) by Andy
Gayton, MIT licensed. The peer mesh -- stable identity, directed grants, token
enrollment, auto-binding, reconnection -- is his work. Maintained separately
here; it does not track upstream.
