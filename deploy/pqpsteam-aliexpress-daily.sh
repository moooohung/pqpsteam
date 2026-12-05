#!/bin/sh
set -eu

# A full regular hunt can own the state lock for several minutes. Ten minutes bounds that wait;
# regular hunts leave AliExpress alone until 15 minutes after the reset, then take over as fallback.
ALIEXPRESS_LOCK_WAIT_SECS=600

exec /usr/bin/flock --wait "$ALIEXPRESS_LOCK_WAIT_SECS" \
    /var/lib/pqpsteam/pqpsteam.lock \
    /usr/local/bin/pqpsteam aliexpress-daily
