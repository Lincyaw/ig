---
name: ig
description: "Operate ig, a peer-to-peer tunnel that makes one machine's internal network reachable from another machine -- internal-only websites, databases on private hosts, unix sockets, ports behind NAT. Use this skill whenever the user wants to reach something only one specific machine can see (a corporate intranet site, a database behind a bastion, a docker socket on a laptop), whenever they mention ig / a jump host / tunnelling or tunneling into an internal network, and whenever an ig command, a services.toml, or a route table needs writing or debugging. Use it even when they describe the problem without naming the tool: 'I need a VPN into the office', 'expose this port to my other box', 'my server can't resolve that hostname but my laptop can'. Do NOT use it for ordinary local port forwarding that plain ssh -L already solves between two reachable hosts, or for public-internet ingress tools like ngrok or Cloudflare Tunnel."
---

# ig

`ig` moves reach, not packets you have to think about. A machine that can see
something makes it appear as a port on another machine's `localhost`. Neither
side needs an open inbound port or a public IP.

Two daemons, one per machine. Keep the roles straight, because getting them
backwards is the most common mistake:

- **inside** -- the machine that *can already reach* the thing. It declares what
  is worth reaching, serves it, and mints the invite. Every upstream connection
  is made from here, so names resolve with this machine's resolver and the
  upstream sees this machine's address.
- **outside** -- the machine that *wants* it. It joins with the invite, and the
  granted ports appear on its `127.0.0.1`. It runs no configuration of its own.

If the user says "I want to reach X from Y", then X's machine is inside and Y is
outside. Say which is which back to them before writing commands -- a
misread here produces a setup that looks right and connects to nothing.

The command vocabulary is deliberately tailscale's where it fits: `up`, `down`,
`status`, `ping`, `netcheck`, `serve`, `update`.

## Setting it up

Four commands, three on the inside and one on the outside:

```sh
# --- inside ---
ig up                                          # daemon under systemd / launchd
ig serve 5432 --upstream db.internal:5432      # declare what a port serves
ig invite --label laptop --port 5432           # -> one string, the invite

# --- outside ---
ig up
ig join <INVITE>
```

`ig invite` mints a single-use token, valid five minutes, voided if the inside
daemon restarts, and wraps it with the daemon's address and the ports it
grants. `ig join` dials, presents it, and keeps reconnecting from then on. The
ports named in `--port` bind on the outside machine as soon as it is enrolled;
nothing else to import.

`--port` can be repeated or comma-separated, and can name ports that are not
served yet -- the grant waits for the `ig serve`. `--exec` on an invite also
lets the joiner run commands here (see below).

## Choosing the backend

This is the decision that matters, and `--help` will not make it for you. On the
inside machine, a served port needs to know what serves it:

| The thing you want | Flag | Why this one |
|---|---|---|
| One `host:port` only that machine can reach | `--upstream db.internal:5432` | Raw bytes, any protocol. The name resolves on the inside machine. |
| Several internal websites behind one port, routed by path or Host | `--routes sites.toml` | A real reverse proxy: path routing, prefix stripping, Host rewriting, TLS termination. |
| A unix socket that exists only on that filesystem | `--unix /var/run/docker.sock` | Raw bytes to the socket. |
| Something on the inside machine's own localhost | *(no flag)* | Falls back to `--host:<port>`, default `127.0.0.1`. |

Two traps worth naming up front:

- **Reach for `--upstream` before `--routes`.** A single internal site does not
  need a route table; `--upstream wiki.internal:80` is enough and has fewer
  moving parts. Use `--routes` only when one port must serve more than one
  upstream, or when you need Host rewriting or TLS termination.
- **A unix socket forwarded out arrives as a TCP port.** `--unix` is about where
  the *inside* end lives. The outside machine always gets `127.0.0.1:<port>`, so
  tools that insist on a socket path need their TCP equivalent
  (`DOCKER_HOST=tcp://127.0.0.1:6000`).

