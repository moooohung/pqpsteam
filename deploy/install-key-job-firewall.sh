#!/usr/bin/env bash
set -euo pipefail

uid="$(id -u taskbot)"
port=18093

remove_rules() {
    if command -v nft >/dev/null 2>&1; then
        nft delete table inet taskbot-runner 2>/dev/null || true
    fi
    if command -v iptables >/dev/null 2>&1; then
        iptables -C INPUT -p tcp --dport "$port" -m owner --uid-owner "$uid" -j ACCEPT 2>/dev/null \
            && iptables -D INPUT -p tcp --dport "$port" -m owner --uid-owner "$uid" -j ACCEPT || true
        iptables -C INPUT -p tcp --dport "$port" -j DROP 2>/dev/null \
            && iptables -D INPUT -p tcp --dport "$port" -j DROP || true
    fi
}

case "${1:-install}" in
    --remove)
        remove_rules
        exit 0
        ;;
    install) ;;
    *) echo "usage: $0 [install|--remove]" >&2; exit 2 ;;
esac

remove_rules
if command -v nft >/dev/null 2>&1; then
    nft -f - <<RULES
table inet taskbot-runner {
    chain input_taskbot {
        type filter hook input priority filter; policy accept;
        tcp dport $port meta skuid $uid accept
        tcp dport $port drop
    }
}
RULES
elif command -v iptables >/dev/null 2>&1; then
    iptables -I INPUT -p tcp --dport "$port" -m owner --uid-owner "$uid" -j ACCEPT
    iptables -I INPUT -p tcp --dport "$port" -j DROP
else
    echo "neither nft nor iptables is installed" >&2
    exit 1
fi
