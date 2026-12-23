#!/usr/bin/env bash
# Offline test of let-me-in.sh against a throwaway server.db. No NAS access.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export EEX_ON_NAS=1 ADMIN_SUBS="plex:1,workos:user_A" SERVER_DB="$tmp/server.db" WAIT_SECS=1

sql() { sqlite3 "$SERVER_DB" "$1"; }
fail() { echo "FAIL: $1" >&2; exit 1; }

# One waiting device per call: reset, then (device_id, code, age of the code).
reset() {
  rm -f "$SERVER_DB"
  sqlite3 "$SERVER_DB" < "$here/../crates/auth/migrations/0002_device_tokens.sql"
  sql "ALTER TABLE device_tokens ADD COLUMN username TEXT;
    CREATE TABLE device_link_codes (code TEXT PRIMARY KEY, device_id TEXT NOT NULL, device_name TEXT NOT NULL,
      device_platform TEXT NOT NULL, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, claimed_sub TEXT,
      claimed_username TEXT, claimed_role TEXT, claimed_auth_mode TEXT, claimed_at INTEGER, consumed_at INTEGER);
    INSERT INTO device_tokens (jti, sub, device_id, device_name, platform, server_id, issued_at, expires_at, username) VALUES
      ('j1', 'plex:1', 'mine', 'TV', 'tvos', 's', '2026-01-01T00:00:00.000Z', '2026-06-30T00:00:00.000Z', 'owner'),
      ('j2', 'plex:2', 'guest', 'TV', 'tvos', 's', '2026-01-01T00:00:00.000Z', '2026-06-30T00:00:00.000Z', 'guest'),
      ('j3', 'plex:1', 'removed', 'TV', 'tvos', 's', '2026-01-01T00:00:00.000Z', '2026-06-30T00:00:00.000Z', 'owner');
    INSERT INTO device_token_revocations VALUES ('j3', '2026-02-01', 'user_revoked');
    INSERT INTO device_link_codes (code, device_id, device_name, device_platform, created_at, expires_at)
      VALUES ('$2', '$1', 'Apple TV', 'tvos', strftime('%s','now') - ${3:-0}, strftime('%s','now') - ${3:-0} + 600);
    CREATE TRIGGER poll AFTER UPDATE OF claimed_sub ON device_link_codes
      BEGIN UPDATE device_link_codes SET consumed_at = strftime('%s','now') WHERE code = NEW.code; END;"
}
claimed() { sql "SELECT COALESCE(claimed_sub || '/' || claimed_username || '/' || claimed_auth_mode, 'none') FROM device_link_codes"; }
run() { "$here/let-me-in.sh" "$@" > "$tmp/out" 2>&1; }

reset mine ABCD2345
run || fail "the owner's own device was refused: $(cat "$tmp/out")"
[[ "$(claimed)" == "plex:1/owner/plex" ]] || fail "wrong account: $(claimed)"
grep -q "Signed in: Apple TV as owner" "$tmp/out" || fail "no success line"

# The owner's own device keeps admin on a server that limits linked ones.
reset mine ABCD2345
sql "ALTER TABLE device_link_codes ADD COLUMN admin_allowed INTEGER NOT NULL DEFAULT 0"
run || fail "refused on a server with admin_allowed: $(cat "$tmp/out")"
[[ "$(sql "SELECT admin_allowed FROM device_link_codes")" == "1" ]] || fail "the owner's device lost admin"

for device in guest stranger removed; do
  reset "$device" ABCD2345
  if run; then fail "$device was approved without its code"; fi
  [[ "$(claimed)" == "none" ]] || fail "$device was claimed"
  run abcd-2345 || fail "$device was refused with its code"
  [[ "$(claimed)" == "plex:1/owner/plex" ]] || fail "$device: wrong account $(claimed)"
done

reset mine ABCD2345
if run WXYZ6789; then fail "an unknown code was approved"; fi
if run "x'; DROP"; then fail "a malformed code was accepted"; fi
[[ "$(claimed)" == "none" ]] || fail "a bad code claimed a device"

reset mine ABCD2345 700
if run; then fail "an expired code was approved"; fi

reset mine ABCD2345
run --check || fail "--check failed"
[[ "$(claimed)" == "none" ]] || fail "--check changed something"
echo "let-me-in: all checks passed"
