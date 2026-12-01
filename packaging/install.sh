#!/bin/sh
# Install CodeAny for a server (no windows): `codeany serve`, the thread
# commands and `codeany mcp`.
#
#   curl -fsSL https://cdn.codeany.ai/install.sh | sh
#   sh install.sh --connect    also start the service and claim the invitation on stdin
#
# CODEANY_INSTALL_DIR: where `codeany` goes (default ~/.local/bin).
# CODEANY_VERSION: a version to install instead of the latest.
set -eu

CDN=${CODEANY_CDN:-https://cdn.codeany.ai}
DIR=${CODEANY_INSTALL_DIR:-$HOME/.local/bin}

fail() { echo "codeany: $*" >&2; exit 1; }

connect=false
if [ "$#" -gt 0 ]; then
    [ "$#" -eq 1 ] && [ "$1" = --connect ] || fail "usage: sh install.sh [--connect]"
    connect=true
fi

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

tar -xzf "$tmp/codeany.tar.gz" -C "$tmp" codeany
mkdir -p "$DIR"
# Rename on the same file system so a running service retains its executable.
bin="$DIR/codeany"
if [ ! -x "$bin" ] || ! cmp -s "$tmp/codeany" "$bin"; then
    stage=$(mktemp "$DIR/.codeany.XXXXXX")
    trap 'rm -rf "$tmp"; rm -f "$stage"' EXIT
    cp "$tmp/codeany" "$stage"
    chmod 755 "$stage"
    [ "$("$stage" --version </dev/null)" = "codeany $version" ] || fail "the package does not contain CodeAny $version for $target"
    mv -f "$stage" "$bin"
fi
echo "Installed $bin ($version)"

case ":$PATH:" in
    *":$DIR:"*) ;;
    *) echo "Add $DIR to your PATH, e.g.: echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile" ;;
esac

if "$connect"; then
    # Minimal Linux hosts may have no user service manager. Distinguish that
    # case from permission or unit errors, which service install must report.
    no_user_systemd() {
        [ "$os" = linux ] || return 1
        command -v systemctl >/dev/null && [ -d /run/systemd/system ] || return 0
        error=$(LC_ALL=C systemctl --user show-environment </dev/null 2>&1 >/dev/null) && return 1
        case "$error" in
            "Failed to connect to "*"No medium found"|"Failed to connect to "*"No such file or directory"|*"\$DBUS_SESSION_BUS_ADDRESS and \$XDG_RUNTIME_DIR not defined"*) return 0 ;;
        esac
        return 1
    }
    if no_user_systemd; then
        echo "User systemd is unavailable. CodeAny will run in the background for this boot. Run this installer again after a reboot, or enable a user service manager." >&2
        if ! "$bin" service probe </dev/null >/dev/null 2>&1; then
            data=${CODEANY_HOME:-$HOME/.codeany}
            (umask 077; mkdir -p "$data"; nohup "$bin" serve </dev/null >>"$data/serve.log" 2>&1 &)
        fi
    else
        "$bin" service install </dev/null
    fi
    attempts=0
    until "$bin" service probe </dev/null >/dev/null 2>&1; do
        attempts=$((attempts + 1))
        [ "$attempts" -lt 60 ] || fail "the CodeAny service did not become ready; check its logs and retry the connection command"
        sleep 1
    done
    "$bin" service enroll >/dev/null || fail "could not connect this server; check the error above and use a new command from Settings → Devices if the invitation expired"
    echo "Connected. This server will appear in Settings → Devices in CodeAny."
    exit 0
fi

cat <<EOF

Next:
  codeany service install          keep CodeAny running here, also after a reboot
  codeany pair <authorization code>
                                   connect it to your computer: copy the code in the
                                   CodeAny app (Settings → Devices), then accept it there
  codeany threads                  the threads here; \`codeany --help\` for more

Coding agents (Claude Code, Codex, …) run as this user: install and sign in to them here.
EOF