## Seeing what is going on

`ig status` on either side is the first thing to run, and usually the last:

```
id      8445c4a4c621...
relay   https://use1-1.relay.n0.iroh-canary.iroh.link./
service running under systemd (user)

peers
  d89e137b29a8  laptop   online   direct 10.0.42.1:39407   2.8ms  ↑110.9K  ↓106.4K  1 tunnel  up 3h12m  offers -
  1f00aa99bb00  ci       offline  last seen 4m ago, waiting for it to dial
      no answer to 2 probes in a row

served
  5432    tcp db.internal:5432            to d89e137b29a8

bindings
  127.0.0.1:5432                          from 8445c4a4c621
  port 8080 NOT bound                     from 8445c4a4c621
      failed to bind 127.0.0.1:8080: Address already in use; move it with `ig bind 8080 --local 0`
```

Read it from the inside to confirm the grant landed (`served ... to <key>`),
from the outside to confirm the port bound. Per peer: the path in use (direct,
or which relay), the last probe's round trip, traffic on the connection, open
tunnels, connection age, and for an offline peer when it was last seen and why
it went. A port that failed to bind says so, with the fix.

- `ig ping <peer>` -- one application-level round trip through the peer's
  daemon, with the path it took. `-c 5` for a few. `<peer>` is a key, a key
  prefix, or a label; the inviter's hostname becomes its label on the joiner.
- `ig netcheck` -- this machine's own network: public address, whether the NAT
  keeps a stable mapping (hole punching works) or varies it (expect the relay),
  latency to each relay.
- `--format json` on any of them for a script.

A tunnel that resolves but returns nothing usually means the backend is wrong,
not that the tunnel is broken; the `served` column names the backend.

## Running a command on a peer (`ig exec`)

Remote command execution without ssh, for an agent to drive. This is *not* a
backend on a port -- it is addressed by peer. The inside machine grants a peer
the right to exec; the outside machine runs commands by peer. Default deny: a
peer with no grant cannot exec.

```sh
# inside: let a peer run a command here. Default command is `bash -c`.
ig invite --label laptop --exec               # at enrollment, or later:
ig exec-grant <outside-key>                   # == --run bash -c
ig exec-grant <outside-key> --run journalctl -f   # a fixed command instead
ig exec-revoke <outside-key>                  # take it back
ig status                                     # shows "may exec: bash -c" under the peer

# outside: run a command on that peer, stdout/stderr/exit code streamed back
ig exec <peer> -- 'grep -c MARKER /var/log/app.log'   # one shell string
echo "$patch" | ig exec <peer> -- 'git -C /srv/app apply'   # stdin forwarded
ig exec <peer> --cwd /srv/app -- 'ls -la'             # run somewhere specific
```

The things that trip people up:

- **`bash -c` takes the whole command as one argument.** It reads *one* script
  string; further words become its `$0, $1, …`, not more command. So
  `ig exec <peer> -- echo hi there` runs `echo` with no args. Quote it:
  `ig exec <peer> -- 'echo hi there'`. Granting a program directly instead
  (`--run journalctl`) appends cleanly: `ig exec <peer> -- -u nginx -f`.
- **One call is one command; nothing persists.** A `cd` in one call is gone by
  the next -- pass `--cwd`, or absolute paths.
- **The exit code is the command's own** (like `ssh host cmd`). Set-up failures
  (no daemon, no such peer, peer offline, exec not granted to you) print
  `error:` to stderr first, so an agent can tell them from a command that itself
  exited with that code.
- **Streaming just works.** `ig exec <peer> -- 'journalctl -f'` reaches you line
  by line, and killing the `ig exec` client kills the remote process. The one
  snag: a non-tty stdout makes many tools block-buffer their output, so wrap
  them (`stdbuf -oL grep …`, `python -u`) if a stream stalls.

