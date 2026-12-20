#!/bin/sh

/bin/naos-smoke-suite --smp-scheduler
status=$?
/bin/poweroff
exit "$status"
