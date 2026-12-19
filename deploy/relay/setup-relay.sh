#!/usr/bin/env bash
# One-time setup/update for the Beacon public relay on the Ubuntu VM.
# Run as root from the folder containing relayd.py:
#   sudo bash setup-relay.sh
#
# Installs relayd.py, creates the unprivileged `llm-relay` user, a self-signed
# TLS certificate for the pinned tunnel (if missing) and the shared token (if
# missing), and a hardened systemd unit. Only the certificate PIN is printed —
# never the token itself.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
INSTALL_DIR=/usr/local/lib/llm-relay
ETC=/etc/llm-relay
SERVICE_USER=llm-relay

if [ "$(id -u)" -ne 0 ]; then
  echo "run as root (sudo bash setup-relay.sh)" >&2
  exit 1
fi

# Stop the old WireGuard/HAProxy stack if present (no longer needed).
systemctl disable --now haproxy 2>/dev/null || true
systemctl disable --now wg-quick@wg0 2>/dev/null || true
systemctl disable --now caddy 2>/dev/null || true

# Unprivileged service account.
if ! id -u "$SERVICE_USER" >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin "$SERVICE_USER"
fi

mkdir -p "$INSTALL_DIR" "$ETC"
install -m 0755 "$HERE/relayd.py" "$INSTALL_DIR/relayd.py"

# ---------------------------------------------------------------- token
if [ ! -s "$ETC/token" ]; then
  (umask 077; openssl rand -hex 24 > "$ETC/token")
  echo "[i] generated new tunnel token in $ETC/token"
fi
TOKLEN="$(tr -d '[:space:]' < "$ETC/token" | wc -c)"
if [ "$TOKLEN" -lt 24 ]; then
  echo "[!] existing token in $ETC/token is too short; generating a new one"
  (umask 077; openssl rand -hex 24 > "$ETC/token")
fi
chown "$SERVICE_USER:$SERVICE_USER" "$ETC/token"
chmod 600 "$ETC/token"

# ---------------------------------------------------------------- TLS certificate (pinned by Beacon)
if [ ! -s "$ETC/cert.pem" ] || [ ! -s "$ETC/key.pem" ]; then
  echo "[i] generating self-signed relay TLS certificate (10 years)"
  (umask 077; openssl req -x509 -newkey rsa:2048 -nodes \
      -keyout "$ETC/key.pem" -out "$ETC/cert.pem" -days 3650 \
      -subj "/CN=beacon-relay" >/dev/null 2>&1)
fi
# certificate: world-readable; private key: service user only
chown "root:$SERVICE_USER" "$ETC/cert.pem"
chmod 644 "$ETC/cert.pem"
chown "$SERVICE_USER:$SERVICE_USER" "$ETC/key.pem"
chmod 600 "$ETC/key.pem"
chown "root:$SERVICE_USER" "$ETC"
chmod 750 "$ETC"

# ---------------------------------------------------------------- systemd unit
VM_IP="${VM_IP:-$(curl -s --max-time 3 ifconfig.me 2>/dev/null)}"
if [ -z "$VM_IP" ]; then
  echo "[!] could not detect the public IP; re-run with VM_IP=<your.public.ip>"
  exit 1
fi
REDIRECT_HOST="${REDIRECT_HOST:-llm.${VM_IP}.sslip.io}"

cat > /etc/systemd/system/llm-relay.service <<UNIT
[Unit]
Description=Beacon LLM public relay (pinned TLS tunnel)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
Group=$SERVICE_USER
Environment=PYTHONDONTWRITEBYTECODE=1
ExecStart=/usr/bin/python3 -B $INSTALL_DIR/relayd.py \\
    --token-file $ETC/token \\
    --cert $ETC/cert.pem --key $ETC/key.pem \\
    --tunnel-port 80 --http-port 80 --https-port 443 \\
    --redirect-host $REDIRECT_HOST
Restart=always
RestartSec=2

# Hardening: only CAP_NET_BIND_SERVICE to bind 80/443.
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_INET AF_INET6
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
MemoryMax=256M
LimitNOFILE=4096

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable llm-relay.service
systemctl restart llm-relay.service
sleep 1
systemctl --no-pager --lines=5 status llm-relay.service || true

# Best-effort local firewall (only 80/443 are needed).
if command -v ufw >/dev/null 2>&1; then
  ufw allow 80/tcp >/dev/null 2>&1 || true
  ufw allow 443/tcp >/dev/null 2>&1 || true
fi

PIN="$(openssl x509 -in "$ETC/cert.pem" -outform der | sha256sum | cut -d' ' -f1)"
echo
echo "=== Beacon public access settings ==="
echo "Host:             $VM_IP"
echo "Tunnel port:      80 (shared with the HTTP → HTTPS redirect; TLS required)"
echo "Certificate pin:  $PIN"
echo "Read the token:   sudo cat $ETC/token"
echo "Public domain:    $REDIRECT_HOST"
echo
echo "Paste the host, port, token and certificate pin into Beacon's"
echo "'Public access' card (or state/gateway/relay.json as pin_sha256)."
echo "Uses only the existing public ports 80/443 — no new firewall rule needed."
