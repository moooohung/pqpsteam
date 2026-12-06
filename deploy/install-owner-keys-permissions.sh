#!/usr/bin/env bash
set -euo pipefail

getent group pqpsteam-owner-keys >/dev/null || groupadd --system pqpsteam-owner-keys
usermod -aG pqpsteam-owner-keys asf
usermod -aG pqpsteam-owner-keys avr-dashboard
install -d -o asf -g pqpsteam-owner-keys -m 2750 /var/lib/pqpsteam-owner-keys
install -d -o avr-dashboard -g pqpsteam-owner-keys -m 2750 /var/lib/pqpsteam-owner-keys/commands
install -d -m 0755 /etc/systemd/system/pqpsteam.service.d
cat > /etc/systemd/system/pqpsteam.service.d/70-owner-keys.conf <<'UNIT'
[Service]
SupplementaryGroups=taskbot pqpsteam-owner-keys
ReadWritePaths=-/var/lib/pqpsteam-owner-keys
ProtectSystem=strict
UNIT
systemctl daemon-reload
