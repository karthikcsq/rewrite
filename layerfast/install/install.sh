#!/bin/bash
# Installs, updates or removes layerfast. Run as root.
#
#   install.sh [--builds] [--restart] [BINARY]
#   install.sh --uninstall [--restart]
#
# --builds   also speeds up `docker build`. Do not use it if your builds set
#            compression=zstd, compression=estargz or a compression-level,
#            because it makes those exports slower.
# --restart  restarts containerd and Docker, which a first install and a removal
#            need. Without live restore, Docker then stops its containers.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
builds= restart= remove= binary=
for a in "$@"; do
  case $a in
    --builds) builds=1 ;;
    --restart) restart=1 ;;
    --uninstall) remove=1 ;;
    -*) sed -n '2,/^set/{/^set/!p}' "$0"; exit 2 ;;
    *) binary=$a ;;
  esac
done
die() { echo "layerfast: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "run this as root"

main=/etc/containerd/config.toml
ours=/etc/containerd/conf.d/layerfast.toml
docker=/etc/systemd/system/docker.service.d/layerfast.conf
units=/etc/systemd/system
line='imports = ["/etc/containerd/conf.d/*.toml"] # added by layerfast'

restart_all() {
  systemctl daemon-reload
  if [ -z "$restart" ]; then
    echo "Now restart containerd and Docker, or run this again with --restart."
    return
  fi
  local had=
  if systemctl is-active -q docker; then had=1; systemctl stop docker.socket docker; fi
  systemctl restart containerd
  if [ -n "$had" ]; then systemctl start docker; fi
}

if [ -n "$remove" ]; then
  rm -f "$ours" "$docker"
  if [ -f "$main" ]; then sed -i '/# added by layerfast$/d' "$main"; fi
  if [ -z "$restart" ]; then
    # Containerd still asks layerfast until it restarts, so leave the service running.
    restart_all
    echo "After that, run this again with --uninstall --restart to remove the service."
    exit
  fi
  restart_all
  systemctl disable -q --now layerfast.socket layerfast.service 2>/dev/null || true
  rm -f $units/layerfast.{socket,service} /usr/local/bin/layerfast /usr/local/bin/layerfast.old
  systemctl daemon-reload
  echo "layerfast is removed."
  exit
fi

for b in "$here/layerfast" "$here/../target/release/layerfast"; do
  [ -n "$binary" ] || { [ ! -f "$b" ] || binary=$b; }
done
[ -n "$binary" ] || die "no binary found. Build it with cargo build --release, or name it"
"$binary" --version >/dev/null || die "$binary does not run here"
command -v containerd >/dev/null || die "containerd is not installed"
case $(containerd --version | awk '{print $3}') in
  v2.*|2.*) ;;
  *) die "containerd 2.x is needed, this is $(containerd --version)" ;;
esac
case $(uname -m) in
  x86_64) platform=linux/amd64 ;;
  aarch64) platform=linux/arm64 ;;
  *) die "no support for $(uname -m)" ;;
esac

# Where this containerd keeps its data and its socket.
config() { if [ -f "$main" ]; then containerd --config "$main" config dump; else containerd config default; fi; }
before=$(config 2>/dev/null) || die "containerd cannot read $main"
root=$(sed -n "s/^root = ['\"]\(.*\)['\"]$/\1/p" <<<"$before")
# Its section is [grpc] up to 2.3 and a plugin from 2.4.
address=$(sed -nE "/^ *\[(grpc|plugins\..io\.containerd\.server\.v1\.grpc.)\]/,/^ *\[/s/^ *address = ['\"](.+)['\"]$/\1/p" <<<"$before")
[ -n "$root" ] && [ -n "$address" ] || die "cannot find containerd's root and address"

new=$(mktemp -d)
trap 'rm -rf "$new"' EXIT
sed -e "s|linux/amd64|$platform|" -e "s|/run/containerd/containerd.sock|$address|" "$here/containerd.toml" >"$new/ours"
if [ -f "$main" ]; then cp -p "$main" "$new/main"; fi
if [ -f "$ours" ]; then cp -p "$ours" "$new/old"; fi
undo() {
  if [ -f "$new/main" ]; then cp -p "$new/main" "$main"; else rm -f "$main"; fi
  if [ -f "$new/old" ]; then cp -p "$new/old" "$ours"; else rm -f "$ours"; fi
  die "$1. containerd's configuration is as it was"
}

first=1
if grep -q 'proxy_plugins.*layerfast' "$main" 2>/dev/null; then
  first= # set up by hand, leave it alone
elif grep -qE '^[^#]*(diff-service|transfer\.v1\.local)' "$main" 2>/dev/null; then
  die "$main already sets the diff or transfer service. Merge $here/containerd.toml into it by hand and run this again"
else
  if [ -f "$ours" ]; then first=; fi
  mkdir -p "$(dirname "$ours")"
  cp "$new/ours" "$ours"
  reads() { config 2>/dev/null | grep -qE "default = \[['\"]layerfast['\"], ['\"]walking['\"]\]"; }
  # Newer versions read conf.d by themselves.
  if ! reads; then
    if [ ! -f "$main" ]; then
      printf 'version = 3\n%s\n' "$line" >"$main"
    elif ! grep -q '^imports' "$main"; then
      # Before the first table, or it would belong to that table.
      { echo "$line"; cat "$new/main"; } >"$main"
    fi
    reads || undo "containerd does not take up $ours. If $main has imports, add that file to them"
  fi
fi

# Keep the old binary, and never leave half a new one.
if [ -f /usr/local/bin/layerfast ]; then cp -p /usr/local/bin/layerfast /usr/local/bin/layerfast.old; fi
install -m755 "$binary" /usr/local/bin/layerfast.new
mv /usr/local/bin/layerfast.new /usr/local/bin/layerfast
install -m644 "$here/layerfast.socket" $units/
sed "s|layerfast serve$|layerfast serve --containerd $address --content $root/io.containerd.content.v1.content|" \
  "$here/layerfast.service" >$units/layerfast.service
systemctl daemon-reload
# A version without the socket unit holds the path itself.
if ! systemctl is-active -q layerfast.socket; then systemctl stop layerfast.service 2>/dev/null || true; fi
systemctl enable -q layerfast.socket layerfast.service
systemctl start layerfast.socket
systemctl restart layerfast.service
# Versions from before the socket unit delete the socket's file when they stop.
[ -S /run/layerfast/layerfast.sock ] || systemctl restart layerfast.socket layerfast.service

if [ -n "$builds" ] && [ ! -f "$docker" ]; then
  mkdir -p "$(dirname "$docker")"
  install -m644 "$here/docker.conf" "$docker"
  first=1
fi
echo "$(/usr/local/bin/layerfast --version) is installed."
if [ -n "$first" ]; then restart_all; fi
