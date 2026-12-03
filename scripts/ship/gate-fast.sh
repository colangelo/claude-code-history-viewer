#!/opt/homebrew/bin/bash
# FAST PATH gate (house rule small-change-to-prod-in-10-minutes): fmt + the tests that cover the change. Clippy and the
# full suite run AFTER the deploy (postdeploy-full.sh). Warm and incremental: no m4m-heavy slot (manager-lab ok, 2026-12-03).
# usage: gate-fast.sh <version> <crate> <test-filter> [<integration-test-target>]
set -u
here=$(cd "$(dirname "$0")" && pwd)
ver=${1:?version}; crate=${2:?crate}; filter=${3:?filter}; target=${4:-}
cd "${CCHV_REPO:-/Users/ac/dev/worktrees/claude-code-history-viewer/clone-0443}" || exit 1
export CARGO_TARGET_DIR=/Users/ac/_sync/dev/claude-code-history-viewer/target SQLX_OFFLINE=true TEST_DATABASE_URL='postgres://ac@localhost:5432/cchv_journal_health_gpt_20261106'
t0=$(date +%s)
ok=true
cargo fmt --all -- --check || ok=false
if [ "$ok" = true ]; then
  if [ -n "$target" ]; then nice -n 15 env CARGO_BUILD_JOBS=4 cargo test -p "$crate" --test "$target" "$filter" -- --test-threads=1
  else nice -n 15 env CARGO_BUILD_JOBS=4 cargo test -p "$crate" --lib "$filter" -- --test-threads=1; fi || ok=false
fi
"$here/delivery-emit.sh" "$ver" test "$t0" "$(date +%s)" "$ok" "$crate $filter"
[ "$ok" = true ] && echo "FAST-GATE PASS $(( $(date +%s)-t0 ))s" || { echo "FAST-GATE FAIL"; exit 1; }