**This is arbitrary remote code execution as the daemon's user.** The grant is
the gate -- only the granted peer can exec, and only what you granted -- but
treat it like handing that peer a shell: grant a specific command rather than
`bash` where you can (`--run journalctl -f`), run the daemon as a restricted
user, and do not grant a key you would not `ssh` from.

## Keeping it running

`ig up` writes a systemd user unit or a LaunchAgent, points it at the running
binary by absolute path, starts it, and enables it at login. Everything after
`--` is handed to `ig daemon`:

```sh
ig up -- --service ~/.config/ig/services.toml
```

`ig status` shows whether the unit is installed and running. `ig restart` picks
up an `ig update` or an edited service file; `ig down` stops it and removes the
unit. `ig up --dry-run` prints the unit instead of writing it, which is also
the fastest way to answer "what exactly would this run".

`ig daemon` is the foreground process the supervisor runs, and it never forks.
Do not reach for `&` and `nohup` as the answer to "run it in the background" --
that is what `ig up` is for.

`ig update` replaces the binary with the latest release, checked against the
release's `SHA256SUMS`. It does not restart anything -- a running daemon keeps
executing the old code until `ig restart`.

What you declare over the control socket -- peers from `join`, grants and
backends from `serve`, `bind` remaps, what an invite granted -- is written to
`<key>.state.json` and restored on startup, so do not bake it into the unit to
survive reboots. Declarations passed to `ig daemon` (`-a`, `-e`, `--service`,
`--bind`) work the other way round: they are an overlay for that run and are
not recorded, so a `--service` file wins over a stored backend for the same
port, and dropping `-e` from a unit drops that grant. Use the unit to keep the
daemon running and to apply intentional startup overlays; use `join`, `serve`
and `invite` for what you are deciding now.

## The manual path (`ig peer`)

When an invite does not fit -- you already have the other machine's key, or a
pipeline keeps secrets in files -- the pieces an invite bundles are available
one at a time. `ig id` prints a machine's key, which is public.

```sh
# inside: authorize by key, no token
ig peer pin <OUTSIDE_KEY> --label laptop
ig serve 5432 --upstream db.internal:5432 --to <OUTSIDE_KEY>

# outside: dial by key
ig peer add <INSIDE_KEY>

# or, a bare token for a machine whose key you cannot know in advance
ig peer token --label ci --port 5432 > /run/token          # inside
ig peer add <INSIDE_KEY> --enroll-file /run/token          # outside
```

`ig peer ls` lists what `status` shows about peers; `ig peer rm <key>`
disconnects one and drops its pin and every grant naming it. Note that
`ig serve <port>` without `--to` grants to every peer currently known, so on a
daemon with several peers name the one you mean.

## When it does not work

Start with `ig status` on both sides; most of this is written there now.

**The peer is offline.** The second line under it says why: `dial failed:
no answer within 10s` means the other daemon is not reachable at all (is it
running? `ig status` there); `not authorized` on the *inside* log means the
outside presented no valid token -- mint a fresh invite, they expire in five
minutes and die with a restart; `no answer to 2 probes in a row` means the
transport was up but the daemon stopped answering. `waiting for it to dial`
means this side pinned the peer and is not dialing -- that is the inside's
normal state; the outside is the one that dials.

**Online, but slow.** Look at the path. `relay https://...` means hole punching
did not succeed and every byte goes through that relay; `ig netcheck` says
whether the NAT is the reason (`varies by destination`). Direct paths usually
appear within a few seconds of connecting; if one never does, both sides are
behind NATs that cannot be punched.

**A granted port never appears on the outside machine.** Run `ig status` on the
inside and check the `to` column of `served` actually holds the outside
machine's key -- a grant to the wrong key, or to nobody, looks identical to a
working one until you look. A `--service` file declares backends but grants
nothing by itself: the grant comes from `invite --port` or `serve --to`.

**`port N NOT bound` under bindings.** Something local already owns that
number. The peer chose it, so move it on your side:

