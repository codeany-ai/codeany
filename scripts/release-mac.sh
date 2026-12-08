#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."

TEAM_ID=8PL52G56V9
IDENTITY="Developer ID Application: ThinkAny, LLC ($TEAM_ID)"
KEY_ACCOUNT=ai.codeany.desktop
PUBLIC_KEY='zl76lYPXOn1h2cDWYbozH8TNVZBAw/IG5s+RDW3/21Q='
CDN=https://cdn.codeany.ai
BUCKET=codeany-desktop
SPARKLE_VERSION=2.10.1
SPARKLE_SHA=1a856d2a9edb8e628de88121d7be04cf0e2167f8641650b78fca00b14244cf27
# Cargo's CI cache may restore only part of the SDK under target/.
SDK_ROOT="${RUNNER_TEMP:-$PWD/target}/sparkle-sdk"
SDK="$SDK_ROOT/$SPARKLE_VERSION"
RELEASES="$PWD/target/distribution"
VERSION=$(cargo pkgid --locked | sed 's/.*[#@]//')
DIST="$RELEASES/$VERSION"
HOST_ARCH=$(uname -m)
ARCH=${CODEANY_ARCH:-$HOST_ARCH}

fail() { echo "release: $*" >&2; exit 1; }

case "$ARCH" in
    arm64)
        RUST_TARGET=aarch64-apple-darwin
        APPCAST=appcast.xml
        ;;
    x86_64)
        RUST_TARGET=x86_64-apple-darwin
        APPCAST=appcast-x86_64.xml
        ;;
    *)
        fail "unsupported macOS architecture: $ARCH (expected arm64 or x86_64)"
        ;;
esac
DMG="CodeAny_${VERSION}_${ARCH}.dmg"
ZIP="CodeAny_${VERSION}_${ARCH}.zip"

fetch_sparkle() {
    local download
    download=$(mktemp -d "$SDK_ROOT/.download.XXXXXX")
    (
        trap 'rm -rf "$download"' EXIT
        curl -fsSL --retry 3 \
            "https://github.com/sparkle-project/Sparkle/releases/download/$SPARKLE_VERSION/Sparkle-$SPARKLE_VERSION.tar.xz" \
            -o "$download/sparkle.tar.xz"
        echo "$SPARKLE_SHA  $download/sparkle.tar.xz" | shasum -a 256 -c
        mkdir "$download/sdk"
        tar -xf "$download/sparkle.tar.xz" -C "$download/sdk"
        if [ ! -e "$SDK" ]; then mv "$download/sdk" "$SDK"; fi
    )
}

ensure_sparkle() {
    mkdir -p "$RELEASES" "$(dirname "$SDK")"
    [ -x "$SDK/bin/generate_appcast" ] || fetch_sparkle
}

sparkle_credentials() {
    sparkle_args=(--account "$KEY_ACCOUNT")
    if [ -z "${CODEANY_SPARKLE_KEY_FILE:-}" ]; then
        [ "$("$SDK/bin/generate_keys" --account "$KEY_ACCOUNT" -p)" = "$PUBLIC_KEY" ] ||
            fail "the Keychain must contain the CodeAny Sparkle key for $KEY_ACCOUNT"
        return
    fi

    sparkle_args=(--ed-key-file "$CODEANY_SPARKLE_KEY_FILE")
    # Prove that the CI key can sign for the public key in installed versions.
    (
        probe=$(mktemp -d)
        trap 'rm -rf "$probe"' EXIT
        printf '%s' 'CodeAny Sparkle signing check' >"$probe/check.zip"
        signature=$("$SDK/bin/sign_update" "${sparkle_args[@]}" -p "$probe/check.zip")
        /usr/bin/swift - "$PUBLIC_KEY" "$signature" "$probe/check.zip" <<'SWIFT'
import CryptoKit
import Foundation

let args = CommandLine.arguments
let key = try Curve25519.Signing.PublicKey(rawRepresentation: Data(base64Encoded: args[1])!)
let message = try Data(contentsOf: URL(fileURLWithPath: args[3]))
guard let signature = Data(base64Encoded: args[2]),
      key.isValidSignature(signature, for: message) else {
    FileHandle.standardError.write(Data("Sparkle key does not match CodeAny's public key\n".utf8))
    exit(1)
}
SWIFT
    )
}

