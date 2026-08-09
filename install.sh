#!/bin/sh
# Install ig.
#
#   curl -fsSL https://raw.githubusercontent.com/Lincyaw/ig/main/install.sh | sh
#
# Reads three variables, all optional:
#
#   IG_VERSION       a tag like v0.6.0, or "latest" (the default)
#   IG_INSTALL_DIR   where to put the binary (default ~/.local/bin)
#   IG_NO_VERIFY     set to any value to skip the checksum. Don't.
#
# POSIX sh on purpose: piping into `sh` on Debian and Ubuntu means dash, which
# has no arrays, no `pipefail`, and no `local` worth relying on. Nothing below
# needs them.
#
# `set -e` and nothing else -- with no pipefail available, every download is
# checked by hand rather than trusted to a pipeline's exit status.
set -eu

REPO=Lincyaw/ig
VERSION="${IG_VERSION:-latest}"
INSTALL_DIR="${IG_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*" >&2; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
# Which binary
# ---------------------------------------------------------------------------

os=$(uname -s)
arch=$(uname -m)

case "$os $arch" in
  'Linux x86_64')          asset=ig-x86_64-unknown-linux-gnu ;;
  'Darwin arm64')          asset=ig-aarch64-apple-darwin ;;
  'Darwin x86_64')         asset=ig-x86_64-apple-darwin ;;
  # Named rather than lumped in with the unknown, because these are the two
  # people actually arrive with and each has its own answer.
  'Linux aarch64' | 'Linux arm64')
    die "no aarch64 Linux build is published yet (a Pi, Graviton, Ampere, or an
     ARM VM). Build it instead:

       cargo install --git https://github.com/$REPO

     or ask for the target at https://github.com/$REPO/issues" ;;
  MINGW* | MSYS* | CYGWIN* | 'Windows_NT '*)
    die "ig is Unix only: the control socket is an AF_UNIX socket, unix sockets
     are one of the backend kinds, and SIGPIPE is handled through libc. WSL
     works." ;;
  *)
    die "no published binary for '$os $arch'. Try: cargo install --git https://github.com/$REPO" ;;
esac

# ---------------------------------------------------------------------------
# How to fetch
# ---------------------------------------------------------------------------

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -qO "$2" "$1"; }
else
  die "needs curl or wget"
fi

if [ "$VERSION" = latest ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$VERSION"
fi

# ---------------------------------------------------------------------------
# Fetch, check, install
# ---------------------------------------------------------------------------

tmp=$(mktemp -d "${TMPDIR:-/tmp}/ig-install.XXXXXX") || die "cannot make a temp directory"
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

say "downloading $asset ($VERSION)"
fetch "$base/$asset" "$tmp/$asset" ||
  die "could not download $base/$asset -- is $VERSION a released tag?"

if [ -n "${IG_NO_VERIFY:-}" ]; then
  say "skipping the checksum because IG_NO_VERIFY is set"
else
  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "could not download SHA256SUMS"

  # Hash it and compare the two strings, rather than lean on `-c`. That flag
  # differs where it matters: GNU wants --ignore-missing to skip the other
  # platforms' assets, busybox may not have that flag at all, and macOS `shasum`
  # reports FAILED for every line it cannot find. Hashing one file and comparing
  # needs nothing but the basic form, which all three have.
  if command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
  elif command -v shasum >/dev/null 2>&1; then
    got=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)
  else
    die "no sha256sum or shasum to check the download with. Set IG_NO_VERIFY=1 to
     install anyway, having decided that is fine."
  fi

  # Anchored on the name so one asset's line cannot be read as another's.
  want=$(grep " $asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)

  # An empty `want` means SHA256SUMS said nothing about this file, which is a
  # failure and not a pass: it is the shape a check silently skipped takes.
  [ -n "$want" ] || die "SHA256SUMS does not cover $asset, so nothing was verified."
  [ "$want" = "$got" ] || die "$asset failed its checksum.
     expected $want
     got      $got
     Do not run it."
  say "checksum ok"
fi

mkdir -p "$INSTALL_DIR" || die "cannot create $INSTALL_DIR"
# install(1) is not everywhere (busybox has it, some minimal images do not).
if command -v install >/dev/null 2>&1; then
  install -m 755 "$tmp/$asset" "$INSTALL_DIR/ig" || die "cannot write $INSTALL_DIR/ig"
else
  cp "$tmp/$asset" "$INSTALL_DIR/ig" && chmod 755 "$INSTALL_DIR/ig" ||
    die "cannot write $INSTALL_DIR/ig"
fi

installed=$("$INSTALL_DIR/ig" --version 2>/dev/null) ||
  die "$INSTALL_DIR/ig will not run. Wrong architecture for this machine?"

say "installed $installed to $INSTALL_DIR/ig"

# Being on PATH is the difference between installed and usable, and a script
# cannot fix the calling shell's PATH -- so say it rather than leave someone
# typing `ig` and getting nothing.
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) say ""
     say "$INSTALL_DIR is not on your PATH. Add it:"
     say ""
     say "  export PATH=\"\$PATH:$INSTALL_DIR\""
     ;;
esac

say ""
say "  ig send <file>     hand someone a file, no setup"
say "  ig --help          everything else"
