#!/bin/sh

/bin/naos-smoke-suite --rawchannel-orphan-cycle
status=$?
if [ "$status" -eq 0 ]; then
    echo "rawchannel-orphan: init hook PASS"
else
    echo "rawchannel-orphan: init hook FAIL status=$status"
fi
# Let the asynchronous collector finish and emit its completion marker before
# the opt-in hook powers the guest off.
/bin/sleep 2
/bin/poweroff
exit "$status"