package() {
    [ "$(uname -s)" = Darwin ] || fail 'packaging requires macOS'
    [ ! -e "$DIST/$DMG" ] && [ ! -e "$DIST/$ZIP" ] && [ ! -e "$DIST/$APPCAST" ] ||
        fail "package for $ARCH already exists in $DIST"
    local notary_profile=${CODEANY_NOTARY_PROFILE:-codeany-thinkany}
    /usr/bin/security find-identity -v -p codesigning | grep -F "\"$IDENTITY\"" >/dev/null || fail "missing $IDENTITY"
    ensure_sparkle
    sparkle_credentials

    local work app plist framework
    work=$(mktemp -d "$RELEASES/.package.XXXXXX")
    (
        trap 'rm -rf "$work"' EXIT
        app="$work/image/CodeAny.app"
        if [ "$ARCH" = "$HOST_ARCH" ]; then
            scripts/bundle.sh release "$app"
        else
            CODEANY_TARGET="$RUST_TARGET" scripts/bundle.sh release "$app"
        fi
        [ "$(/usr/bin/lipo -archs "$app/Contents/MacOS/codeany")" = "$ARCH" ] ||
            fail "unexpected app architecture (expected $ARCH)"
        [ ! -f "$app/Contents/MacOS/imc" ] || [ "$(/usr/bin/lipo -archs "$app/Contents/MacOS/imc")" = "$ARCH" ] ||
            fail "unexpected imc architecture (expected $ARCH)"
        plist="$app/Contents/Info.plist"
        /usr/bin/plutil -replace LSMinimumSystemVersion -string '12.0' "$plist"
        /usr/bin/plutil -insert SUFeedURL -string "$CDN/$APPCAST" "$plist"
        /usr/bin/plutil -insert SUPublicEDKey -string "$PUBLIC_KEY" "$plist"
        /usr/bin/plutil -insert SUEnableAutomaticChecks -bool NO "$plist"
        /usr/bin/plutil -insert SUAllowsAutomaticUpdates -bool NO "$plist"
        /usr/bin/plutil -insert SUVerifyUpdateBeforeExtraction -bool YES "$plist"
        /usr/bin/plutil -insert SURequireSignedFeed -bool YES "$plist"

        framework="$app/Contents/Frameworks/Sparkle.framework"
        mkdir -p "$(dirname "$framework")"
        /usr/bin/ditto "$SDK/Sparkle.framework" "$framework"
        # This app is unsandboxed. Sparkle's sandbox-only XPC services aren't used.
        rm -rf "$framework/Versions/B/XPCServices" "$framework/XPCServices"
        sign=(/usr/bin/codesign --force --sign "$IDENTITY" --timestamp --options runtime)
        "${sign[@]}" "$framework/Versions/B/Autoupdate"
        "${sign[@]}" "$framework/Versions/B/Updater.app"
        "${sign[@]}" "$framework/Versions/B"
        [ ! -f "$app/Contents/MacOS/imc" ] || "${sign[@]}" "$app/Contents/MacOS/imc"
        "${sign[@]}" "$app"
        /usr/bin/codesign --verify --deep --strict --verbose=2 "$app"

        /usr/bin/ditto -c -k --sequesterRsrc --keepParent "$app" "$work/notarize.zip"
        submit_notarization "$work/notarize.zip" "$notary_profile"
        /usr/bin/xcrun stapler staple "$app"
        /usr/bin/xcrun stapler validate "$app"

        mkdir "$work/dist"
        /usr/bin/ditto -c -k --sequesterRsrc --keepParent "$app" "$work/dist/$ZIP"
        "$SDK/bin/generate_appcast" "${sparkle_args[@]}" --maximum-deltas 0 \
            --download-url-prefix "$CDN/releases/$VERSION/" --link "$CDN/releases/$VERSION/$DMG" \
            "$work/dist"
        if [ ! -f "$work/dist/$APPCAST" ] && [ -f "$work/dist/appcast.xml" ]; then
            mv "$work/dist/appcast.xml" "$work/dist/$APPCAST"
        fi
        "$SDK/bin/sign_update" --verify "${sparkle_args[@]}" "$work/dist/$APPCAST"

        ln -s /Applications "$work/image/Applications"
        build_dmg "$work/image" "$work/dist/$DMG"
        /usr/bin/codesign --sign "$IDENTITY" --timestamp "$work/dist/$DMG"
        submit_notarization "$work/dist/$DMG" "$notary_profile"
        /usr/bin/xcrun stapler staple "$work/dist/$DMG"
        /usr/bin/xcrun stapler validate "$work/dist/$DMG"

        mkdir -p "$DIST"
        mv "$work/dist/$DMG" "$work/dist/$ZIP" "$work/dist/$APPCAST" "$DIST/"
        echo "Packaged $DIST ($ARCH)"
    )
}

