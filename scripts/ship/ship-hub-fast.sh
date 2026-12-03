#!/opt/homebrew/bin/bash
# FAST PATH, hub-only change: the release commit is tagged and pushed. Build the hub incrementally and stage it with its digest.
# usage: ship-hub-fast.sh <version> <sha40>
set -u
here=$(cd "$(dirname "$0")" && pwd)
ver=${1:?version}; sha=${2:?sha40}
export CARGO_TARGET_DIR=/Users/ac/_sync/dev/claude-code-history-viewer/target SQLX_OFFLINE=true
cd "${CCHV_REPO:-/Users/ac/dev/worktrees/claude-code-history-viewer/clone-0443}" || exit 1
[ "$(git rev-parse HEAD)" = "$sha" ] && [ -z "$(git status --porcelain)" ] || { echo "tree not at $sha or dirty"; exit 1; }
S=~/.config/cchv/staging/cchv-v$ver-local; mkdir -p "$S"
t0=$(date +%s); ok=true
nice -n 15 env CARGO_BUILD_JOBS=4 rustup run 1.99.0 cargo build --release -p hub --target aarch64-apple-darwin >/tmp/ship-hub-fast.log 2>&1 || ok=false
if [ "$ok" = true ]; then
  cp "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/hub" "$S/cchv-hub-$ver-aarch64-apple-darwin"
  ( cd "$S" && shasum -a 256 "cchv-hub-$ver-aarch64-apple-darwin" > "cchv-hub-$ver-aarch64-apple-darwin.sha256" && cat "cchv-hub-$ver-aarch64-apple-darwin.sha256" )
fi
"$here/delivery-emit.sh" "$ver" build "$t0" "$(date +%s)" "$ok" hub
[ "$ok" = true ] || { echo "BUILD FAIL"; tail -5 /tmp/ship-hub-fast.log; exit 1; }
echo "BUILT in $(( $(date +%s)-t0 ))s; staged at $S"
