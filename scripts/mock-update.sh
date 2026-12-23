#!/bin/sh
# Try the whole update on this machine: install an old capy from a local "GitHub Releases", publish a newer one,
# and open the old one so you can click its update label (or type /update).
#
#   scripts/mock-update.sh             0.1.0 → 0.2.0, with a scripted model that answers slowly (needs no key)
#   scripts/mock-update.sh 0.1.0 0.3.0 other versions
#   MOCK_REAL_MODEL=1 scripts/mock-update.sh   use your real model; its key must be in the environment
#   MOCK_PREPARE_ONLY=1 …              don't open the TUI; print how to, and serve until Ctrl+C
#
# Real: install.sh, the download, signature and hash checks, the install layout, /update, the daemon's switch.
# Mocked: the server (127.0.0.1), the signing key (made here, trusted only by the binaries built here), and the
# archives for other platforms (copies of this one). GitHub's workflow and its key are not covered: docs/release.md.
#
# Everything is in target/mock-update, with its own HOME: your ~/.capy and ~/.local/bin/capy are not touched.
set -eu
cd "$(dirname "$0")/.."

old=${1:-0.1.0}
new=${2:-0.2.0}
mkdir -p target/mock-update
mock="$(cd target/mock-update && pwd)"
src="$mock/src"
home="$mock/home"
site="$mock/site"
capy="$home/.local/bin/capy"
command -v python3 >/dev/null || { echo "mock-update: needs python3" >&2; exit 1; }
unset CAPY_HOME CAPY_NO_UPDATE CAPY_VERSION CI 2>/dev/null || true

# The working tree, except for the key it trusts. cp -p keeps times, so cargo rebuilds only what changed
echo "== Building capy $old and $new (the first time takes a few minutes)"
rm -rf "$src"
mkdir -p "$src"
git ls-files --cached --others --exclude-standard | while IFS= read -r f; do
    [ -f "$f" ] || continue
    mkdir -p "$src/$(dirname "$f")"
    cp -p "$f" "$src/$f"
done
# One target directory and profile for everything, so the dependencies are compiled once
build() { cargo build --quiet --locked --release --manifest-path "$src/Cargo.toml" --target-dir "$mock/build" "$@"; }
tool() { "$mock/build/release/examples/release_manifest" "$@"; }
if [ ! -f "$mock/key/capy-release.pub" ]; then
    build --example release_manifest
    MINISIGN_PASSWORD=mock tool keygen "$mock/key" >/dev/null
fi
cp -p "$mock/key/capy-release.pub" "$src/src/update/release.pub"
build --example release_manifest # again: it has the trusted key compiled in

# The version is compiled in too. Keep each binary until the source changes
source=$(cd "$src" && find . -type f | LC_ALL=C sort | tr '\n' '\0' | xargs -0 cksum | cksum)
for version in "$old" "$new"; do
    bin="$mock/bin/$version"
    [ -x "$bin/capy" ] && [ "$(cat "$bin/source" 2>/dev/null)" = "$source" ] && continue
    CAPY_VERSION_OVERRIDE=$version build --bin capy
    rm -rf "$bin"
    mkdir -p "$bin"
    cp "$mock/build/release/capy" "$bin/capy"
    echo "$source" >"$bin/source"
done

# A free port, then the same files at the same paths as GitHub Releases
port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
url="http://127.0.0.1:$port/releases"
rm -rf "$site"
publish() { # VERSION
    dir="$site/releases/download/v$1"
    mkdir -p "$dir" "$site/releases/latest"
    rm -rf "$mock/pack"
    packing=
    for target in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
        mkdir -p "$mock/pack/capy-cli-$target"
        cp "$mock/bin/$1/capy" "$mock/pack/capy-cli-$target/capy"
        archive="capy-cli-$target.tar.gz"
        (
            tar -czf "$dir/$archive" -C "$mock/pack" "capy-cli-$target"
            cd "$dir"
            { sha256sum "$archive" 2>/dev/null || shasum -a 256 "$archive"; } >"$archive.sha256"
        ) &
        packing="$packing $!"
    done
    for job in $packing; do wait "$job"; done
    rm -rf "$mock/pack"
    tool build --tag "v$1" --artifacts "$dir" --out "$dir/latest.json" --base-url "$url" >/dev/null
    MINISIGN_SECRET_KEY="$(cat "$mock/key/capy-release.key")" MINISIGN_PASSWORD=mock \
        tool sign "$dir/latest.json" >/dev/null
    cp install.sh "$dir/"
    rm -rf "$site/releases/latest/download"
    cp -R "$dir" "$site/releases/latest/download"
}

server=
finish() {
    # The mock threads' background processes would otherwise stay for 10 minutes
    if [ -x "$capy" ]; then
        for id in $(HOME="$home" "$capy" threads --all --json 2>/dev/null | sed -n 's/.*"id": "\(.*\)".*/\1/p'); do
            HOME="$home" "$capy" threads stop "$id" >/dev/null 2>&1 || true
        done
    fi
    [ -z "$server" ] || kill "$server" 2>/dev/null || true
}
trap finish EXIT
trap 'exit 130' INT TERM

finish # what an interrupted run left
rm -rf "$home"
mkdir -p "$home" "$mock/workspace"

echo "== Publishing $old and installing it with install.sh"
publish "$old"
python3 -m http.server "$port" --bind 127.0.0.1 --directory "$site" >"$mock/server.log" 2>&1 &
server=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    curl -fs -o /dev/null "$url/latest/download/latest.json" && break
    sleep 0.3
done
curl -fsSL "$url/latest/download/install.sh" | HOME="$home" CAPY_INSTALL_URL="$url" sh

echo "== Publishing $new"
publish "$new"

export HOME="$home" CAPY_UPDATE_URL="$url"
if [ -z "${MOCK_REAL_MODEL:-}" ]; then
    # Every answer takes about 20 seconds: time to update while it runs
    python3 - "$mock/model.jsonl" <<'PY'
import json, sys
events = [{"text": "Counting slowly, so you can update while I run:\n\n"}]
for n in range(1, 21):
    events += [{"pause_ms": 1000}, {"text": f"{n} "}]
events.append({"text": "\n\nDone, nothing was interrupted."})
with open(sys.argv[1], "w") as f:
    for _ in range(50):
        f.write(json.dumps({"events": events}) + "\n")
PY
    export CAPY_TEST_LLM_SCRIPT="$mock/model.jsonl"
fi

cd "$mock/workspace"
if [ -n "${MOCK_PREPARE_ONLY:-}" ]; then
    echo "== Ready. In another terminal:"
    # That terminal may have a CAPY_HOME of its own, which would win over HOME
    echo "cd '$mock/workspace' && env -u CAPY_HOME -u CAPY_NO_UPDATE -u CI HOME='$home' CAPY_UPDATE_URL='$url' ${CAPY_TEST_LLM_SCRIPT:+CAPY_TEST_LLM_SCRIPT='$CAPY_TEST_LLM_SCRIPT' }'$capy'"
    wait "$server"
else
    "$capy" || true
    echo "== Afterwards"
    "$capy" update --status
fi
