#!/bin/sh
# Compare the latest reviewed Rove revision, not a claim of a full mirror sync.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
reviewed=$(tr -d '[:space:]' < "$root/rove/UPSTREAM-REVIEWED")
case "$reviewed" in
    *[!0123456789abcdef]*|'') echo 'Invalid reviewed revision' >&2; exit 2 ;;
esac
if [ "${#reviewed}" -ne 40 ]; then echo 'Reviewed revision must be a full SHA' >&2; exit 2; fi
latest=$(git ls-remote --exit-code https://github.com/alexkkork/rove.git refs/heads/main | awk '{print $1}')
printf 'Reviewed upstream: %s\nCurrent upstream:  %s\n' "$reviewed" "$latest"
if [ "$reviewed" != "$latest" ]; then
    echo 'Rove upstream changed: review commits, licensing, integration and tests before updating the reviewed revision.' >&2
    exit 1
fi
printf '%s\n' 'No new upstream commit since the recorded review; this does not mean the mirror is fully synchronized.'
