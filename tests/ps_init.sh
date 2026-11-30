#!/bin/sh
/bin/ps
status=$?
if [ "$status" -eq 0 ]; then
    /bin/ps -T
    status=$?
fi
echo "ps-smoke: status=${status}"
exit "$status"
