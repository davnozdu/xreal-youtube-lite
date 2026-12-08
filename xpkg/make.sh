#!/bin/sh
# make.sh VERSION META_BIN OUT.tar.gz - пакет youtube-local для xreal-installer (раскладка от /usrdata).
# Экран - тот же xreal_plex, что в пакете plex (ссылка), loopback поднимает setlo из пакета launcher.
set -eu
HERE=$(cd "$(dirname "$0")/.." && pwd); S=$(mktemp -d); P=$S/root; D=$P/opt/packages/youtube-local
mkdir -p "$P/pkg" "$D"
echo youtube-local > "$P/pkg/ID"; echo "$1" > "$P/pkg/VERSION"
install -m 755 "$2" "$D/xreal-yt-meta"
install -m 755 "$HERE/xreal-yt" "$D/xreal-yt"
install -m 755 "$HERE/portal/youtube-ui.sh" "$D/youtube-ui.sh"
install -m 644 "$HERE/portal/app.conf" "$D/app.conf"
ln -s ../plex/xreal_plex "$D/xreal_plex"
ln -s ../../bin/setlo "$D/setlo"
( cd "$P" && tar czf "$3" --owner=0 --group=0 pkg opt ); rm -rf "$S"