build_dmg() {
    local src=$1 out=$2
    local stage="$work/dmg-stage"
    local mnt="$work/dmg-mnt"
    local rw="$work/CodeAny.rw.dmg"
    mkdir -p "$stage" "$mnt" "$src/.background"

    /usr/bin/swift - "$stage/bg1x.png" "$stage/bg2x.png" <<'SWIFT'
import AppKit
import CoreGraphics
import Foundation

func render(scale: CGFloat, to path: String) throws {
    let width: CGFloat = 540
    let height: CGFloat = 340
    let cs = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil,
        width: Int(width * scale),
        height: Int(height * scale),
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: cs,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fatalError("failed to create CGContext")
    }
    ctx.scaleBy(x: scale, y: scale)

    // Neutral light background that pairs cleanly with both icons.
    ctx.setFillColor(red: 0.965, green: 0.965, blue: 0.972, alpha: 1.0)
    ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))

    // Subtle drag-to-Applications arrow centered between (150, 158) and (390, 158).
    // CoreGraphics origin is bottom-left: y = height - 158 = 182.
    let cy: CGFloat = height - 158
    ctx.setStrokeColor(red: 0.60, green: 0.62, blue: 0.66, alpha: 1.0)
    ctx.setLineWidth(3.0)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.move(to: CGPoint(x: 248, y: cy))
    ctx.addLine(to: CGPoint(x: 292, y: cy))
    ctx.move(to: CGPoint(x: 278, y: cy + 13))
    ctx.addLine(to: CGPoint(x: 292, y: cy))
    ctx.addLine(to: CGPoint(x: 278, y: cy - 13))
    ctx.strokePath()

    guard let image = ctx.makeImage(),
          let png = NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:]) else {
        fatalError("failed to encode DMG background PNG")
    }
    try png.write(to: URL(fileURLWithPath: path))
}

try render(scale: 1, to: CommandLine.arguments[1])
try render(scale: 2, to: CommandLine.arguments[2])
SWIFT
    /usr/bin/tiffutil -cathidpicheck "$stage/bg1x.png" "$stage/bg2x.png" \
        -out "$src/.background/background.tiff" >/dev/null

    /usr/bin/hdiutil create -quiet -volname CodeAny -srcfolder "$src" \
        -fs HFS+ -format UDRW "$rw"
    /usr/bin/hdiutil attach -quiet -nobrowse -readwrite -mountpoint "$mnt" "$rw"
    local detached=0
    detach_dmg() {
        if [ "$detached" -eq 0 ]; then
            /usr/bin/hdiutil detach -quiet "$mnt" || /usr/bin/hdiutil detach -quiet -force "$mnt" || true
            detached=1
        fi
    }
    trap 'detach_dmg; rm -rf "$work"' EXIT

    python3 - "$mnt" "CodeAny" ".background/background.tiff" <<'PY'
import os
import plistlib
import struct
import sys

mnt, vol_name, rel_bg = sys.argv[1:4]
bg_path = os.path.join(mnt, rel_bg)
MAC_EPOCH_OFFSET = 2082844800

