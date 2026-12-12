#!/bin/sh

# This boot smoke validates service startup. The opt-in hook runs after those
# services are ready and powers the guest off directly when the checks finish.
/bin/busybox sleep 3
exec /bin/poweroff
