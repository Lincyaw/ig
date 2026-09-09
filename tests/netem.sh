#!/usr/bin/env bash
# The extreme-conditions run: two daemons in a private network namespace,
# with tc netem on the path between them. Needs no root and no network --
# `unshare -Urn` gives an unprivileged user its own loopback to break -- but
# it does need `tc`, `iperf3`, `curl`, `nc`, `python3` and a built binary.
#
#   cargo build && tests/netem.sh
#
# Not part of `cargo test`: it takes about four minutes and its numbers are
# for a person to read, not a threshold to fail on. Run it after touching the
# connection loop in peer.rs, the transport config in daemon.rs, or tunnel.rs,
# and compare against the last run. What it has caught so far: two daemons
# deadlocking on simultaneous probes, a 100-stream cap that killed a busy
# port, a reconnect storm against a used invite, and a restart that forgot
# every address it had.
set -u

if [ -z "${IG_NETEM_INSIDE:-}" ]; then
  exec env IG_NETEM_INSIDE=1 unshare -Urn bash "$0" "$@"
fi

HERE=$(cd "$(dirname "$0")/.." && pwd)
IG=${IG_BIN:-$HERE/target/debug/ig}
W=$(mktemp -d)
IN="$IG --socket $W/in.sock"
OUT="$IG --socket $W/out.sock"
NAME=$(hostname -s)
trap 'pkill -P $$ >/dev/null 2>&1; rm -rf "$W"' EXIT