def make_alias_v2() -> bytes:
    st_file = os.stat(bg_path)
    st_parent = os.stat(os.path.dirname(bg_path))
    st_vol = os.stat(mnt)
    vol_ctime = int(getattr(st_vol, "st_birthtime", st_vol.st_ctime)) + MAC_EPOCH_OFFSET
    file_ctime = int(getattr(st_file, "st_birthtime", st_file.st_ctime)) + MAC_EPOCH_OFFSET
    parent_cnid = st_parent.st_ino & 0xFFFFFFFF
    file_cnid = st_file.st_ino & 0xFFFFFFFF
    filename = os.path.basename(bg_path)
    foldername = os.path.basename(os.path.dirname(bg_path))

    vol_b = vol_name.encode("mac_roman")[:27]
    vol_pascal = bytes([len(vol_b)]) + vol_b + b"\x00" * (27 - len(vol_b))
    file_b = filename.encode("mac_roman")[:63]
    file_pascal = bytes([len(file_b)]) + file_b + b"\x00" * (63 - len(file_b))

    def tag(code: int, payload: bytes) -> bytes:
        pad = b"\x00" if len(payload) % 2 else b""
        return struct.pack(">hH", code, len(payload)) + payload + pad

    carbon_path = f"{vol_name}:{rel_bg.replace('/', ':')}".encode("mac_roman")
    extras = b"".join([
        tag(0, foldername.encode("mac_roman")),
        tag(1, struct.pack(">I", parent_cnid)),
        tag(2, carbon_path),
        tag(14, struct.pack(">H", len(filename)) + filename.encode("utf-16-be")),
        tag(15, struct.pack(">H", len(vol_name)) + vol_name.encode("utf-16-be")),
        tag(18, ("/" + rel_bg.lstrip("/")).encode("utf-8")),
        tag(19, f"/Volumes/{vol_name}".encode("utf-8")),
        struct.pack(">hH", -1, 0),
    ])
    header = struct.pack(
        ">4sHHH28sI2sHI64sII4s4shhIH10s",
        b"\x00\x00\x00\x00",
        150 + len(extras),
        2,
        0,
        vol_pascal,
        vol_ctime & 0xFFFFFFFF,
        b"H+",
        5,
        parent_cnid,
        file_pascal,
        file_cnid,
        file_ctime & 0xFFFFFFFF,
        b"\x00\x00\x00\x00",
        b"\x00\x00\x00\x00",
        -1,
        -1,
        0x00000D02,
        0,
        b"\x00" * 10,
    )
    return header + extras

