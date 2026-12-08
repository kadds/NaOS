#!/bin/sh

/bin/naos-smoke-suite --capability-capacity
status=$?
if [ "$status" -eq 0 ]; then
    echo "capability-capacity: init hook PASS"
else
    echo "capability-capacity: init hook FAIL status=$status"
fi
exit "$status"
