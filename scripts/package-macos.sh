#!/usr/bin/env bash
# Build Linksy for macOS: dist/vX.Y.Z/Linksy.app, for this Mac's processor.
#
# The app uses Homebrew's GTK and GStreamer, so the Mac it runs on needs them too:
#   brew install rust gtk4 libadwaita adwaita-icon-theme gstreamer
# It is signed "to run locally" (no Apple developer account): made on this Mac it opens as
# is, but not when it is downloaded.
#
# Usage: scripts/package-macos.sh [--debug] [--dmg] [--install]
#   --debug     an unoptimized build, much faster to make
#   --dmg       an app with GTK and GStreamer in it, which needs no Homebrew, and a disk image of
#               it to download. It runs on the macOS it was made on and later, not on earlier ones
#   --install   copy it to ~/Applications and open it (a running Linksy is stopped first)
set -euo pipefail
cd "$(dirname "$0")/.."

[ "$(uname)" = Darwin ] || { echo "This makes the macOS app, on a Mac; on Linux: scripts/package-linux.sh"; exit 1; }
PROFILE=release INSTALL=0 DMG=0
for arg in "$@"; do
  case "$arg" in
    --debug) PROFILE=debug ;;
    --dmg) DMG=1 ;;
    --install) INSTALL=1 ;;
    *) echo "usage: scripts/package-macos.sh [--debug] [--dmg] [--install]"; exit 2 ;;
  esac
done
for tool in cargo pkg-config; do
  command -v "$tool" >/dev/null || { echo "$tool is missing: brew install rust pkgconf"; exit 1; }
done
pkg-config --exists gtk4 libadwaita-1 gstreamer-1.0 || { echo "GTK or GStreamer is missing: brew install gtk4 libadwaita gstreamer"; exit 1; }
[ -d "$(brew --prefix)/share/icons/Adwaita" ] || { echo "The icons are missing: brew install adwaita-icon-theme"; exit 1; }

V=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
MINIMUM=$(sw_vers -productVersion | cut -d. -f1).0
if [ "$PROFILE" = release ]; then FLAG=--release; else FLAG=; fi
if [ "$DMG" = 1 ]; then
  # Where the programs look for the app's own libraries: the app's, then the service's
  for up in .. ../../../..; do RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-rpath,@executable_path/$up/Frameworks"; done
  export RUSTFLAGS="$RUSTFLAGS -C link-arg=-Wl,-headerpad_max_install_names"
  # A build of its own, or the two kinds would rebuild everything in turn
  export CARGO_TARGET_DIR="$PWD/target/standalone"
fi
MACOSX_DEPLOYMENT_TARGET=$MINIMUM cargo build $FLAG -p linksyd -p linksy -p linksy-app -p linksy-screen

APP="dist/v$V/Linksy.app"
SERVICE="$APP/Contents/Helpers/LinksyService.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$SERVICE/Contents/MacOS" "$SERVICE/Contents/Resources"
# The service is an app of its own inside Linksy's: with the same one, macOS would take a
# running service for the open app, and never open its window.
for b in linksy-app linksy-screen linksy; do install -m755 "${CARGO_TARGET_DIR:-target}/$PROFILE/$b" "$APP/Contents/MacOS/$b"; done
install -m755 "${CARGO_TARGET_DIR:-target}/$PROFILE/linksyd" "$SERVICE/Contents/MacOS/linksyd"
sed -e "s/@VERSION@/$V/" -e "s/@MINIMUM@/$MINIMUM/" data/macos/Info.plist > "$APP/Contents/Info.plist"
sed -e "s/@VERSION@/$V/" -e "s/@MINIMUM@/$MINIMUM/" data/macos/Service-Info.plist > "$SERVICE/Contents/Info.plist"
cp LICENSE THIRD-PARTY-NOTICES "$APP/Contents/Resources/"

# The icon, in every size macOS asks for
ICONS=$(mktemp -d)
trap 'rm -rf "$ICONS"' EXIT
mkdir "$ICONS/Linksy.iconset"
for size in 16 32 128 256 512; do
  sips -s format png -Z "$size" data/icons/mg.diary.linksy.Linksy.svg --out "$ICONS/Linksy.iconset/icon_${size}x${size}.png" >/dev/null
  sips -s format png -Z "$((size * 2))" data/icons/mg.diary.linksy.Linksy.svg --out "$ICONS/Linksy.iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONS/Linksy.iconset" -o "$APP/Contents/Resources/Linksy.icns"
cp "$APP/Contents/Resources/Linksy.icns" "$SERVICE/Contents/Resources/Linksy.icns"

if [ "$DMG" = 1 ]; then scripts/standalone-macos.py "$APP"; fi

# Inside out: an app's signature covers what is in it
if [ "$DMG" = 1 ]; then codesign --force --sign - "$APP"/Contents/Frameworks/* "$APP"/Contents/PlugIns/gstreamer/* 2>/dev/null; fi
codesign --force --sign - "$APP/Contents/MacOS/linksy" "$APP/Contents/MacOS/linksy-screen"
codesign --force --sign - "$SERVICE"
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"
echo "Built $APP ($(du -sh "$APP" | cut -f1 | tr -d ' '))"

if [ "$DMG" = 1 ]; then
  IMAGE="dist/v$V/Linksy-$V-macos$MINIMUM-$(uname -m).dmg"
  mkdir "$ICONS/Linksy"
  cp -R "$APP" "$ICONS/Linksy/"
  cp data/macos/Read-me.txt "$ICONS/Linksy/Read me - Lisez-moi.txt"
  ln -s /Applications "$ICONS/Linksy/Applications"
  hdiutil create -quiet -ov -volname Linksy -srcfolder "$ICONS/Linksy" -format ULFO "$IMAGE"
  echo "Built $IMAGE ($(du -sh "$IMAGE" | cut -f1 | tr -d ' '))"
fi

if [ "$INSTALL" = 1 ]; then
  TO="$HOME/Applications/Linksy.app"
  # Asked to stop, as its own Quit does: it lets its devices go first
  pkill -TERM -x linksy-app || true
  pkill -TERM -x linksyd || true
  for _ in $(seq 30); do pgrep -x linksyd >/dev/null || break; sleep 0.2; done
  mkdir -p "$HOME/Applications"
  rm -rf "$TO"
  cp -R "$APP" "$TO"
  open "$TO"
  echo "Installed in $TO"
  echo "For the command line: ln -s \"$TO/Contents/MacOS/linksy\" \"$(brew --prefix)/bin/linksy\""
fi
