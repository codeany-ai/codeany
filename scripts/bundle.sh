#!/bin/sh
# Build a debug (or `release`) app bundle at the requested path.
set -e
APP=${2:-}
cd "$(dirname "$0")/.."
PROFILE=${1:-debug}
if [ "$PROFILE" = release ]; then
    cargo build --release
    ICON=codeany
    BUNDLE_ID=ai.codeany.desktop
    NAME=CodeAny
else
    cargo build
    ICON=codeany-dev
    # A separate identity so macOS never mixes the dev build up with the
    # installed app (Dock, `open`, permissions).
    BUNDLE_ID=ai.codeany.desktop.dev
    NAME="CodeAny Dev"
fi
APP=${APP:-target/codeany.app}
case "$APP" in
    *.app) ;;
    *) echo 'Expected an output path ending in .app' >&2; exit 1 ;;
esac
VERSION=$(cargo pkgid --locked | sed 's/.*[#@]//')
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "target/$PROFILE/codeany" "$APP/Contents/MacOS/codeany"
cp "assets/$ICON.icns" "$APP/Contents/Resources/"
sed -e "s|@NAME@|$NAME|g" -e "s|@BUNDLE_ID@|$BUNDLE_ID|g" \
    -e "s|@VERSION@|$VERSION|g" -e "s|@ICON_ENTRY@|<key>CFBundleIconFile</key><string>$ICON</string>|g" \
    packaging/macos/Info.plist.in > "$APP/Contents/Info.plist"
# Debug builds need their own bundle identity for macOS privacy prompts too.
# The release pipeline signs the finished bundle after adding Sparkle.
if [ "$PROFILE" != release ]; then
    /usr/bin/codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
fi
echo "$APP"
