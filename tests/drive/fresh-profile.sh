#!/bin/sh
# Run a trowser command in a profile of its own, then stop the daemon it started.
#
#   tests/drive/fresh-profile.sh target/release/trowser open tests/fixtures/pages/news.html
#
# Each run gets new runtime, data and state directories (short, under /tmp, for
# the daemon's socket path), so drive scripts never restore tabs saved by an
# earlier run and never talk to a daemon another run left behind. The first
# argument is the trowser binary; the daemon is stopped through it with the
# same TROWSER_RUNTIME_DIR, and the directories are removed. The command's exit
# status is preserved.
#
# A drive session that fails is torn down without giving this script a chance
# to clean up, so every run first removes the profiles of runs whose script is
# gone (each profile records the process that owns it).
set -u
trowser=$1
for stale in /tmp/trowser-drive.*; do
    [ -f "$stale/owner" ] || continue
    owner=$(cat "$stale/owner")
    kill -0 "$owner" 2>/dev/null && continue
    TROWSER_RUNTIME_DIR="$stale" "$trowser" server stop >/dev/null 2>&1
    rm -rf "$stale"
done
dir=$(mktemp -d /tmp/trowser-drive.XXXXXX) || exit 1
echo $$ >"$dir/owner"
TROWSER_RUNTIME_DIR="$dir"
TROWSER_DATA_DIR="$dir/data"
TROWSER_STATE_DIR="$dir/state"
export TROWSER_RUNTIME_DIR TROWSER_DATA_DIR TROWSER_STATE_DIR
cleanup() {
    "$trowser" server stop >/dev/null 2>&1
    rm -rf "$dir"
}
trap 'cleanup; exit 129' HUP
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM
"$@"
status=$?
cleanup
exit "$status"
