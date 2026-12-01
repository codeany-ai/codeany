#!/bin/sh
# Install CodeAny for a server (no windows): `codeany serve`, the thread
# commands and `codeany mcp`.
#
#   curl -fsSL https://cdn.codeany.ai/install.sh | sh
#
# CODEANY_INSTALL_DIR: where `codeany` goes (default ~/.local/bin).
# CODEANY_VERSION: a version to install instead of the latest.
set -eu

CDN=${CODEANY_CDN:-https://cdn.codeany.ai}
DIR=${CODEANY_INSTALL_DIR:-$HOME/.local/bin}

fail() { echo "codeany: $*" >&2; exit 1; }

case $(uname -s) in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "this system ($(uname -s)) is not supported; on Windows, install the app" ;;
esac
case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "this processor ($(uname -m)) is not supported" ;;
esac
target="$os-$arch"

command -v curl >/dev/null || fail "curl is needed"
# Each line of latest.txt: `version <v>`, or `<target> <url> <sha256>`.
if [ -n "${CODEANY_VERSION:-}" ]; then
    version=$CODEANY_VERSION
    name="codeany-server_${version}_${os}_${arch}.tar.gz"
    url="$CDN/releases/$version/$name"
    sha=$(curl -fsSL "$url.sha256" | cut -d' ' -f1) || fail "no CodeAny $version for $target"
else
    index=$(curl -fsSL "$CDN/releases/server/latest.txt") || fail "cannot reach $CDN"
    version=$(printf '%s\n' "$index" | awk '$1 == "version" { print $2 }')
    line=$(printf '%s\n' "$index" | awk -v t="$target" '$1 == t { print $2, $3 }')
    [ -n "$line" ] || fail "no CodeAny for $target yet"
    url=${line% *}
    sha=${line#* }
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading CodeAny ${version} for ${target}…"
curl -fsSL "$url" -o "$tmp/codeany.tar.gz" || fail "download failed: $url"

if command -v sha256sum >/dev/null; then
    got=$(sha256sum "$tmp/codeany.tar.gz" | cut -d' ' -f1)
else
    got=$(shasum -a 256 "$tmp/codeany.tar.gz" | cut -d' ' -f1)
fi
[ "$got" = "$sha" ] || fail "the download is damaged (SHA-256 $got, expected $sha)"

tar -xzf "$tmp/codeany.tar.gz" -C "$tmp"
mkdir -p "$DIR"
# Rename on the same file system so a running service retains its executable.
stage=$(mktemp "$DIR/.codeany.XXXXXX")
trap 'rm -rf "$tmp"; rm -f "$stage"' EXIT
cp "$tmp/codeany" "$stage"
chmod 755 "$stage"
mv -f "$stage" "$DIR/codeany"
echo "Installed $DIR/codeany ($version)"

case ":$PATH:" in
    *":$DIR:"*) ;;
    *) echo "Add $DIR to your PATH, e.g.: echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile" ;;
esac

cat <<EOF

Next:
  codeany service install          keep CodeAny running here, also after a reboot
  codeany pair <authorization code>
                                   connect it to your computer: copy the code in the
                                   CodeAny app (Settings → Devices), then accept it there
  codeany threads                  the threads here; \`codeany --help\` for more

Coding agents (Claude Code, Codex, …) run as this user: install and sign in to them here.
EOF
