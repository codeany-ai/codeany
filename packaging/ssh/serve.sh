# Sent over SSH by CodeAny. Arguments are the required version, CDN, and the
# unique upload name for this setup (a fallback when the server is offline).
set -eu
umask 077
want=$1
cdn=$2
root="$HOME/.codeany/remote"
upload="$root/$3"
export CODEANY_HOME="$HOME/.codeany"
info="$CODEANY_HOME/core.json"
bin="$root/codeany"
mkdir -p "$root"
newer() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    n = split(a, x, "."); m = split(b, y, "."); if (m > n) n = m
    for (i = 1; i <= n; i++) {
      if (x[i]+0 > y[i]+0) exit 0; if (x[i]+0 < y[i]+0) exit 1
    }
    exit 1
  }'
}
probe="$bin"
if [ ! -x "$probe" ]; then
  probe=$(command -v codeany 2>/dev/null || true)
  if [ -z "$probe" ] && [ -x /Applications/CodeAny.app/Contents/MacOS/codeany ]; then
    probe=/Applications/CodeAny.app/Contents/MacOS/codeany
  fi
fi
ready() {
  [ -r "$info" ] && [ -x "$probe" ] || return 1
  version=$("$probe" service probe 2>/dev/null) || return 1
  [ -n "$version" ] && ! newer "$want" "$version"
}
report() { printf 'CODEANY_CORE %s\n' "$(cat "$info")"; }
if ready; then report; exit 0; fi

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64|Linux-amd64) target=linux_x86_64 ;;
  Linux-aarch64|Linux-arm64) target=linux_aarch64 ;;
  Darwin-arm64|Darwin-aarch64) target=macos_aarch64 ;;
  Darwin-x86_64) target=macos_x86_64 ;;
  *) echo "CodeAny has no server build for $(uname -sm)" >&2; exit 1 ;;
esac
have=$("$bin" --version 2>/dev/null | awk '{print $2}')
if [ -z "$have" ] || newer "$want" "$have"; then
  tmp=$(mktemp -d "$root/.install.XXXXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  if [ -f "$upload" ]; then
    mv "$upload" "$tmp/package"
  else
    url="$cdn/releases/$want/codeany-server_${want}_${target}.tar.gz"
    fetch() {
      if command -v curl >/dev/null 2>&1; then curl -fsSL --connect-timeout 8 --max-time 180 "$1"
      else wget -q -T 20 -O - "$1"; fi
    }
    checksum() {
      if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi
    }
    expected=$(fetch "$url.sha256" 2>/dev/null | awk '{print $1}')
    if [ -z "$expected" ] || ! fetch "$url" > "$tmp/package" 2>/dev/null; then
      echo "CODEANY_NEED_UPLOAD $target"
      exit 0
    fi
    [ "$(checksum "$tmp/package" | awk '{print $1}')" = "$expected" ] || { echo "CodeAny package checksum mismatch" >&2; exit 1; }
  fi
  tar -xzf "$tmp/package" -C "$tmp" codeany
  [ "$("$tmp/codeany" --version)" = "codeany $want" ] || { echo "The CodeAny package is incompatible with this server" >&2; exit 1; }
  chmod 755 "$tmp/codeany"
  mv -f "$tmp/codeany" "$bin"
fi

# Only ask CodeAny itself to stop an older owner. Each serve also takes the
# profile lock, so racing starters cannot run a second engine.
probe="$bin"
if ready; then report; exit 0; fi
if old=$("$bin" service probe 2>/dev/null); then
  if newer "$want" "$old"; then
    "$bin" service stop >/dev/null
    i=0
    while "$bin" service probe >/dev/null 2>&1 && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done
  fi
fi
if command -v setsid >/dev/null 2>&1; then
  setsid nohup "$bin" serve >> "$root/serve.log" 2>&1 < /dev/null &
else
  nohup "$bin" serve >> "$root/serve.log" 2>&1 < /dev/null &
fi
i=0
while [ "$i" -lt 60 ]; do
  if ready; then report; exit 0; fi
  sleep 0.5
  i=$((i + 1))
done
echo "CodeAny did not start; see ~/.codeany/remote/serve.log on this server" >&2
exit 1
