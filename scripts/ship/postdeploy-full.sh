#!/opt/homebrew/bin/bash
# After a fast-path deploy: the full gate. Red -> bell infra that the hub is being rolled back.
# usage: postdeploy-full.sh <version>
here=$(cd "$(dirname "$0")" && pwd)
ver=${1:?version}; t0=$(date +%s)
m4m-heavy --repo cchv -- nice -n 15 /Users/ac/.config/cchv/work/gate-0443.sh > /tmp/postdeploy-full-$ver.log 2>&1
if grep -q "GATE PASS" /tmp/postdeploy-full-$ver.log; then ok=true; else ok=false; fi
"$here/delivery-emit.sh" "$ver" x-postdeploy-suite "$t0" "$(date +%s)" "$ok" "full gate"
if [ "$ok" = true ]; then
  agent-bell send --to infra --queue "cchv: post-deploy full gate for cchv-v$ver GREEN. Nothing to do."
else
  agent-bell send --to infra --wake --urgent "cchv: post-deploy full gate for cchv-v$ver is RED ($(grep 'GATE FAIL' /tmp/postdeploy-full-$ver.log | head -1)). I roll the hub back to the preswap backup myself; infra fallback if I cannot."
fi
