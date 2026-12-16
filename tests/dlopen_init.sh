#!/bin/sh
/bin/naos-smoke-suite --dlopen
status=$?
/bin/naos-smoke-suite --mlibc-tls || status=1
/bin/startup-needed-smoke || status=1
if [ "@SHARING@" = 1 ]; then
    /bin/naos-smoke-suite --dlopen-symbols /bin/dlopen-rust-plugin.so @BUILD_ID@ @PC@ @START@ @END@ @OFFSET@ @BIAS@ || status=1
else
    /bin/bpf lookup /bin/dlopen-rust-plugin.so @BUILD_ID@ plugin_value || status=1
    /bin/perf symbolize /bin/dlopen-rust-plugin.so @BUILD_ID@ @PC@ @START@ @END@ @OFFSET@ @BIAS@ || status=1
fi
echo "dlopen smoke: status=$status"
/bin/poweroff
exit "$status"
