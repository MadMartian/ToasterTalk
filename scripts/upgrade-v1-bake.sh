#!/bin/bash
# Bake a muffin for every room and seat that upgrade-v1-convert.sh found still active.
#
#   scripts/upgrade-v1-bake.sh [OPTION...]
#
# Options go to each `toaster-talk-cli bake` and `addmb`, for example --ttl 90.
# Safe to run again after a failure: what is already baked is skipped.
set -euo pipefail

TARGET=$(cd "$(dirname "$0")/.." && pwd)/target
SEATS=$TARGET/upgrade-v1-seats.tsv
BAKED=$TARGET/upgrade-v1-baked.tsv

fail() { echo "$*" >&2; exit 1; }

[ "$(id -u)" -ne 0 ] || fail "Run this without sudo, or root will own the muffins."
[ -r "$SEATS" ] || fail "$SEATS not found. Run upgrade-v1-convert.sh first."

touch "$BAKED"
failed=0
while IFS= read -r entry; do
    grep -qxF -- "$entry" "$BAKED" && continue
    room=${entry%%$'\t'*}
    seat=${entry#*$'\t'}
    if [ -z "$seat" ]; then
        bake=(bake "$@" -- "$room")
    else
        bake=(addmb "$@" -- "$room" "$seat")
    fi
    if toaster-talk-cli "${bake[@]}" </dev/null; then
        printf '%s\n' "$entry" >> "$BAKED"
    else
        failed=$((failed + 1))
    fi
done < "$SEATS"

[ "$failed" -eq 0 ] || fail "$failed not baked. Fix the cause and run this again."
echo "All $(wc -l < "$SEATS") muffins are baked."
