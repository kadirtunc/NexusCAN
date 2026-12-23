#!/usr/bin/env bash
# Build the headless `nexuscan` agent for a BeagleBone (armv7, static musl), copy it over SSH,
# attach to an already-up CAN interface and (re)start the agent as a transient systemd unit serving
# `wss://<host>:$PORT/ws/live` (desktop, default 8080) and the browser web UI on
# `https://<host>:$WEB_PORT/` (default 8081) (contract remote-device-v1 §2, §5).
#
#   scripts/hil/deploy_agent_bbb.sh ubuntu@192.168.1.135            # attach to existing can0
#   IFACE=can1 scripts/hil/deploy_agent_bbb.sh debian@beaglebone.local
#   SSHPASS=temppwd scripts/hil/deploy_agent_bbb.sh ubuntu@...      # password login via sshpass
#   LISTEN_ONLY=true scripts/hil/deploy_agent_bbb.sh ubuntu@...     # lock agent TX without changing the controller mode
#   ALLOW_REMOTE_TX=true scripts/hil/deploy_agent_bbb.sh ubuntu@...  # a direct desktop client may arm TX
#   PORT=9000 WEB_PORT=9001 scripts/hil/deploy_agent_bbb.sh ubuntu@... # wss (desktop) / https (browser) ports
#
# Prints the web token and TLS fingerprint to paste into the desktop "Remote agent (direct)" profile.
# The token is kept on the device in /etc/nexuscan/web-token (0600) and reused on later deploys.
set -euo pipefail

TARGET_HOST="${1:?usage: $0 user@host}"
IFACE="${IFACE:-can0}"
BITRATE="${BITRATE:-500000}"
PORT="${PORT:-8080}"
WEB_PORT="${WEB_PORT:-8081}"
LISTEN_ONLY="${LISTEN_ONLY:-false}"
ALLOW_REMOTE_TX="${ALLOW_REMOTE_TX:-false}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TRIPLE=armv7-unknown-linux-musleabihf
BIN="$ROOT/target-bbb/$TRIPLE/release/nexuscan"

ssh_() { if [ -n "${SSHPASS:-}" ]; then sshpass -e ssh "$@"; else ssh "$@"; fi; }
scp_() { if [ -n "${SSHPASS:-}" ]; then sshpass -e scp "$@"; else scp "$@"; fi; }

if [ "${SKIP_BUILD:-0}" != 1 ]; then
  echo "[1/3] building nexuscan for $TRIPLE (docker)"
  docker run --rm -v "$ROOT":/src -v "$HOME/.cargo/registry":/root/.cargo/registry -w /src \
    -e CARGO_TARGET_DIR=/src/target-bbb ghcr.io/rust-cross/rust-musl-cross:armv7-musleabihf \
    bash -c "rustup target add $TRIPLE >/dev/null 2>&1; cargo build -q --release -p nexus-cli --target $TRIPLE"
fi
[ -x "$BIN" ] || { echo "missing $BIN" >&2; exit 1; }

echo "[2/3] copying to $TARGET_HOST"
[ "${SKIP_COPY:-0}" = 1 ] || scp_ -q "$BIN" "$TARGET_HOST:/tmp/nexuscan"  # SKIP_COPY=1: binary already in /tmp

echo "[3/3] installing + attaching agent to $IFACE"
# Upload the setup script, then run it as root with one `sudo -S` (no TTY needed; password on stdin).
SUDOPW="${SSHPASS:-}"
[ -n "$SUDOPW" ] || { read -rsp "sudo password for $TARGET_HOST: " SUDOPW; echo; }
ssh_ "$TARGET_HOST" "cat > /tmp/nexuscan-deploy.sh" <<'REMOTE'
set -euo pipefail
s() { "$@"; }
if [[ -z "$(ip link show dev "$IFACE" up)" ]]; then
  echo "SocketCAN interface '$IFACE' must already be up." >&2
  exit 1
fi
s install -m 0755 /tmp/nexuscan /usr/local/bin/nexuscan
s mkdir -p /etc/nexuscan /var/lib/nexuscan/web-tls
if ! s test -s /etc/nexuscan/web-token; then
  head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' | s tee /etc/nexuscan/web-token >/dev/null
  s chmod 600 /etc/nexuscan/web-token
fi
TOKEN="$(s cat /etc/nexuscan/web-token)"
s tee /etc/nexuscan/agent.toml >/dev/null <<TOML
[agent]
name = "$(hostname)-$IFACE"
[can]
interface = "$IFACE"
bitrate = $BITRATE
enable_fd = false
listen_only = $LISTEN_ONLY
allow_remote_tx = $ALLOW_REMOTE_TX
[web]
enabled = true
bind = "0.0.0.0:$WEB_PORT"
ws_bind = "0.0.0.0:$PORT"
tls_dir = "/var/lib/nexuscan/web-tls"
TOML
s systemctl stop nexuscan-agent 2>/dev/null || true
s systemctl reset-failed nexuscan-agent 2>/dev/null || true
s systemd-run --unit nexuscan-agent --setenv=NEXUSCAN_WEB_TOKEN="$TOKEN" \
  /usr/local/bin/nexuscan agent run --config /etc/nexuscan/agent.toml >/dev/null
sleep 3
FP="$(s journalctl -u nexuscan-agent -n 50 --no-pager -o cat | grep -o 'TLS fingerprint (SHA-256): .*' | tail -1)"
s systemctl is-active nexuscan-agent
echo
echo "== Desktop profile: Remote agent (direct) =="
for ip in $(hostname -I); do
  echo "  host:  $ip:$PORT   (wss, desktop profile)"
  echo "  web:   https://$ip:$WEB_PORT/#token=$TOKEN   (browser, self-signed cert: accept the warning)"
done
echo "  token: $TOKEN"
echo "  $FP"
echo "  logs:  sudo journalctl -fu nexuscan-agent"
REMOTE
printf '%s\n' "$SUDOPW" | ssh_ "$TARGET_HOST" \
  "sudo -S -p '' env IFACE='$IFACE' BITRATE='$BITRATE' PORT='$PORT' WEB_PORT='$WEB_PORT' LISTEN_ONLY='$LISTEN_ONLY' ALLOW_REMOTE_TX='$ALLOW_REMOTE_TX' bash /tmp/nexuscan-deploy.sh; rm -f /tmp/nexuscan-deploy.sh"