now() { date +%s.%N; }
since() { echo "$(now) - $1" | bc; }
# UDP (QUIC) goes through band 1 where netem sits; TCP stays clean in band 0,
# so the local halves of a tunnel are not what is being measured.
netup() {
  ip link set lo up
  ip link add dummy0 type dummy; ip addr add 10.9.0.1/24 dev dummy0; ip link set dummy0 up
  tc qdisc add dev lo root handle 1: prio bands 2 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
  tc filter add dev lo parent 1: protocol ip prio 1 u32 match ip protocol 17 0xff flowid 1:2
  tc qdisc add dev lo parent 1:2 handle 10: netem limit 100000
}
netem() { tc qdisc change dev lo parent 1:2 handle 10: netem limit 100000 "$@"; }
netclear() { netem; }
start_in() { (RUST_LOG=info $IG daemon --socket $W/in.sock --key $W/in/key >> $W/in.log 2>&1 &); }
start_out() { (RUST_LOG=info $IG daemon --socket $W/out.sock --key $W/out/key >> $W/out.log 2>&1 &); }
pid_in() { pgrep -f "^$IG daemon --socket $W/in.sock"; }
pid_out() { pgrep -f "^$IG daemon --socket $W/out.sock"; }
wait_sock() { for _ in $(seq 1 100); do [ -S "$1" ] && return; sleep 0.05; done; }
online() { $1 status --format json 2>/dev/null | grep -q '"online": true'; }
wait_online() { local t0; t0=$(now); for _ in $(seq 1 $((${2:-60}*10))); do if online "$1"; then since "$t0"; return; fi; sleep 0.1; done; echo TIMEOUT; }
wait_offline() { local t0; t0=$(now); for _ in $(seq 1 $((${2:-60}*10))); do if ! online "$1"; then since "$t0"; return; fi; sleep 0.1; done; echo TIMEOUT; }
peerline() { $1 status | sed -n '/^peers/,/^served/p' | sed '1d;$d'; }
reconnects() { grep -c "reconnected to" $W/out.log; }
tunnels() { $1 status --format json | grep -o '"tunnels": [0-9]*' | head -1 | grep -o '[0-9]*$'; }
# A finished iperf can leave its tunnel draining buffered data for a while on
# a slow path, and iperf3's server takes one test at a time.
drain() { for _ in $(seq 1 300); do [ "$(tunnels "$OUT")" = 0 ] && return; sleep 0.2; done; }
tp() { iperf3 -c 127.0.0.1 -p 15201 -t "${1:-5}" 2>&1 | grep receiver | awk '{printf "%s %s", $7, $8}'; }
curl_code() { curl -s -o /dev/null -m "${1:-20}" -w '%{http_code}/%{time_total}s' http://127.0.0.1:18080/; }
# How many times `online` changed while watching for $1 seconds; 0 is the answer.
flips() { local secs=$1 last="" n=0 t0; t0=$(now); while (( $(echo "$(now) - $t0 < $secs" | bc) )); do local st; st=$($OUT status --format json | grep -o '"online": [a-z]*' | head -1); [ -n "$last" ] && [ "$st" != "$last" ] && n=$((n+1)); last=$st; sleep 0.5; done; echo $n; }
row() { printf "  %-46s %s\n" "$1" "$2"; }

# A backend that accepts a few hundred connections at once. python's
# http.server has a listen backlog of five and drops the rest, which looks
# exactly like the tunnel dropping them.
cat > "$W/httpd.py" <<'EOF'
import asyncio, sys
async def handle(r, w):
    try:
        await r.readuntil(b"\r\n\r\n")
        w.write(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi"); await w.drain()
    except Exception: pass
    finally: w.close()
async def main():
    s = await asyncio.start_server(handle, "127.0.0.1", int(sys.argv[1]), backlog=4096)
    async with s: await s.serve_forever()
asyncio.run(main())
EOF

mkdir -p "$W/in" "$W/out"
netup
(python3 "$W/httpd.py" 18081 >/dev/null 2>&1 &)
(iperf3 -s -p 5201 -B 127.0.0.1 >/dev/null 2>&1 &)
T0=$(now)
start_in; start_out; wait_sock "$W/in.sock"; wait_sock "$W/out.sock"; sleep 0.5
INV=$($IN -q invite --label laptop --port 18080,15201)
$OUT -q join "$INV"
wait_online "$OUT" 30 >/dev/null
$IN -q serve 18080 --upstream 127.0.0.1:18081
$IN -q serve 15201 --upstream 127.0.0.1:5201
sleep 0.5
echo "setup, join to online: $(since "$T0")s"
echo
echo "scenario                                       result"
row "baseline: ping, curl, iperf" "$($OUT ping "$NAME" -c 1 | grep -o 'in [0-9.]*ms'), curl $(curl_code), iperf $(tp)"

netem delay 150ms rate 100mbit; R0=$(reconnects); f=$(flips 15)
row "A 150ms 100Mbit, 15s" "flips $f, reconnects $(( $(reconnects)-R0 )), iperf $(tp)"
drain; netem delay 150ms loss 3% rate 100mbit; R0=$(reconnects); f=$(flips 15)
row "A' 150ms 3% loss (QUIC does badly here)" "flips $f, reconnects $(( $(reconnects)-R0 )), iperf $(tp)"
netem loss 30%; R0=$(reconnects); f=$(flips 15)
row "B 30% loss, 15s" "flips $f, reconnects $(( $(reconnects)-R0 )), curl $(curl_code 30)"
netclear; drain; sleep 5   # let the congestion window recover from A'
netem delay 100ms rate 300mbit; R0=$(reconnects); (iperf3 -c 127.0.0.1 -p 15201 -t 12 > "$W/ip.txt" 2>&1 &); f=$(flips 13)
row "C 100ms 300Mbit saturated 12s" "flips $f, reconnects $(( $(reconnects)-R0 )), $(grep receiver "$W/ip.txt" | awk '{print $7,$8}')"
netclear; R0=$(reconnects); netem loss 100%; sleep 8; netclear; sleep 2
row "D 8s blackout (under the idle timeout)" "reconnects $(( $(reconnects)-R0 )), curl $(curl_code)"
netem loss 100%; off=$(wait_offline "$OUT" 60); sleep 20; netclear; on=$(wait_online "$OUT" 60)
row "E 40s blackout" "offline after ${off}s, back ${on}s after restore"
R0=$(reconnects); for _ in $(seq 1 6); do netem loss 100%; sleep 4; netclear; sleep 4; done
row "F flapping 6x(4s off/4s on)" "reconnects $(( $(reconnects)-R0 )), online $(wait_online "$OUT" 20)s, curl $(curl_code)"
T1=$(now); c=$(seq 1 400 | xargs -P 400 -I{} curl -s -o /dev/null -m 20 -w "%{http_code}\n" http://127.0.0.1:18080/ | grep -c 200)
row "G 400 parallel curls" "$c/400 ok in $(since "$T1")s, tunnels left $(tunnels "$OUT")"
R0=$(reconnects); for _ in $(seq 1 300); do (sleep 14 | nc 127.0.0.1 18080 >/dev/null 2>&1 &); done; sleep 3; t=$(tunnels "$OUT"); sleep 12
row "H 300 idle tunnels for 14s" "tunnels $t, reconnects $(( $(reconnects)-R0 )), ping $($OUT ping "$NAME" -c 1 | grep -o 'in [0-9.]*ms')"
kill -9 "$(pid_out)"; off=$(wait_offline "$IN" 40); start_out; on=$(wait_online "$IN" 40)
row "I SIGKILL outside, restart" "inside offline after ${off}s, back ${on}s after restart, curl $(sleep 1; curl_code)"
kill -9 "$(pid_in)" "$(pid_out)"; sleep 0.5; start_in; start_out; on=$(wait_online "$OUT" 40)
row "J both SIGKILL, restart together" "back ${on}s, curl $(sleep 1; curl_code)"
kill -TERM "$(pid_in)"; off=$(wait_offline "$OUT" 40); while pid_in >/dev/null; do sleep 0.05; done; start_in; on=$(wait_online "$OUT" 40)
row "P graceful restart of inside" "outside offline after ${off}s, back ${on}s"
mkdir -p "$W/x"; (RUST_LOG=info $IG daemon --socket "$W/x.sock" --key "$W/x/key" > "$W/x.log" 2>&1 &); wait_sock "$W/x.sock"
X="$IG --socket $W/x.sock"; $X -q join "$INV"; sleep 20
row "K reused invite, 20s" "refusals $(grep -c 'refused unauthorized' "$W/in.log") (expect ~6), joiner: $(peerline "$X" | tail -1 | xargs)"
INV2=$($IN -q invite --label third); $X -q join "$INV2"; wait_online "$X" 20 >/dev/null
$OUT -q serve 17777 --to "$($IN id)"; sleep 1; $X -q serve 17777 --to "$($IN id)"; sleep 2
row "L two peers announce one port to the inside" "bindings $($IN status --format json | grep -c '"local": 17777') (expect 1), $(grep -c 'port collision' "$W/in.log") collision(s) logged"
for _ in $(seq 1 50); do (sleep 30 | nc 127.0.0.1 18080 >/dev/null 2>&1 &); done; sleep 2; $OUT -q peer rm "$($IN id)"
gone=no; for _ in $(seq 1 30); do nc -z 127.0.0.1 18080 2>/dev/null || { gone=yes; break; }; sleep 0.1; done
row "N peer rm with 50 open tunnels" "listener gone $gone, inside tunnels $(tunnels "$IN")"
INV3=$($IN -q invite --label again --port 18080); $OUT -q join "$INV3"; on=$(wait_online "$OUT" 20)
code=000; for _ in $(seq 1 30); do code=$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://127.0.0.1:18080/); [ "$code" = 200 ] && break; sleep 0.2; done
row "O re-join after rm" "online ${on}s, curl $code"
echo
echo "WARN/ERROR lines not explained by the scenarios:"
grep -h "WARN\|ERROR" "$W"/*.log | grep -v "pkarr\|dns\|reportgen\|Address Lookup\|did not answer\|disconnected\|reconnect to\|refused\|rejected\|binding port\|hung up\|cannot bind\|nothing to grant\|failed closing path\|failed to send enroll token" | cut -c1-150 | sort | uniq -c | sort -rn | head -5
