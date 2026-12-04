#!/bin/sh
# The stock YouTube browser plus the local bridge that feeds it.
#
# xreal_plex --youtube expects the NAS service on port 27200: tabs, XML lists,
# thumbnails and /play. xreal-yt-meta serve answers exactly that on loopback, so
# the browser runs unchanged and only the data source is local.
set -u

base=$(CDPATH= cd "$(dirname "$0")" && pwd)
meta=$base/xreal-yt-meta
conf=${XREAL_YT_CONF:-/usrdata/opt/var/youtube-local.conf}
port=${XREAL_YT_BRIDGE_PORT:-27200}
log=/tmp/xreal-yt-bridge.log

export XREAL_YT_STATE=${XREAL_YT_STATE:-$base/state}
export XREAL_YT_CONF=$conf
export XREAL_YT_PROXY=${XREAL_YT_PROXY:-}
# The bridge resolves playlists with yt-dlp; that needs the same TLS-less world
# the rest of the client lives in.
export LD_LIBRARY_PATH="/lib:/usr/lib:/usrdata/pilot/bin${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

# The glasses boot without 127.0.0.1 on lo, and everything local (the bridge,
# the byte-range proxy) talks over loopback, so bring it up first.
[ -x "$base/setlo" ] && "$base/setlo" > /dev/null 2>&1

# The glasses have no loopback address (bind 127.0.0.1 fails with
# EADDRNOTAVAIL), so the bridge prints the address the routing table gives it
# and the browser points at that instead of 127.0.0.1.
: > "$log"
"$meta" serve "$port" >> "$log" 2>&1 &
bridge=$!
trap 'kill $bridge 2>/dev/null' EXIT INT TERM

url=""
i=0
while [ $i -lt 40 ]; do
    url=$(sed -n 's/^URL=//p' "$log" 2>/dev/null | head -1)
    [ -n "$url" ] && break
    i=$((i + 1))
    sleep 0.25
done
if [ -z "$url" ]; then
    echo "bridge did not come up" >&2
    cat "$log" >&2
    exit 1
fi

mkdir -p "$(dirname "$conf")"
printf 'URL=%s\n' "$url" > "$conf"

i=0
while [ $i -lt 20 ]; do
    if wget -q -O /dev/null "$url/tabs" 2>/dev/null; then break; fi
    i=$((i + 1))
    sleep 0.25
done

"$base/xreal_plex" --youtube "$@"
status=$?
kill $bridge 2>/dev/null
exit $status
