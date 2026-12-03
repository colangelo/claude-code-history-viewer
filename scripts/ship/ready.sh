#!/opt/homebrew/bin/bash
# Mark a change ready: the commit time of its last code commit (not style/fixup/format/lint/ci-only).
# usage: ready.sh <version> <code-commit-sha>   -> /tmp/cchv-ship-<version>.ready and a step=ready marker
ver=${1:?version}; sha=${2:?code commit sha}
here=$(cd "$(dirname "$0")" && pwd)
t=$(git -C "${CCHV_REPO:-/Users/ac/dev/worktrees/claude-code-history-viewer/clone-0443}" show -s --format=%ct "$sha") || exit 1
echo "$t" > "/tmp/cchv-ship-$ver.ready"
"$here/delivery-emit.sh" "$ver" ready "$t" "$t" true "$sha"
echo "ready at $(date -u -r "$t" +%H:%M:%SZ)"
