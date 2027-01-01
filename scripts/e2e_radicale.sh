#!/usr/bin/env bash
# End-to-end test: run icloud-mcp against a throwaway local Radicale CalDAV server
# and exercise every tool over MCP stdio. Needs Radicale (by default via `uvx`,
# from uv) and python3.
#
#   scripts/e2e_radicale.sh                       # builds and uses target/debug/icloud-mcp
#   BIN=target/release/icloud-mcp scripts/e2e_radicale.sh
#   RADICALE_CMD=radicale scripts/e2e_radicale.sh  # use an installed radicale instead of uvx
set -euo pipefail

cd "$(dirname "$0")/.."
BIN="${BIN:-target/debug/icloud-mcp}"
PORT="${PORT:-5232}"
RADICALE_CMD="${RADICALE_CMD:-uvx radicale}"
if [[ ! -x "$BIN" ]]; then
  cargo build --quiet
fi

WORK="$(mktemp -d)"
trap 'kill "${RADICALE_PID:-}" 2>/dev/null || true; rm -rf "$WORK"' EXIT

mkdir -p "$WORK/collections"
printf 'nikos:secret\n' > "$WORK/users"
cat > "$WORK/config" <<CONF
[server]
hosts = 127.0.0.1:$PORT
[auth]
type = htpasswd
htpasswd_filename = $WORK/users
htpasswd_encryption = plain
[storage]
filesystem_folder = $WORK/collections
[rights]
type = owner_only
CONF

# shellcheck disable=SC2086  # RADICALE_CMD is intentionally word-split
$RADICALE_CMD --config "$WORK/config" > "$WORK/radicale.log" 2>&1 &
RADICALE_PID=$!

for _ in $(seq 1 80); do
  if curl -fs -o /dev/null -u nikos:secret -X PROPFIND -H 'Depth: 0' "http://127.0.0.1:$PORT/"; then
    break
  fi
  sleep 0.25
done

mkcal() { # name displayname component
  curl -fs -o /dev/null -u nikos:secret -X MKCALENDAR "http://127.0.0.1:$PORT/nikos/$1/" \
    -H 'Content-Type: application/xml' --data "<?xml version=\"1.0\" encoding=\"utf-8\"?>
<C:mkcalendar xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:set><D:prop>
<D:displayname>$2</D:displayname>
<C:supported-calendar-component-set><C:comp name=\"$3\"/></C:supported-calendar-component-set>
</D:prop></D:set></C:mkcalendar>"
}
mkcal home Home VEVENT
mkcal tasks Tasks VTODO

echo "== icloud-mcp check"
ICLOUD_USERNAME=nikos ICLOUD_APP_PASSWORD=secret ICLOUD_CALDAV_URL="http://127.0.0.1:$PORT/" \
  ICLOUD_MCP_TIMEZONE=Europe/London ICLOUD_MCP_ALLOW_INVITATIONS=true \
  ICLOUD_MCP_ORGANIZER_EMAIL=nikos@example.com "$BIN" check 2>/dev/null

echo "== MCP tool walk-through"
ICLOUD_CALDAV_URL="http://127.0.0.1:$PORT/" python3 -I scripts/mcp_e2e.py "$BIN" "$WORK/server.log"
