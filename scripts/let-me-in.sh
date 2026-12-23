#!/usr/bin/env bash
# Sign the owner's own Apple TV, iPhone or iPad in from the server.
#
#   scripts/let-me-in.sh            approve your device that is showing its code
#   scripts/let-me-in.sh ABCD2345   approve the device showing this code
#   scripts/let-me-in.sh --check    read only: can this command work right now?
#
# Nothing to confirm: shell access to the server is the authority, and the only
# accounts it can sign in are the ones in the server's ADMIN_SUBS. Without a
# code it accepts only a device one of those accounts has used before; a device
# that was removed, or a new one, needs the code on its screen.
#
# The script sends itself over ssh and runs there (EEX_ON_NAS=1).
set -euo pipefail

code="$(printf '%s' "${1:-}" | tr -d ' ' | tr '[:lower:]' '[:upper:]')"
check=0
if [[ "$code" == "--CHECK" ]]; then
  check=1
  code=""
fi
code="${code//-/}"
if [[ -n "$code" && ! "$code" =~ ^[A-Z2-9]{8}$ ]]; then
  echo "The code is the 8 letters and numbers on the TV." >&2
  exit 2
fi

if [[ "${EEX_ON_NAS:-0}" != "1" ]]; then
  arg="$code"
  if [[ "$check" == "1" ]]; then arg="--check"; fi
  exec ssh -o ConnectTimeout=10 "${NAS_USER:-root}@${NAS_HOST:-theemeraldexchange}" \
    "EEX_ON_NAS=1 bash -s -- $arg" < "$0"
fi

db="${SERVER_DB:-/mnt/user/appdata/exchange-backend/data/server.db}"
wait_secs="${WAIT_SECS:-180}"

# stdin is this script, so sqlite3 must never read it.
sql() { sqlite3 -cmd '.timeout 5000' "$db" "$1" < /dev/null; }

if [[ -z "${ADMIN_SUBS:-}" ]]; then
  ADMIN_SUBS="$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' \
    "${CONTAINER:-exchange-backend}" < /dev/null | sed -n 's/^ADMIN_SUBS=//p')"
fi
owners=""
IFS=', ' read -r -a subs <<< "$ADMIN_SUBS"
for sub in "${subs[@]}"; do
  if [[ "$sub" =~ ^[a-z]+:[A-Za-z0-9._-]+$ ]]; then owners+="${owners:+,}'$sub'"; fi
done
if [[ -z "$owners" ]]; then
  echo "The server names no owner account (ADMIN_SUBS)." >&2
  exit 1
fi

# The owner's sign-in to copy: for this device, unless it was removed; with a
# typed code, the owner's most recent one on any device.
same_device="t.device_id = c.device_id AND NOT EXISTS (SELECT 1 FROM device_token_revocations r
  JOIN device_tokens o ON o.jti = r.jti
  WHERE o.device_id = c.device_id AND r.reason <> 'self_revoke')"
which="$same_device"
if [[ -n "$code" ]]; then which="c.code = '$code'"; fi
waiting="SELECT c.code AS code, t.sub AS sub, COALESCE(t.username, t.sub) AS name
  FROM device_link_codes c JOIN device_tokens t ON t.sub IN ($owners) AND $which
  WHERE c.claimed_sub IS NULL AND c.consumed_at IS NULL
    AND c.expires_at > CAST(strftime('%s','now') AS INTEGER) + 5
  ORDER BY c.created_at DESC, datetime(COALESCE(t.last_seen_at, t.issued_at)) DESC LIMIT 1"

if [[ "$check" == "1" ]]; then
  echo "Server reached. Your devices on record: $(sql "SELECT COUNT(DISTINCT device_id) FROM device_tokens WHERE sub IN ($owners)")."
  echo "Your device waiting to sign in right now: $([[ -n "$(sql "$waiting")" ]] && echo yes || echo no)."
  exit 0
fi

# Linked devices are plain members unless told otherwise; this one is the
# owner's. Servers before migration 0014 have no such column.
admin=""
if [[ -n "$(sql "SELECT 1 FROM pragma_table_info('device_link_codes') WHERE name = 'admin_allowed'")" ]]; then
  admin="admin_allowed = 1,"
fi
approve="WITH pick AS ($waiting)
  UPDATE device_link_codes SET claimed_sub = pick.sub, claimed_username = pick.name,
    claimed_role = 'admin', $admin claimed_auth_mode = substr(pick.sub, 1, instr(pick.sub, ':') - 1),
    claimed_at = CAST(strftime('%s','now') AS INTEGER)
  FROM pick WHERE device_link_codes.code = pick.code AND device_link_codes.claimed_sub IS NULL
  RETURNING device_link_codes.code"

approved="$(sql "$approve")"
if [[ -z "$approved" ]]; then
  echo "Open the app on your TV and leave its sign-in code on screen. Waiting..."
fi
deadline=$((SECONDS + wait_secs))
while [[ -z "$approved" ]]; do
  if ((SECONDS >= deadline)); then
    echo "No device of yours showed a code. If it is showing one, run this again with that code." >&2
    exit 1
  fi
  sleep 1
  approved="$(sql "$approve")"
done

# The device asks every 2 seconds; its sign-in is issued when it picks this up.
for _ in {1..20}; do
  if [[ "$(sql "SELECT consumed_at IS NOT NULL FROM device_link_codes WHERE code = '$approved'")" == "1" ]]; then
    echo "Signed in: $(sql "SELECT device_name || ' as ' || claimed_username FROM device_link_codes WHERE code = '$approved'")."
    exit 0
  fi
  sleep 1
done
echo "Approved, but the device has not picked it up. Keep the app open on its code screen." >&2
exit 1
