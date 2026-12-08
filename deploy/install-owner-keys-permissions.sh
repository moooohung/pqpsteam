#!/usr/bin/env bash
set -euo pipefail

getent group pqpsteam-owner-keys >/dev/null || groupadd --system pqpsteam-owner-keys
usermod -aG pqpsteam-owner-keys asf
usermod -aG pqpsteam-owner-keys avr-dashboard
getent group pqpsteam-steamgifts-key-runner >/dev/null || groupadd --system pqpsteam-steamgifts-key-runner
usermod -aG pqpsteam-steamgifts-key-runner asf
usermod -aG pqpsteam-steamgifts-key-runner taskbot
install -d -o root -g pqpsteam-steamgifts-key-runner -m 2750 /var/lib/pqpsteam-steamgifts-key-jobs
install -d -o asf -g pqpsteam-steamgifts-key-runner -m 2750 /var/lib/pqpsteam-steamgifts-key-jobs/jobs
install -d -o taskbot -g pqpsteam-steamgifts-key-runner -m 2750 /var/lib/pqpsteam-steamgifts-key-jobs/results
install -d -o asf -g pqpsteam-owner-keys -m 2750 /var/lib/pqpsteam-owner-keys
install -d -o avr-dashboard -g pqpsteam-owner-keys -m 2750 /var/lib/pqpsteam-owner-keys/commands
# Units installed outside this repository get the same access through a drop-in.
for unit in pqpsteam.service pqpsteam-aliexpress.service; do
install -d -m 0755 "/etc/systemd/system/$unit.d"
cat > "/etc/systemd/system/$unit.d/70-owner-keys.conf" <<'UNIT'
[Service]
SupplementaryGroups=taskbot pqpsteam-owner-keys pqpsteam-steamgifts-key-runner
ReadWritePaths=-/var/lib/pqpsteam-owner-keys -/var/lib/pqpsteam-steamgifts-key-jobs/jobs
ProtectSystem=strict
UNIT
done
systemctl daemon-reload
