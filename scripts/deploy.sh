#!/usr/bin/env bash
# Deploys pino-works-server to the production host (cucum-ubu24) as a systemd user service.
#
#   scripts/deploy.sh                 # deploy the latest release and restart
#   scripts/deploy.sh v0.1.0          # deploy a given tag
#   scripts/deploy.sh --migrate       # first time only: take over disnans.service and offsave.service
#   scripts/deploy.sh --check-disnans-smb  # stage and validate the Disnans Samba files without applying them
#
# The server is not built here: the host downloads the release asset built by
# .github/workflows/release.yml (ubuntu-22.04).
#
# --migrate stops and disables the old disnans/offsave services and copies their data into
# ~/pino-works-server/data/{disnans,offsave}. The old directories are left as they were (rollback).
# The legacy listeners keep the old addresses working (disnans :8080 and 127.0.0.1:8080 for
# Tailscale Serve's /dav, offsave :8090), so the current apps keep working.
set -euo pipefail

HOST="${PINO_HOST:-cucum-ubu24}"
REMOTE_DIR="${PINO_REMOTE_DIR:-pino-works-server}" # relative to the remote home
PORT="${PINO_PORT:-8100}"
REPO="${PINO_REPO:-3pino/pino-works-server}"
ASSET=pino-works-server_linux-x64
# The old services (taken over by --migrate)
OLD_DISNANS_DIR=disnans
OLD_OFFSAVE_DIR=offsave
LEGACY_DISNANS_PORT=8080
LEGACY_OFFSAVE_PORT=8090

MIGRATE=0
CHECK_SAMBA=0
TAG=""
for arg in "$@"; do
  case "$arg" in
    --migrate) MIGRATE=1 ;;
    --check-disnans-smb) CHECK_SAMBA=1 ;;
    -h | --help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    v*) TAG="$arg" ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }

if [[ $CHECK_SAMBA == 1 ]]; then
  if [[ $MIGRATE != 0 || -n $TAG ]]; then
    echo '--check-disnans-smb cannot be combined with a deployment' >&2
    exit 2
  fi
  samba=$(cd "$(dirname "$0")/../samba" && pwd)
  stage=$(ssh "$HOST" 'umask 077; mktemp -d "$HOME/.local/state/disnans-samba.XXXXXXXX"')
  scp -- "$samba/pinohub-share.conf" "$samba/storage-ready.sh" "$samba/check-config.sh" \
    "$samba/rehearse-access.sh" "$samba/install.sh" "$HOST:$stage/"
  ssh "$HOST" bash "$stage/check-config.sh"
  printf 'Staged for inspection: %s:%s\n' "$HOST" "$stage"
  exit 0
fi

if [[ -z $TAG ]]; then
  TAG="$(gh release view --repo "$REPO" --json tagName -q .tagName)"
fi
URL="https://github.com/$REPO/releases/download/$TAG"
step "release: $TAG"
if ! curl -sfIL -o /dev/null "$URL/$ASSET"; then
  echo "$TAG has no $ASSET yet (wait for the Release workflow)" >&2
  exit 1
fi

step "connecting to $HOST"
REMOTE_IP="$(ssh "$HOST" 'tailscale ip -4 | head -1')"
[[ -n $REMOTE_IP ]] || { echo "cannot find the Tailscale IP of $HOST" >&2; exit 1; }
echo "host: $HOST ($REMOTE_IP:$PORT)"

if [[ $MIGRATE == 0 ]] && ! ssh "$HOST" "test -d ~/$REMOTE_DIR/data/disnans"; then
  echo "no data on $HOST yet; the first deploy needs --migrate" >&2
  exit 1
fi

step "downloading, installing and restarting"
ssh "$HOST" bash -s -- "$REMOTE_DIR" "$REMOTE_IP" "$PORT" "$URL" "$ASSET" "$MIGRATE" \
  "$OLD_DISNANS_DIR" "$OLD_OFFSAVE_DIR" "$LEGACY_DISNANS_PORT" "$LEGACY_OFFSAVE_PORT" <<'REMOTE'
set -euo pipefail
dir="$HOME/$1"; ip="$2"; port="$3"; url="$4"; asset="$5"; migrate="$6"
old_disnans="$HOME/$7"; old_offsave="$HOME/$8"; legacy_disnans="$9"; legacy_offsave="${10}"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -sfL -o "$tmp/$asset" "$url/$asset"
curl -sfL -o "$tmp/$asset.sha256" "$url/$asset.sha256"
(cd "$tmp" && sha256sum -c --quiet "$asset.sha256")
chmod +x "$tmp/$asset"
"$tmp/$asset" --version

mkdir -p "$dir/bin" "$dir/data"

if [ "$migrate" = 1 ]; then
  if [ -e "$dir/data/disnans" ] || [ -e "$dir/data/offsave" ]; then
    echo "$dir/data already has app data; not overwriting (remove it to migrate again)" >&2
    exit 1
  fi
  echo "stopping the old services"
  systemctl --user stop pino-works-server.service 2>/dev/null || true
  systemctl --user disable --now disnans.service offsave.service 2>/dev/null || true
  # The stopped servers have closed their DBs; copy everything, keeping hard links (backups)
  echo "copying $old_disnans/data -> $dir/data/disnans"
  cp -a "$old_disnans/data" "$dir/data/disnans"
  echo "copying $old_offsave/data -> $dir/data/offsave"
  cp -a "$old_offsave/data" "$dir/data/offsave"
fi

unit="$HOME/.config/systemd/user/pino-works-server.service"
mkdir -p "$(dirname "$unit")"
cat >"$unit" <<UNIT
[Unit]
Description=3pino Works Server
After=network-online.target tailscaled.service

[Service]
ExecStart=$dir/bin/pino-works-server
Environment=PINO_DATA_DIR=$dir/data
Environment=PINO_BIND=$ip:$port
Environment=PINO_LOCAL_BIND=127.0.0.1:$port
Environment=PINO_AUTO_UPDATE=1
Environment=PINO_LEGACY_DISNANS_BIND=$ip:$legacy_disnans,127.0.0.1:$legacy_disnans
Environment=PINO_LEGACY_OFFSAVE_BIND=$ip:$legacy_offsave
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user stop pino-works-server.service 2>/dev/null || true
install -m 755 "$tmp/$asset" "$dir/bin/pino-works-server"
systemctl --user enable pino-works-server.service >/dev/null 2>&1
systemctl --user restart pino-works-server.service
REMOTE

step "checking the response"
check() {
  local url="$1" code=000
  for _ in $(seq 1 20); do
    code="$(curl -s -o /dev/null -w '%{http_code}' "$url" || true)"
    [[ $code == 200 ]] && break
    sleep 1
  done
  echo "$code $url"
  [[ $code == 200 ]]
}
ok=1
check "http://$REMOTE_IP:$PORT/api/health" || ok=0
check "http://$REMOTE_IP:$PORT/disnans/api/health" || ok=0
check "http://$REMOTE_IP:$LEGACY_DISNANS_PORT/api/health" || ok=0
if [[ $ok != 1 ]]; then
  echo "no answer. logs: ssh $HOST journalctl --user -u pino-works-server -n 50" >&2
  exit 1
fi
echo "OK: http://$REMOTE_IP:$PORT (logs: ssh $HOST journalctl --user -u pino-works-server -f)"
