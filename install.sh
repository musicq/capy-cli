#!/bin/sh
# Install capy:
#   curl -fsSL https://github.com/musicq/capy-cli/releases/latest/download/install.sh | sh
#
# Downloads the release archive for this machine, checks its SHA-256, and runs
# `capy update --install-self`, which puts it in ~/.capy/versions/<version>/capy, points ~/.capy/current at
# it and links ~/.local/bin/capy. The layout logic lives in capy itself (src/update/install.rs).
#
#   CAPY_VERSION=0.4.0   install that version instead of the latest
#   CAPY_HOME=DIR        install under DIR instead of ~/.capy
#   CAPY_INSTALL_URL     release base URL (mirrors, tests); default https://github.com/musicq/capy-cli/releases
set -eu

base_url="${CAPY_INSTALL_URL:-https://github.com/musicq/capy-cli/releases}"
fail() { echo "capy install: $*" >&2; exit 1; }

os=$(uname -s)
arch=$(uname -m)
# A shell running under Rosetta reports x86_64; the native build is the right one
if [ "$os" = Darwin ] && [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
  arch=arm64
fi
case "$os-$arch" in
  Darwin-arm64 | Darwin-aarch64) target=aarch64-apple-darwin ;;
  Darwin-x86_64) target=x86_64-apple-darwin ;;
  Linux-x86_64 | Linux-amd64) target=x86_64-unknown-linux-musl ;;
  Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
  *) fail "no capy release for $os $arch" ;;
esac

if [ -n "${CAPY_VERSION:-}" ]; then
  from="$base_url/download/v${CAPY_VERSION#v}"
else
  from="$base_url/latest/download"
fi
archive="capy-cli-$target.tar.gz"

fetch() { # URL FILE
  case "$1" in https://*) tls="--proto =https --tlsv1.2" ;; *) tls="" ;; esac
  if command -v curl >/dev/null 2>&1; then
    # shellcheck disable=SC2086
    curl -fsSL $tls -o "$2" "$1" || fail "couldn't download $1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1" || fail "couldn't download $1"
  else
    fail "needs curl or wget"
  fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

echo "Downloading ${archive}..."
fetch "$from/$archive" "$tmp/$archive"
fetch "$from/$archive.sha256" "$tmp/$archive.sha256"

expected=$(cut -d ' ' -f 1 <"$tmp/$archive.sha256")
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$tmp/$archive" | cut -d ' ' -f 1)
else
  actual=$(shasum -a 256 "$tmp/$archive" | cut -d ' ' -f 1)
fi
[ "$expected" = "$actual" ] || fail "checksum mismatch for $archive"

tar -xzf "$tmp/$archive" -C "$tmp"
[ -x "$tmp/capy-cli-$target/capy" ] || fail "the archive has no capy executable"
"$tmp/capy-cli-$target/capy" update --install-self
