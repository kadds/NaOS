#!/bin/sh

failed=0

run_one() {
    name="$1"
    shift
    echo "smoke: ${name}: start"
    "$@"
    status=$?
    if [ "$status" -eq 0 ]; then
        echo "smoke: ${name}: pass"
    else
        echo "smoke: ${name}: fail (${status})"
        failed=1
    fi
}

run_one service-directory-scope /bin/naos-smoke-suite --service-directory-scope
run_one system-metrics /bin/naos-smoke-suite --system-metrics

run_wait4_process_io() {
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
        echo "WAIT4_IO_SMOKE_DONE status=0 read_blocks=4 write_blocks=4"
        return 0
    fi
    echo "WAIT4_IO_SMOKE_DONE status=1 inputs=$read_ok outputs=$write_ok"
    return 1
}

run_one wait4-process-io run_wait4_process_io
run_one naos-smoke-suite /bin/naos-smoke-suite
run_one rust-smoke-suite /bin/rust-smoke-suite
if [ -x /bin/virtio-block-smoke ]; then
    run_one virtio-block-smoke /bin/virtio-block-smoke
else
    echo "smoke: virtio-block-smoke: skipped (not packaged)"
fi

if [ "$failed" -eq 0 ]; then
    echo "smoke: all tests passed"
else
    echo "smoke: one or more tests failed"
fi
status="$failed"
/bin/poweroff
exit "$status"
