#!/bin/bash
# Convert a ToasterTalk 1 room store to version 2, then start the server. Linux only.
#
#   sudo scripts/upgrade-v1-convert.sh [ROOM_STORE]
#
# Keeps the original beside it as rooms.v1.yaml.bak, and lists the rooms and seats in
# target/ for upgrade-v1-bake.sh. Never prints a token. Set SERVICE= (empty) to convert
# a store without touching the service.
set -euo pipefail

STORE=${1:-/var/lib/toaster-talk/rooms.yaml}
SERVICE=${SERVICE-toaster-talk}
BACKUP=$(dirname "$STORE")/rooms.v1.yaml.bak
TARGET=$(cd "$(dirname "$0")/.." && pwd)/target
SEATS=$TARGET/upgrade-v1-seats.tsv

fail() { echo "$*" >&2; exit 1; }

# Everything that can be refused is refused before the service is stopped.
[ -r "$STORE" ] || fail "Cannot read $STORE. Run this with sudo."
[ ! -e "$BACKUP" ] || fail "$BACKUP already exists. Nothing was changed."
[ -d "$TARGET" ] || fail "$TARGET does not exist. Run 'make build' first."
python3 -I -c 'import yaml' 2>/dev/null || fail "Python's yaml module is missing. Install python3-yaml."
grep -qE '^ +token:' "$STORE" || fail "$STORE is not a version 1 room store. Nothing was changed."

[ -z "$SERVICE" ] || systemctl stop "$SERVICE"

NEW=$(mktemp "$STORE.XXXXXX")
trap 'rm -f "$NEW"; echo "Conversion failed. $STORE is unchanged, and ${SERVICE:-the server} is left stopped." >&2' EXIT

python3 -I - "$STORE" "$NEW" "$SEATS" <<'PY'
import json, sys, time, yaml

store, new, seats = sys.argv[1:]
with open(store) as f:
    # BaseLoader keeps every scalar as text, so no name or token is reinterpreted.
    rooms = yaml.load(f, Loader=yaml.BaseLoader)["rooms"]
if len({r["name"] for r in rooms.values()}) != len(rooms):
    sys.exit("Two rooms share a name. Convert the file by hand.")

now = time.time()

def left(expiry):
    return "expired" if expiry <= now else f"{(expiry - now) / 86400:.0f} days left"

out, listing = ["rooms:"], []
for room in sorted(rooms.values(), key=lambda r: r["name"]):
    name, expiry = room["name"], int(room["expires_at_secs"])
    out += [
        f"  {json.dumps(name)}:",
        f"    name: {json.dumps(name)}",
        f"    created_at_secs: {int(room['created_at_secs'])}",
        f"    expires_at_secs: {expiry}",
    ]
    print(f"{name}: {left(expiry)}")
    if expiry > now:
        listing.append(f"{name}\t")
    for seat in sorted((room.get("seats") or {}).values(), key=lambda s: s["member_name"]):
        seat_expiry = min(expiry, int(seat["expires_at_secs"]))
        print(f"    {seat['member_name']}: {left(seat_expiry)}")
        if seat_expiry > now:
            listing.append(f"{name}\t{seat['member_name']}")

with open(new, "w") as f:
    f.write("\n".join(out) + "\n")
with open(seats, "w") as f:
    f.writelines(line + "\n" for line in listing)
PY

chmod 644 "$SEATS"
chown --reference="$STORE" "$NEW"
chmod --reference="$STORE" "$NEW"
cp -a "$STORE" "$BACKUP"
mv "$NEW" "$STORE"
trap - EXIT
echo "Converted $STORE. The original is $BACKUP"

if [ -n "$SERVICE" ]; then
    # A server that kept refusing the old file has used up its restarts.
    systemctl reset-failed "$SERVICE" 2>/dev/null || true
    systemctl start "$SERVICE"
    sleep 2
    if ! systemctl is-active --quiet "$SERVICE"; then
        journalctl -u "$SERVICE" -n 8 -o cat --no-pager >&2
        fail "$SERVICE did not start."
    fi
    echo "$SERVICE is running."
fi
echo "Next, without sudo: scripts/upgrade-v1-bake.sh"
