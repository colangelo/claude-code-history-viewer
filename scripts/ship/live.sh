#!/opt/homebrew/bin/bash
# After the hub swap: probe the version and emit deploy, live and total (ready -> live).
# usage: live.sh <version> <swap-start-epoch>
here=$(cd "$(dirname "$0")" && pwd)
ver=${1:?version}; s=${2:?swap start epoch}
v=$(curl -fsS https://m4m.cat-bluegill.ts.net:8788/v1/healthz | jq -r .version)
n=$(date +%s); ok=true; [ "$v" = "$ver" ] || ok=false
"$here/delivery-emit.sh" "$ver" deploy "$s" "$n" "$ok" hub
"$here/delivery-emit.sh" "$ver" live "$n" "$n" "$ok" "$v"
r=$(cat "/tmp/cchv-ship-$ver.ready" 2>/dev/null) && "$here/delivery-emit.sh" "$ver" total "$r" "$n" "$ok" "ready to live" && echo "TOTAL ready->live $(( n-r ))s"
echo "live version $v (want $ver)"; [ "$ok" = true ]
