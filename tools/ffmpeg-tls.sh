#!/bin/sh
# Turn the private FFmpeg build on or off without touching the firmware.
#
# The player binary carries DT_RPATH=/usrdata/pilot/bin:/lib:/usr/lib, and DT_RPATH
# wins over LD_LIBRARY_PATH, so a private libavformat has to arrive through
# LD_PRELOAD for the player process only. Nothing outside /usrdata is written.
set -eu

lib=${XREAL_YT_FFMPEG_TLS_LIB:-/usrdata/opt/ffmpeg60/lib/libavformat.so.60}
flag=${XREAL_YT_FFMPEG_TLS_FLAG:-/usrdata/opt/ffmpeg60/preload}
player=${XREAL_YT_PLAYER:-/usrdata/opt/packages/player/xreal_miniplay}

case ${1:-status} in
on)
    [ -f "$lib" ] || { echo "Missing $lib" >&2; exit 1; }
    mkdir -p "$(dirname "$flag")"
    printf '%s\n' "$lib" > "$flag"
    echo "FFmpeg TLS is on for the player: $lib"
    ;;
off)
    rm -f "$flag"
    echo "FFmpeg TLS is off; the player uses /usrdata/pilot/bin again."
    ;;
status)
    if [ -f "$flag" ]; then
        echo "flag: $(cat "$flag")"
    else
        echo "flag: off"
    fi
    [ -f "$lib" ] && ls -l "$lib" || echo "library: missing"
    echo "--- resolution without the flag:"
    LD_TRACE_LOADED_OBJECTS=1 LD_LIBRARY_PATH=/lib:/usr/lib:/usrdata/pilot/bin "$player" 2>&1 |
        grep libavformat || true
    echo "--- resolution with the flag:"
    LD_TRACE_LOADED_OBJECTS=1 LD_PRELOAD="$lib" LD_LIBRARY_PATH=/lib:/usr/lib:/usrdata/pilot/bin \
        "$player" 2>&1 | grep libavformat || true
    ;;
*)
    echo "usage: $0 on|off|status" >&2
    exit 1
    ;;
esac
