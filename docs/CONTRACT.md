# CLI contract

What a program driving `ig` can rely on. Everything here is versioned with the
crate: additions are minor, removals and changed meanings are major.

Run `ig --dump-schema` for the machine-readable form of the command tree. It is
generated from the parser itself, so it cannot drift from what `ig` accepts.
Diffing it between releases is the cheapest way to catch a breaking change.

## Streams

- **stdout carries results only.** Values (`ig id`, `ig invite`, `ig peer
  token`), listings (`ig status`, `ig peer ls`, `ig serve` with no port), and
  measurements (`ig ping`, `ig netcheck`). `ig exec` streams the remote
  command's own stdout here, byte for byte and unbuffered, and its stderr to
  stderr -- the two stay separate.
- **stderr carries everything else.** Status summaries, warnings, errors, and
  the daemon's logs.
- A command whose result is an *action* rather than a value writes **nothing** to
  stdout in text mode. `ig serve 8080 >/dev/null` produces no output on
  stdout to discard.
- `ig <cmd> 2>/dev/null` never removes a result; `ig <cmd> >/dev/null` never
  removes an error.
- Colour is emitted only when stderr is a terminal. Piping the daemon's logs to
  a file yields plain text.
- A reader that closes stdout early (`ig completion bash | head -1`) ends the
  process on `SIGPIPE`, as any other Unix tool would: exit `141`, nothing on
  stderr. It is not an application error, and does not use the table below.

## Exit codes

| Code | Meaning | Typical cause |
|------|---------|---------------|
| 0 | Success | Includes a successful `--dry-run` |
| 1 | Internal error | A bug, or an unclassified failure |
| 2 | Invalid arguments or request | Bad flag, malformed peer key, invalid route table, a `--socket` path that cannot hold a socket |
| 3 | Not found | Unknown peer, unknown ticket |
| 4 | Denied | Refused on authorization grounds |
| 5 | Conflict | Control socket already in use, two services claiming one port |
| 7 | Unavailable | No daemon listening on `--socket`; the peer `ping` or `exec` names is offline; GitHub unreachable for `update`; no `systemctl`/`launchctl` for `up` |

Codes 0-9 keep these meanings. Anything specific to a future subcommand will be
allocated at 10 or above.

The daemon classifies each failure once and the client maps it; callers never
need to match on the message text. Messages are for humans and may be reworded
in a patch release.

`ig exec` is the one exception, by design: it passes the *remote command's* exit
status through as its own (0-255, or 128+signal when a signal killed it), the
way `ssh host cmd` does, so a caller can branch on what the command returned.
The table above still governs failures to set up the call -- no daemon (7), no
such peer (3), the peer offline (7), exec not granted to you there (4) -- and
those always print `error:` to stderr before any command output, which is how a
caller tells an `ig`-level 4 from a command that itself exited 4.

## Output formats

`--format text` (default) is for a person. `--format json` is the parsing
contract. `IG_FORMAT=json` sets it for a whole session.

| Command | `--format json` on stdout |
|---------|---------------------------|
| `id` | `{"id": "<64 hex>"}` |
| `invite --label L` | `{"invite": "igi<base32>"}` |
| `peer token --label L` | `{"token": "<hex>"}` |
| `status` | `{"id", "relay", "addrs", "service", "peers", "served", "grants", "bindings", "remaps"}` |
| `peer ls` | `{"peers": [...]}` |
| `serve` (no port) | `{"served": [...], "grants": [...]}` |
| `ping <peer>` | one `{"key", "label", "path", "rtt_ms"}` per probe |
| `netcheck` | `{"relay", "addrs", "reported", "udp_v4", "udp_v6", "global_v4", "global_v6", "mapping_varies_by_dest", "captive_portal", "relay_latency_ms"}` |
| `update` | the action shape, plus `"current"`, `"latest"`, `"upgraded"` |
| `send` | the action shape, plus `"ticket"`, `"name"`, `"len"`, `"hash"` |
| `recv` | the action shape, plus `"path"` |
| any action | `{"ok": true, "dry_run": <bool>, "detail": "<summary>"}` |
| any failure | `{"ok": false, "error": {"kind": "...", "message": "..."}}` |

Object shapes:

```jsonc
// status.relay  -- the relay this daemon is homed on, or null before it has one
// status.addrs  -- the direct addresses it advertises
// status.service -- the supervisor's view, or null where there is none:
{"supervisor": "systemd (user)", "unit": "<path>", "installed": true, "running": true}

// peers[]
{"key": "<64 hex>", "label": "vm" | null, "online": true,
 "dial": true,                       // we dial it; false means we wait for it
 "path": "direct 1.2.3.4:5" | "relay https://..." | null,   // a summary, not a parsing target
 "rtt_ms": 12.4 | null,              // last application-level probe
 "tx_bytes": 0, "rx_bytes": 0,       // this connection, at the transport
 "tunnels": 0,                       // open right now, both directions
 "last_seen_secs": 3 | null,         // since the peer last answered anything
 "connected_secs": 120 | null,
 "last_error": "dial failed: ..." | null,   // human-facing
 "they_expose": [3001],
 "exec": "bash -c" | null}           // what we let it run; a summary, not a parsing target

// served[]  -- backend is a human summary, not a parsing target;
//              use the exit code and `ok` for control flow.
//              e.g. "tcp db.internal:5432", "unix /run/docker.sock"
{"port": 5432, "backend": "tcp db.internal:5432"}

// grants[]   -- one row per (port, grantee)
{"port": 5432, "to": "<64 hex>"}

// bindings[] -- one row per port a peer offers: `local` is the live listener,
//               null when the bind failed and `error` says why
{"port": 5432, "local": 5433 | null, "peer": "<64 hex>", "error": null | "..."}

// remaps[]   -- rules set by `bind`, listed whether or not a peer is
//               currently offering the port, so a bind can be confirmed
{"port": 5432, "local": 5433}

// netcheck.relay_latency_ms -- [url, milliseconds], best first
```