```sh
ig bind 5432 --local 5433     # the peer's 5432 arrives on localhost:5433
ig bind 5432 --local 0        # or let the OS pick; status reports which
ig bind 5432 --clear          # back to the announced number
```

**An HTTP upstream serves the wrong site, or a default landing page.** The Host
header. The client dialed `127.0.0.1:8080` through a tunnel, so its Host names
the tunnel rather than the site, and an upstream that vhosts on Host has no way
to know better. Set `host_header` on the route.

**A port stopped working after `unserve`.** Revoking the *last* grant for a
port retires its backend too. `serve` it again with the backend, not just the
grant.

**Exit code 7.** No daemon is listening on that control socket. Check `--socket`
or `IG_SOCKET`; the default is `/tmp/ig.sock`. `ig up` starts one.

**Two daemons on one machine collide.** They need distinct `--socket` *and*
distinct `--key`, or the second silently shares the first's identity.

**HTTP/2 or a WebSocket through the http backend.** Downstream is HTTP/1.1 only,
by design -- a QUIC stream cannot un-read bytes, so the h2c preface sniff is
skipped. WebSocket upgrades are untested. Browsers through the tunnel are
unaffected. If the user needs h2c end to end, `--upstream` instead of `--routes`
carries bytes without interpreting them.

## Driving it from a script or an agent

`ig` is built to be called without a human present, so use that rather than
parsing prose:

- `--format json` on any command; `--dry-run` on every mutating one.
- Exit codes carry the reason: `2` invalid, `3` not found, `4` denied, `5`
  conflict, `7` no daemon or peer offline. Branch on these, never on the
  message text.
- `detail`, `backend`, `path`, `last_error` and error message strings are
  human-facing and may be reworded in any release. Do not build logic on them.
- Nothing prompts or reads stdin, ever, so one call always completes an
  operation.

```sh
ig status --format json | jq -r '.peers[] | select(.online) | .key'
ig serve 8080 --routes sites.toml --dry-run --format json
```

`ig --dump-schema` emits the whole command tree as JSON, generated from the
parser itself. Read it when constructing an invocation you are unsure of --
it cannot drift from what `ig` actually accepts. `docs/CONTRACT.md` in the repo
is the prose version.

## Reference

### Route tables (`--routes`)

A list tried in order, first match wins. A route needs `upstream` or `unix`, and
nothing else is required.

```toml
[[route]]
prefix = "/gitlab"
upstream = "gitlab.internal:80"     # resolved by the inside machine
strip_prefix = true
host_header = "gitlab.internal"     # set this whenever the upstream vhosts

[[route]]
host = "wiki.local"                 # matched against the request's Host header
upstream = "wiki.internal:443"
tls = true                          # terminate TLS here, so the outside need not

[[route]]
prefix = "/app"
unix = "/run/app.sock"              # an HTTP server on a unix socket
```

| Key | Meaning |
|---|---|
| `host` | Match the request's Host header, hostname only, case-insensitive. Optional. |
| `prefix` | Match a path prefix, at a segment boundary: `/gitlab` covers `/gitlab` and `/gitlab/issues`, not `/gitlabfoo`. Optional. |
| `upstream` | Where to send it, `host:port`. This or `unix` is required. |
| `unix` | Send it to an HTTP server on a unix socket instead. |
| `tls` | Speak TLS to the upstream. |
| `sni` | SNI to present. Defaults to the upstream hostname. |
| `strip_prefix` | Remove `prefix` from the path before forwarding. |
| `host_header` | Host header to send. Defaults to the upstream hostname. |

A route with neither `host` nor `prefix` matches everything, so put it last. An
unmatched request gets a 404.

### Startup declarations (`--service`)

The same backends, in one file. `kind` picks which:

```toml
[[service]]
kind = "http"
port = 8080

  [[service.route]]                 # the route table, inline
  prefix = "/gitlab"
  upstream = "gitlab.internal:80"
  strip_prefix = true

[[service]]
kind = "tcp"
port = 5432
upstream = "db.internal:5432"

[[service]]
kind = "unix"
port = 6000
path = "/var/run/docker.sock"
```

