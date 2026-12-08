#!/usr/bin/env bash
set -euo pipefail

uid="$(id -u taskbot)"
port=18093

# The bridge hands a key to whoever connects, so the sender is checked where its socket owner is
# known: locally generated packets on the output hook.
owner_rule=(-o lo -p tcp --dport "$port" -m owner ! --uid-owner "$uid" -j DROP)

remove_rules() {
    if command -v nft >/dev/null 2>&1; then
        nft delete table inet taskbot-runner 2>/dev/null || true
    fi
    for tool in iptables ip6tables; do
        if command -v "$tool" >/dev/null 2>&1; then
            while "$tool" -C OUTPUT "${owner_rule[@]}" 2>/dev/null; do
                "$tool" -D OUTPUT "${owner_rule[@]}"
            done
        fi
    done
}

# Connects to the port as a user; prints "ok" or the error.
probe() {
    runuser -u "$1" -- python3 -c '
import socket, sys
try:
    socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=3).close()
    print("ok")
except OSError as e:
    print(type(e).__name__)
' "$port"
}

check() {
    if ss -Hltn "sport = :$port" | grep -q .; then
        echo "port $port is in use; stop the runner before --check" >&2
        exit 1
    fi
    python3 -c '
import socket, sys, time
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen(8)
time.sleep(15)
' "$port" &
    listener=$!
    sleep 1
    taskbot_probe="$(probe taskbot)"
    other_probe="$(probe nobody)"
    kill "$listener" 2>/dev/null || true
    wait "$listener" 2>/dev/null || true
    echo "taskbot: $taskbot_probe"
    echo "nobody: $other_probe"
    [[ "$taskbot_probe" == ok && "$other_probe" != ok ]]
}

install_rules() {
remove_rules
if command -v nft >/dev/null 2>&1; then
    nft -f - <<RULES
table inet taskbot-runner {
    chain output_taskbot {
        type filter hook output priority filter; policy accept;
        oifname "lo" tcp dport $port meta skuid != $uid drop
    }
}
RULES
elif command -v iptables >/dev/null 2>&1; then
    iptables -A OUTPUT "${owner_rule[@]}"
    if command -v ip6tables >/dev/null 2>&1; then
        ip6tables -A OUTPUT "${owner_rule[@]}"
    fi
else
    echo "neither nft nor iptables is installed" >&2
    exit 1
fi
}

case "${1:-install}" in
    --remove)
        remove_rules
        ;;
    --check)
        check
        ;;
    # Runtime rules vanish on reboot: the key-job unit reinstalls them before every run.
    --rules)
        install_rules
        ;;
    install)
        install_rules
        check
        ;;
    *) echo "usage: $0 [install|--rules|--remove|--check]" >&2; exit 2 ;;
esac
