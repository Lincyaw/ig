# Tests

```sh
cargo test
```

That is all of it. `src/*.rs` carry unit tests for the pieces -- the record's
rules, route matching, grants, backend parsing, the version comparison, the
tunnel's copy loop over an in-memory pipe. `cli.rs` drives the built binary
against a real daemon for the things a unit cannot reach: the control socket,
the exit codes, stream discipline, and what survives a restart.

Nothing needs the network, a second machine, or a fixed port, so it all runs in
CI on every push. It takes about three seconds.

## What is deliberately not covered

No byte passes through a tunnel here. Routing, prefix stripping, Host rewriting,
keep-alive, raw tcp and unix forwarding, and the cross-peer port collision are
exercised only as their own units, plus by hand.

This replaced a shell script that did cover them, with two daemons over a real
iroh connection. It was not in CI and could not be: it needed outbound network
for discovery, and the first dial retried for up to a minute while a pkarr record
propagated. So it ran when someone remembered, which was seldom -- and four of
its assertions turned out to have been passing vacuously, three of them spelled
`check <name> "" "$(... | grep x)"` where every string contains the empty string,
and one piping 47KB into a 64KB buffer to prove a closed reader is handled.

The trade was made knowingly: coverage that runs on every push, for coverage of
the data plane that ran approximately never. If you touch `service.rs` routing
or `tunnel.rs`, exercise it by hand against two daemons before shipping -- and
prefer a test in `tunnel.rs` over one in `cli.rs`, since both sides of the copy
loop are generic precisely so an in-memory pipe can stand in for QUIC.
