#!/bin/sh
# Build a debug (or `release`) app bundle at the requested path.
set -e
APP=${2:-}
cd "$(dirname "$0")/.."
PROFILE=${1:-debug}
TARGET=${CODEANY_TARGET:-}
if [ -n "$TARGET" ]; then
    BIN_PATH="target/$TARGET/$PROFILE/codeany"
else
    BIN_PATH="target/$PROFILE/codeany"
fi
if [ "$PROFILE" = release ]; then
    if [ -n "$TARGET" ]; then
        cargo build --release --target "$TARGET"
    else
        cargo build --release
    fi
    ICON=codeany
    BUNDLE_ID=ai.codeany.desktop
    NAME=CodeAny
    DEFAULT_APP="target/CodeAny.app"
else
    if [ -n "$TARGET" ]; then
        cargo build --target "$TARGET"
    else
        cargo build
    fi
    ICON=codeany-dev
    # A separate identity so macOS never mixes the dev build up with the
    # installed app (Dock, `open`, permissions).
    BUNDLE_ID=ai.codeany.desktop.dev
    NAME="CodeAny Dev"
    DEFAULT_APP="target/CodeAny Dev.app"
fi
APP=${APP:-$DEFAULT_APP}
case "$APP" in
    *.app) ;;
    *) echo 'Expected an output path ending in .app' >&2; exit 1 ;;
esac
VERSION=$(cargo pkgid --locked | sed 's/.*[#@]//')
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN_PATH" "$APP/Contents/MacOS/codeany"
IMC_BIN="${CODEANY_IMC_BIN:-$HOME/.codeany/bin/imc}"
if [ -f "$IMC_BIN" ]; then
    cp "$IMC_BIN" "$APP/Contents/MacOS/imc"
    chmod +x "$APP/Contents/MacOS/imc"
fi
cp "assets/$ICON.icns" "$APP/Contents/Resources/"
sed -e "s|@NAME@|$NAME|g" -e "s|@BUNDLE_ID@|$BUNDLE_ID|g" \
    -e "s|@VERSION@|$VERSION|g" -e "s|@ICON_ENTRY@|<key>CFBundleIconFile</key><string>$ICON</string>|g" \
    packaging/macos/Info.plist.in > "$APP/Contents/Info.plist"
# Debug builds need a stable signing identity so macOS TCC (Accessibility /
# Screen Recording) keeps grants across rebuilds instead of pinning an ad-hoc CDHash.
if [ "$PROFILE" != release ]; then
    SIGN_ID="${CODEANY_SIGN_IDENTITY:-}"
    if [ -z "$SIGN_ID" ]; then
        SIGN_ID=$(security find-identity -v -p codesigning 2>/dev/null \
            | awk -F'"' '/Developer ID Application: ThinkAny/ {print $2; exit}')
    fi
    if [ -z "$SIGN_ID" ]; then
        SIGN_ID=$(security find-identity -v -p codesigning 2>/dev/null \
            | awk -F'"' '/Apple Development:/ {print $2; exit}')
    fi
    if [ -n "$SIGN_ID" ]; then
        /usr/bin/codesign --force --sign "$SIGN_ID" --identifier "$BUNDLE_ID" "$APP"
    else
        /usr/bin/codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
    fi
fi
echo "$APP"
