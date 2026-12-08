#!/usr/bin/env bash
# Bring up a NEW ig daemon as a parallel, reboot-persistent systemd --user
# service, WITHOUT touching an existing one. Distinct binary, socket, key, and
# unit name, so the old daemon that is currently your only way in stays exactly
# as it is. Verify the new path (and reboot with the old still armed) before
# retiring the old one.
#
# Usage:
#   IG_SRC=/path/to/new/ig ./ig-parallel-up.sh        # install that binary, then bring it up
#   ./ig-parallel-up.sh                               # use an already-installed IG_NEW_BIN
#
# Override any of these via the environment:
set -euo pipefail

NAME="${IG_NAME:-ig1}"                                   # unit/socket/key basename; must not be "ig"
NEW_BIN="${IG_NEW_BIN:-$HOME/.local/bin/${NAME}}"        # where the new ig lives
SOCK="${IG_SOCK:-/tmp/${NAME}.sock}"
KEY="${IG_KEY:-$HOME/.local/state/ig/${NAME}.key}"
PORT="${IG_PORT:-22}"                                    # the port to reach on THIS machine (22 = sshd)
LABEL="${IG_LABEL:-laptop}"                              # what the joining machine is pinned as
SRC="${IG_SRC:-}"                                        # optional: a binary to install as NEW_BIN
UNIT="$HOME/.config/systemd/user/${NAME}.service"

die() { echo "error: $*" >&2; exit 1; }

# Guardrails: never step on the stock daemon.
[ "$NAME" = "ig" ] && die "IG_NAME must not be 'ig' (that is the old unit); pick e.g. ig1"
[ "$SOCK" = "/tmp/ig.sock" ] && die "IG_SOCK collides with the default socket; pick another"
case "$KEY" in "$HOME/.local/state/ig/key") die "IG_KEY collides with the default key; pick another";; esac

# Install the new binary if a source was given.
if [ -n "$SRC" ]; then
  [ -x "$SRC" ] || die "IG_SRC=$SRC is not an executable file"
  mkdir -p "$(dirname "$NEW_BIN")"
  install -m 755 "$SRC" "$NEW_BIN"
  echo "installed $("$NEW_BIN" --version 2>/dev/null || echo new ig) at $NEW_BIN"
fi
[ -x "$NEW_BIN" ] || die "$NEW_BIN is not there; set IG_SRC=/path/to/new/ig to install it"
NEW_BIN="$(readlink -f "$NEW_BIN")"          # absolute, so the unit is unambiguous
mkdir -p "$(dirname "$KEY")"

# Write the parallel unit. A distinct name means daemon-reload/enable/restart
# here can never load, replace, or stop the old ig.service.
mkdir -p "$(dirname "$UNIT")"
cat > "$UNIT" <<UNITEOF
[Unit]
Description=ig (parallel: ${NAME})
Documentation=https://github.com/Lincyaw/ig
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=${NEW_BIN} --socket ${SOCK} daemon --key ${KEY}
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
UNITEOF
echo "wrote $UNIT"

systemctl --user daemon-reload
systemctl --user enable "${NAME}.service" >/dev/null
systemctl --user restart "${NAME}.service"     # restart = start if down, reload if up
loginctl enable-linger "$USER" >/dev/null 2>&1 || true   # survive logout / reboot

# Wait for the control socket, then mint the invite.
for _ in $(seq 1 100); do [ -S "$SOCK" ] && break; sleep 0.1; done
[ -S "$SOCK" ] || die "the new daemon did not come up; see: journalctl --user -u ${NAME}.service"

# A port with no declared backend forwards to 127.0.0.1:<port>, which for 22 is
# this machine's sshd, so the invite alone is enough. Declaring it explicitly
# would need the peer's key, which we do not have until it joins.
INVITE="$("$NEW_BIN" --socket "$SOCK" -q invite --label "$LABEL" --port "$PORT")"

echo
echo "the new daemon is up and reboot-persistent, alongside the old one:"
systemctl --user --no-pager status "${NAME}.service" | sed -n '1,3p'
echo
echo "on the machine you connect FROM, run:"
echo "    ig join $INVITE"
echo "then reach port ${PORT} on this machine at its localhost. For ssh:"
echo "    ssh -p <the local port ig prints> <user>@127.0.0.1"
echo
echo "manage this one with:  systemctl --user {status,restart,stop} ${NAME}.service"
echo "inspect it with:       ${NEW_BIN} --socket ${SOCK} status"
echo "the invite lasts five minutes; re-mint with:"
echo "    ${NEW_BIN} --socket ${SOCK} invite --label ${LABEL} --port ${PORT}"
