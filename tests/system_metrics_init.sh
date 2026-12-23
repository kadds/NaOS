#!/bin/sh

# Let the remaining system services finish their startup allocations before
# taking global allocator/thread snapshots.
/bin/busybox sleep 1

failed=0
/bin/naos-smoke-suite --system-metrics || failed=1

thread_ps_output=$(/bin/busybox ps -T 2>&1)
thread_ps_status=$?
if [ "$thread_ps_status" -eq 0 ] \
    && echo "$thread_ps_output" | /bin/busybox grep -q 'PID.*TID.*PPID.*STAT' \
    && echo "$thread_ps_output" | /bin/busybox grep -E -q '^[[:space:]]*[0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+'; then
    echo "SYSTEM_METRICS_PS_THREADS_DONE status=0"
else
    echo "$thread_ps_output"
    echo "SYSTEM_METRICS_PS_THREADS_DONE status=1"
    failed=1
fi

free_output=$(/bin/free -a 2>&1)
free_status=$?
if [ "$free_status" -eq 0 ] \
    && echo "$free_output" | /bin/busybox grep -q 'Buddy allocator:' \
    && echo "$free_output" | /bin/busybox grep -q 'DMA unique pinned frames:'; then
    echo "SYSTEM_METRICS_FREE_DONE status=0"
else
    echo "$free_output"
    echo "SYSTEM_METRICS_FREE_DONE status=1"
    failed=1
fi

write_ok=0
read_ok=0
if /bin/busybox time -v /bin/sh -c 'printf "%2048s" x > /etc/init.sh' 2>&1 \
    | /bin/busybox grep -q 'File system outputs: 4'; then
    write_ok=1
fi
if /bin/busybox time -v /bin/busybox wc -c /etc/init.sh 2>&1 \
    | /bin/busybox grep -q 'File system inputs: 4'; then
    read_ok=1
fi
if [ "$read_ok" -eq 1 ] && [ "$write_ok" -eq 1 ]; then
    echo "SYSTEM_METRICS_IO_DONE status=0 read_blocks=4 write_blocks=4"
else
    echo "SYSTEM_METRICS_IO_DONE status=1 inputs=$read_ok outputs=$write_ok"
    failed=1
fi

/bin/rust-smoke-suite --initd-prototype || failed=1

status="$failed"
/bin/poweroff
exit "$status"