def encode_record(name: str, fourcc: bytes, dtype: bytes, value: bytes) -> bytes:
    u16 = name.encode("utf-16-be")
    body = struct.pack(">I", len(u16) // 2) + u16 + fourcc + dtype
    if dtype == b"blob":
        body += struct.pack(">I", len(value)) + value
    else:
        body += value
    return body

def write_ds_store(path: str, records: list[tuple[str, bytes, bytes, bytes]]) -> None:
    records = sorted(records, key=lambda r: (r[0].lower(), r[1]))
    leaf = bytearray(0x1000)
    payload = struct.pack(">II", 0, len(records)) + b"".join(encode_record(*r) for r in records)
    assert len(payload) <= len(leaf), "DS_Store leaf page overflow"
    leaf[:len(payload)] = payload

    dsdb = bytearray(32)
    dsdb[:20] = struct.pack(">IIIII", 2, 0, len(records), 1, 0x1000)

    # Buddy layout over 0x2000 bytes (relative to file byte 4):
    #   0x0000..0x0020: Bud1 header
    #   0x0020..0x0040: block 1 (DSDB, 2^5)
    #   0x0040..0x0800: free blocks 2^6, 2^7, 2^8, 2^9, 2^10
    #   0x0800..0x1000: block 0 (allocator root, 2^11)
    #   0x1000..0x2000: block 2 (B-tree leaf, 2^12)
    root = bytearray(0x800)
    offsets = [0x0800 | 11, 0x0020 | 5, 0x1000 | 12]
    offsets += [0] * (256 - len(offsets))
    root_parts = [
        struct.pack(">II", 3, 0),
        struct.pack(">256I", *offsets),
        struct.pack(">IB", 1, 4) + b"DSDB" + struct.pack(">I", 1),
    ]
    free_by_order = {6: [0x0040], 7: [0x0080], 8: [0x0100], 9: [0x0200], 10: [0x0400]}
    for order in range(32):
        entries = free_by_order.get(order, [])
        root_parts.append(struct.pack(">I", len(entries)))
        if entries:
            root_parts.append(struct.pack(f">{len(entries)}I", *entries))
    root_blob = b"".join(root_parts)
    assert len(root_blob) <= len(root)
    root[:len(root_blob)] = root_blob

    buf = bytearray(4 + 0x2000)
    buf[0:4] = struct.pack(">I", 1)
    buf[4:36] = struct.pack(">4sIII16s", b"Bud1", 0x0800, 0x0800, 0x0800, b"\x00" * 16)
    buf[4 + 0x0020:4 + 0x0040] = dsdb
    buf[4 + 0x0800:4 + 0x1000] = root
    buf[4 + 0x1000:4 + 0x2000] = leaf
    with open(path, "wb") as f:
        f.write(buf)

bwsp = plistlib.dumps(
    {
        "ContainerShowSidebar": False,
        "ShowPathbar": False,
        "ShowSidebar": False,
        "ShowStatusBar": False,
        "ShowTabView": False,
        "ShowToolbar": False,
        "WindowBounds": "{{200, 120}, {540, 368}}",
    },
    fmt=plistlib.FMT_BINARY,
)
icvp = plistlib.dumps(
    {
        "arrangeBy": "none",
        "backgroundColorBlue": 0.972,
        "backgroundColorGreen": 0.965,
        "backgroundColorRed": 0.965,
        "backgroundImageAlias": make_alias_v2(),
        "backgroundType": 2,
        "gridOffsetX": 0.0,
        "gridOffsetY": 0.0,
        "gridSpacing": 100.0,
        "iconSize": 104.0,
        "labelOnBottom": True,
        "showIconPreview": True,
        "showItemInfo": False,
        "textSize": 13.0,
        "viewOptionsVersion": 1,
    },
    fmt=plistlib.FMT_BINARY,
)

write_ds_store(
    os.path.join(mnt, ".DS_Store"),
    [
        (".", b"bwsp", b"blob", bwsp),
        (".", b"icvp", b"blob", icvp),
        (".", b"vstl", b"type", b"icnv"),
        ("CodeAny.app", b"Iloc", b"blob", struct.pack(">II8x", 150, 158)),
        ("Applications", b"Iloc", b"blob", struct.pack(">II8x", 390, 158)),
    ],
)
PY
    sync
    detach_dmg
    trap 'rm -rf "$work"' EXIT

    /usr/bin/hdiutil convert -quiet "$rw" -format UDZO -imagekey zlib-level=9 -o "$out"
}

submit_notarization() {
    local result status submission
    local -a credentials=(--keychain-profile "$2")
    if [ -n "${CODEANY_NOTARY_KEYCHAIN:-}" ]; then
        credentials+=(--keychain "$CODEANY_NOTARY_KEYCHAIN")
    fi
    result=$(/usr/bin/xcrun notarytool submit "$1" "${credentials[@]}" --wait --output-format json)
    status=$(printf '%s' "$result" | /usr/bin/plutil -extract status raw -)
    submission=$(printf '%s' "$result" | /usr/bin/plutil -extract id raw -)
    echo "Apple notarization $status ($submission)"
    if [ "$status" != Accepted ]; then
        /usr/bin/xcrun notarytool log "$submission" "${credentials[@]}" >&2
        fail 'Apple declined notarization'
    fi
}

