#!/opt/homebrew/bin/bash
# One delivery event for the estate-delivery dashboard (ac/monitoring tools/delivery-events/README.md, format v1).
# usage: delivery-emit.sh <version> <step> <start-epoch> <end-epoch> [ok=true|false] [detail]
# The tailnet collector is the gate; a failed emit never fails a ship.
ver=${1:?version}; step=${2:?step}; s=${3:?start epoch}; e=${4:?end epoch}; ok=${5:-true}; detail=${6:-}
iso(){ date -u -r "$1" +%Y-%m-%dT%H:%M:%SZ; }
args=(emit --project cchv --change "cchv-v$ver" --step "$step" --start "$(iso "$s")" --end "$(iso "$e")" --source ship-fast.sh)
[ "$ok" = false ] && args+=(--ok false)
[ -n "$detail" ] && args+=(--detail "$detail")
python3 ~/_sync/dev/monitoring/tools/delivery-events/delivery_events.py "${args[@]}" >/dev/null 2>&1 || echo "delivery-emit: $step not sent (ignored)" >&2
exit 0