There is no `exec` service kind: exec is granted to a peer, not backed onto a
port. See "Running a command on a peer" above.

### Command tree

```
ig up [-- <daemon args>]          Run the daemon under systemd / launchd
ig down                           Stop it and remove the unit
ig restart                        Restart it (after update, or a changed --service)
ig daemon [options]               The foreground daemon the supervisor runs

ig status                         Self, relay, service, peers, served ports, bindings
ig id                             This daemon's key
ig ping <peer> [-c N]             Round trip through a peer's daemon, and the path
ig netcheck                       Relay, public address, NAT behaviour, relay latency

ig invite --label <l> [--port P,..] [--exec [CMD..]]   One string that lets a machine join
ig join <invite>                  Dial the inviter, present the token, keep reconnecting

ig serve [<port>] [--to <key>] [--upstream H:P | --unix P | --routes F]
                                  Grant a port and declare what serves it; no port lists
ig unserve <port> [--to <key>]
ig bind <port> --local <p> | --clear   Land a peer's port elsewhere

ig peer ls                        Known peers
ig peer add <key> [--enroll-file F]    Dial by key (the peer pinned you, or a token)
ig peer rm <key>                  Disconnect, drop its pin and grants
ig peer pin <key> --label <l>     Authorize by key, no token
ig peer token --label <l> [--port P,..]   A bare token, for pipelines

ig exec-grant <key> [--run <cmd...>]   Let a peer exec here (default bash -c)
ig exec-revoke <key>              Take it back
ig exec <peer> [--cwd <dir>] -- <cmd...>   Run a command on a peer that granted you exec

ig send <file>                    Offer one file; prints a ticket, serves until ^C
ig recv <ticket> [-o <path>]      Fetch the file a ticket names

ig update                         Replace this binary with the latest release
ig completion <shell>
```

Global on every command: `--socket` (`IG_SOCKET`), `--format` (`IG_FORMAT`),
`--quiet` (`IG_QUIET`), `--no-input`, and `--dry-run` on mutating ones.

`send` and `recv` are the one part of this that is not default-deny, and they do
not touch the daemon at all: each is a foreground process with its own throwaway
identity, and the ticket is the authorization -- whoever holds it gets the file,
for as long as `ig send` runs. Use them for handing someone a file without
enrolling their machine; use a granted port for anything standing.

State lives at `$XDG_STATE_HOME/ig/key` (default `~/.local/state/ig/key`), with
pins beside it as `<key>.peers.json` and the record as `<key>.state.json`. The
key is the machine's identity: keep it and the key stays stable across
restarts, which is what lets you bake one into a workload you boot repeatedly.

### Connection behaviour

A live connection is probed end to end every 10 seconds; two unanswered probes,
or 15 seconds with no packet at all, close it and the outside dials again. A
tunnel opened on a connection that has been quiet for 3 seconds carries a probe
with it, so a client connecting to a port whose peer just vanished fails in
about 5 seconds rather than hanging. Dial attempts are bounded at 8 seconds
and back off from 1 to 6 seconds; a peer that accepts the handshake and hangs
up at once (a used invite, a port collision) counts as a failure and backs off
the same way. A change in the machine's own addresses (waking up, a new
network) resets the backoff and retries at once. A daemon stopped by its
supervisor closes its connections first, so `ig restart` on one side shows as
a second or two of `offline` on the other, not twenty. The daemon keeps its
UDP port across restarts (`<key>.port`) and remembers the addresses an invite
carried, so two machines on a LAN with no route to the public lookup service
still find each other again after either restarts.

Known limit: on a path with random packet loss (bad Wi-Fi, congested LTE) a
tunnel can be far slower than plain TCP on the same path, and erratically so.
That is QUIC's loss recovery in the transport ig rides on, not the tunnel;
`ig status` shows `lost N` beside the path when this is what is happening.