publish() {
    [ -f "$DIST/$APPCAST" ] && [ -f "$DIST/$ZIP" ] && [ -f "$DIST/$DMG" ] || \
        fail "run make release-package first ($DIST, $ARCH)"
    ensure_sparkle
    sparkle_credentials
    local work status live_status artifact type url signature lock
    work=$(mktemp -d "$RELEASES/.publish.XXXXXX")
    lock="$RELEASES/.publish.lock"
    (
        trap 'rm -rf "$work"' EXIT
        mkdir "$lock" || fail 'another publish is running on this Mac'
        trap 'rmdir "$lock"; rm -rf "$work"' EXIT
        if [ -n "${CODEANY_WRANGLER:-}" ]; then
            wrangler=("$CODEANY_WRANGLER" --cwd "$work")
        else
            wrangler=(npx --yes wrangler@4.154.0 --cwd "$work")
        fi
        # Validate the candidate and reject an older feed before touching R2.
        live_status=$(curl -sS --retry 3 -H 'Cache-Control: no-cache' -o "$work/live.xml" \
            -w '%{http_code}' "$CDN/$APPCAST")
        case $live_status in
            200|404) ;;
            *) fail "cannot check the live $APPCAST (HTTP $live_status)" ;;
        esac
        signature=$(python3 - "$VERSION" "$CDN/releases/$VERSION/$ZIP" "$DIST/$ZIP" \
            "$DIST/$APPCAST" "$work/live.xml" "$live_status" <<'PY'
import sys
from pathlib import Path
from xml.etree import ElementTree

version, url, archive, candidate, live, status = sys.argv[1:]
sparkle = '{http://www.andymatuschak.org/xml-namespaces/sparkle}'
item = ElementTree.parse(candidate).find('channel/item')
enclosure = item.find('enclosure')
if (item.findtext(sparkle + 'version') != version or enclosure.get('url') != url
        or not enclosure.get(sparkle + 'edSignature')
        or enclosure.get('length') != str(Path(archive).stat().st_size)):
    sys.exit('The appcast does not match the packaged update')
if status == '200':
    versions = [tuple(map(int, value.text.split('.')))
                for value in ElementTree.parse(live).findall('channel/item/' + sparkle + 'version')]
    if not versions or max(versions) > tuple(map(int, version.split('.'))):
        sys.exit('The live appcast is invalid or newer than this package')
    if max(versions) == tuple(map(int, version.split('.'))) and Path(live).read_bytes() != Path(candidate).read_bytes():
        sys.exit('This version already has a different published appcast')
print(enclosure.get(sparkle + 'edSignature'))
PY
        )
        "$SDK/bin/sign_update" --verify "${sparkle_args[@]}" "$DIST/$APPCAST"
        "$SDK/bin/sign_update" --verify "${sparkle_args[@]}" "$DIST/$ZIP" "$signature"
        /usr/bin/codesign --verify --strict -R="anchor apple generic and certificate leaf[subject.OU] = \"$TEAM_ID\"" "$DIST/$DMG"
        /usr/bin/xcrun stapler validate "$DIST/$DMG"
        for artifact in "$ZIP" "$DMG"; do
            case $artifact in
                *.zip) type=application/zip ;;
                *.dmg) type=application/x-apple-diskimage ;;
            esac
            url="$CDN/releases/$VERSION/$artifact"
            status=$(curl -sS --retry 3 -o "$work/artifact" -w '%{http_code}' "$url?release-check=$$")
            case $status in
                404)
                    "${wrangler[@]}" r2 object put "$BUCKET/releases/$VERSION/$artifact" --remote \
                        --file "$DIST/$artifact" --content-type "$type" \
                        --cache-control 'public, max-age=31536000, immutable'
                    curl -fsS --retry 3 -o "$work/artifact" "$url?release-verify=$$"
                    ;;
                200) ;;
                *) fail "cannot check $artifact (HTTP $status)" ;;
            esac
            cmp -s "$DIST/$artifact" "$work/artifact" || fail "CDN has different bytes for $artifact"
        done
        if [ "$live_status" != 200 ] || ! cmp -s "$DIST/$APPCAST" "$work/live.xml"; then
            "${wrangler[@]}" r2 object put "$BUCKET/$APPCAST" --remote \
                --file "$DIST/$APPCAST" --content-type 'application/rss+xml; charset=utf-8' \
                --cache-control 'no-cache, max-age=0, must-revalidate'
        fi
        curl -fsS --retry 3 -H 'Cache-Control: no-cache' -o "$work/live.xml" "$CDN/$APPCAST"
        cmp -s "$DIST/$APPCAST" "$work/live.xml" || fail "live $APPCAST does not match the release"
        echo "Published $CDN/releases/$VERSION/$DMG"
    )
}

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Cargo.toml version must use MAJOR.MINOR.PATCH'
case ${1:-} in
    package) package ;;
    publish) publish ;;
    *) fail 'usage: scripts/release-mac.sh {package|publish}' ;;
esac
