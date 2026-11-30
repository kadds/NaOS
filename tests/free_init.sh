#!/bin/sh

/bin/free
status=$?
echo "free-smoke: status=${status}"
exit "$status"
