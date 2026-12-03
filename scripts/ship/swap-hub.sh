#!/opt/homebrew/bin/bash
# Hub swap on m4m, docs/archive/deployment.md §2b as one script (the owner deploys: ready-work-ships).
#   swap-hub.sh swap <version>   staged copy: verify digest, mac-sign, preswap backup, rm, install, chmod, bootout/bootstrap, probe version
#   swap-hub.sh rollback         the newest preswap backup back into place, same ceremony reversed
# Retire this script for infra's tools/cchv-hub-swap when it exists.
set -u
LIVE="$HOME/.local/bin/cchv-hub"; ST=~/.config/cchv/staging; HUB=https://m4m.cat-bluegill.ts.net:8788
restart(){
  launchctl bootout "gui/$(id -u)/dev.cchv.hub" 2>/dev/null || true
  until ! launchctl print "gui/$(id -u)/dev.cchv.hub" >/dev/null 2>&1; do sleep 1; done
  launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/dev.cchv.hub.plist
}
probe(){ want=$1; for i in $(seq 1 60); do got=$(curl -fsS "$HUB/v1/healthz" 2>/dev/null | jq -r .version 2>/dev/null); [ "$got" = "$want" ] && { echo "swap proven: $got"; return 0; }; sleep 1; done; echo "NOT swapped: running ${got:-nothing}, expected $want"; return 1; }
case "${1:-}" in
swap)
  ver=${2:?version}; S="$ST/cchv-v$ver-local"; STAGED="$S/cchv-hub-$ver-aarch64-apple-darwin"
  want=$(awk '{print $1}' "$STAGED.sha256"); [ "$(shasum -a 256 "$STAGED" | awk '{print $1}')" = "$want" ] || { echo "staged digest mismatch"; exit 1; }
  # Sign a COPY: the staged file must keep the digest of the published asset (the GitHub release and its .sha256).
  SIGNED="$STAGED.signed"; cp "$STAGED" "$SIGNED"
  /Users/ac/_sync/dev/macos-setup/bin/mac-sign "$SIGNED" dev.cchv.hub || { echo "mac-sign refused, nothing swapped"; exit 2; }
  BK="$ST/cchv-hub-preswap-$(date +%Y%m%d-%H%M)"; cp "$LIVE" "$BK" && echo "backup $BK"
  rm "$LIVE"; [ ! -e "$LIVE" ] || exit 1
  cp "$SIGNED" "$LIVE"; chmod 755 "$LIVE"; cmp -s "$SIGNED" "$LIVE" || { echo "live != signed copy"; exit 1; }
  restart; probe "$ver" ;;
rollback)
  BK=$(ls -t "$ST"/cchv-hub-preswap-* | head -1); [ -n "$BK" ] || { echo "no backup"; exit 1; }
  rm "$LIVE"; [ ! -e "$LIVE" ] || exit 1; cp "$BK" "$LIVE"; chmod 755 "$LIVE"; restart
  echo "rolled back to $BK: $(curl -fsS "$HUB/v1/healthz" | jq -r .version)" ;;
*) echo "usage: swap-hub.sh swap <version> | rollback"; exit 64 ;;
esac
