#!/usr/bin/env bash
# Check that a standalone Linksy.app (scripts/package-macos.sh --dmg) runs without Homebrew: its
# folder can't be read while this runs.
#
# Usage: scripts/test-macos-app.sh path/to/Linksy.app
set -euo pipefail
APP=$(cd "$1" && pwd)
BREW=$(brew --prefix)
T=$(mktemp -d)
SERVICE=
trap '[ -z "$SERVICE" ] || { kill "$SERVICE" && wait "$SERVICE"; } 2>/dev/null || true; rm -rf "$T"' EXIT
mkdir "$T/home"
printf '(version 1)\n(allow default)\n(deny file-read* (subpath "%s"))\n' "$BREW" > "$T/nobrew.sb"
alone() { env -i HOME="$T/home" USER="$(id -un)" PATH=/usr/bin:/bin TMPDIR="${TMPDIR:-/tmp}" "$@"; }

if alone sandbox-exec -f "$T/nobrew.sb" /bin/ls "$BREW/lib" >/dev/null 2>&1; then echo "Homebrew isn't blocked"; exit 1; fi
alone sandbox-exec -f "$T/nobrew.sb" "$APP/Contents/MacOS/linksy" --version

cat > "$T/load.c" <<'C'
#include <dlfcn.h>
#include <stdio.h>
int main(int count, char **files) {
    int bad = 0;
    for (int i = 1; i < count; i++) if (!dlopen(files[i], RTLD_NOW)) { bad++; puts(dlerror()); }
    printf("%d plugins, %d don't load\n", count - 1, bad);
    return bad != 0;
}
C
cc -o "$T/load" "$T/load.c" -Wl,-rpath,"$APP/Contents/Frameworks"
alone sandbox-exec -f "$T/nobrew.sb" "$T/load" "$APP"/Contents/PlugIns/gstreamer/*

alone sandbox-exec -f "$T/nobrew.sb" "$APP/Contents/MacOS/linksy-screen" check

# Without the function: its process would be the one stopped at the end, and not the service
env -i HOME="$T/home" USER="$(id -un)" PATH=/usr/bin:/bin TMPDIR="${TMPDIR:-/tmp}" LINKSY_NO_SUPERVISOR=1 sandbox-exec -f "$T/nobrew.sb" "$APP/Contents/Helpers/LinksyService.app/Contents/MacOS/linksyd" \
  --name Test --port 47320 --data-dir "$T/data" --download-dir "$T/downloads" --socket "$T/s.sock" \
  --no-notifications --no-away --no-discovery > "$T/service.log" 2>&1 &
SERVICE=$!
for _ in $(seq 50); do grep -q ready "$T/service.log" && break; sleep 0.2; done
grep -q ready "$T/service.log" || { cat "$T/service.log"; exit 1; }
echo "The app runs without Homebrew"
