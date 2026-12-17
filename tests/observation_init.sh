#!/bin/sh
status=0
/bin/naos-smoke-suite --images || status=1
/bin/rust-smoke-suite --bpf-channel || status=1
/bin/bpf lookup /bin/busybox @ID@ ash_main --debug-file /bin/busybox.dbg || status=1
/bin/perf symbolize /bin/busybox @ID@ @PC@ @START@ @END@ @OFFSET@ @BIAS@ --debug-file /bin/busybox.dbg || status=1
/bin/bpf verify --program /bin/filter.o --section .text || status=1
/bin/bpf verify --program /bin/invalid.o --section .text && status=1
/bin/perf script -i /bin/test.naosperf --debug-file /bin/busybox.dbg --format folded || status=1
/bin/perf script -i /bin/test.naosperf --debug-file /bin/perf && status=1
echo "observation smoke: status=$status"
/bin/poweroff
exit "$status"