`error.kind` is one of `invalid`, `not_found`, `conflict`, `denied`,
`unavailable`, `internal`, and maps onto the exit code table above.

## Non-interactive execution

No command prompts or reads stdin, in any mode. Everything an operation needs is
expressible as a flag, so a single call always completes it. `--no-input` is
accepted so a script can assert this, and is reserved against any future prompt.

`ig exec` is the exception, and not a prompt: it forwards its stdin to the
remote command as data, the way `ssh host cmd` does, and closing it reaches the
command as EOF. It never prompts; a caller with nothing to send closes stdin (or
redirects from `/dev/null`).

`--dry-run` is available on every mutating command: `join`, `peer add`,
`peer rm`, `peer pin`, `serve`, `unserve`, `bind`, `exec-grant`, `exec-revoke`,
`up`, `down`, `restart`, and `update`. It validates
everything the real call would -- unparseable keys, invalid route tables,
missing grantees -- reports what would change, and changes nothing. A dry run
that would have succeeded exits 0 and sets `"dry_run": true` in JSON output.

Mutating commands are idempotent where the operation allows: serving a port
again with a new backend replaces it rather than failing, and `bind` to the same
local port is a no-op.

`invite` is the one value-producing command that changes state: each call mints
a fresh single-use token, valid five minutes, held in memory. Its grants are
applied when the token is claimed and are then recorded like any `serve`.

## Configuration precedence

CLI flag > environment variable > built-in default.

| Variable | Equivalent flag | Default |
|----------|-----------------|---------|
| `IG_SOCKET` | `--socket` | `/tmp/ig.sock` |
| `IG_FORMAT` | `--format` | `text` |
| `IG_QUIET` | `--quiet` | off |
| `RUST_LOG` | | `ig=info` (`ig=warn` under `--quiet`). Wins where it names `ig`, or sets a bare level; a directive for another crate leaves ig's own default in place |
| `GH_TOKEN`, `GITHUB_TOKEN` | | `update` only, and optional: the releases are public. Falls back to `gh auth token`. Raises the API rate limit |

The daemon's secret key lives at `$XDG_STATE_HOME/ig/key`, falling back to
`~/.local/state/ig/key`. Override with `--key`. Pins are stored beside it as
`<key>.peers.json`. The key is 0600 and a state directory created by `ig` is
0700; a directory that already exists is left alone.

Dial peers added with `join` or `peer add`, the addresses an invite carried,
grants, declared backends, and `bind` remaps are written to `<key>.state.json`
(0600, replaced atomically) and restored at startup, so what you declare over
the control socket survives a restart. Grants an invite promised are recorded
when the invited peer enrolls. The UDP port the daemon bound is kept in
`<key>.port` and reused. Declarations passed to `ig daemon` -- `-a`, `-e`, `--service`,
`--bind` -- are an overlay applied on top for that run and are *not* written
there: a `--service` file wins over a stored backend for the same port, and
dropping `-e` from a unit drops the grant.

The control socket is bound 0600: reaching it is enough to expose a port or mint
an enrollment token. `ig daemon` exits 5 rather than displacing a daemon already
listening on that path, and clears a socket left behind by one that is gone. The
claim on the path is held by `<socket>.lock` (0600), so a second daemon exits 5
even if the socket file itself has been unlinked; the kernel releases the lock
when the process ends, so a crash leaves nothing to clean up.

## Secrets

Enrollment tokens are the only secret this CLI handles, and an invite contains
one. Treat an invite like a password for five minutes: whoever presents it
first is enrolled under its label and gets its grants. It is single use and
dies with the daemon that minted it.

The bare token form is for pipelines that keep secrets in files:

```sh
ig peer token --label vm > /run/token        # minted on the operator
ig peer add <key> --enroll-file /run/token
```

`--enroll <TOKEN>` still works on `peer add` and `daemon -a`, but puts the token
in argv, where it is visible in the process table and lands in shell history.
Prefer `--enroll-file`. `ig join <invite>` puts the invite in argv too; mint a
new one if that matters.

Peer keys are public and safe on the command line.

## Connection behaviour

Not part of the parsing contract, but what a caller can expect of the tunnel:

- A live connection is probed end to end every 10 seconds. Two unanswered
  probes, or 15 seconds without any packet, close it and the dialer replaces it.
- A tunnel opened on a connection that has been quiet for 3 seconds sends a
  probe with it; if that goes unanswered within 5 seconds the connection is
  closed, and the tunnel fails with it rather than hanging.
- A dial attempt is bounded at 8 seconds, and retries back off from 1 to 6
  seconds. A connection the peer hangs up on within 10 seconds (an invite it
  will not honour, a port it will not share) counts as a failed attempt and
  sits out the backoff too. A change in this machine's own addresses --
  waking up, a new network -- resets the backoff and retries at once.
- The daemon binds the same UDP port every run (remembered in `<key>.port`)
  and records the addresses an invite carried in `<key>.state.json`, so a
  restart on either side reconnects without a lookup service in reach.
- One stream may have 8MB in flight, and a connection may carry 4096
  streams; a tunnel is one stream.
- `ig daemon` closes every connection on SIGTERM or SIGINT before exiting, so
  peers learn of a restart immediately rather than at the idle timeout.

## Stability

- Flags, subcommand names, exit codes, and the JSON shapes above are the
  contract.
- `detail` strings, `backend` strings, and error messages are human-facing and
  may change in any release. Do not parse them.
- Deprecations keep working for one minor version with a warning on stderr, then
  are removed in the next major.
