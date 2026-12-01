#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cc=${CC:-cc}
readelf=${READELF:-readelf}
work_dir=$(mktemp -d "${TMPDIR:-/tmp}/naos-self-relocate.XXXXXX")
trap 'rm -rf "$work_dir"' EXIT HUP INT TERM
binary="$work_dir/self-relocate"

"$cc" -fPIE -ftls-model=local-exec -fno-stack-protector \
    -fno-asynchronous-unwind-tables -c "$script_dir/tls_probe.c" \
    -o "$work_dir/tls_probe.o"
"$cc" -nostdlib -fPIE -pie \
    -Wl,--no-dynamic-linker \
    -Wl,-z,relro,-z,now,-z,text \
    -Wl,-e,_start \
    -Wl,--build-id=sha1 \
    -Wl,-T,"$script_dir/tls_symbols.ld" \
    -o "$binary" "$script_dir/self_relocate.S" "$work_dir/tls_probe.o"

"$readelf" -h "$binary" | grep -q 'Type:.*DYN'
tls_count=$("$readelf" -l "$binary" | grep -cE '^[[:space:]]*TLS[[:space:]]' || true)
if [ "$tls_count" -ne 1 ]; then
    echo "prototype must have exactly one PT_TLS (found $tls_count)" >&2
    exit 1
fi
if "$readelf" -l "$binary" | grep -q INTERP; then
    echo "prototype unexpectedly has PT_INTERP" >&2
    exit 1
fi
if "$readelf" -d "$binary" | grep -q NEEDED; then
    echo "prototype unexpectedly has DT_NEEDED" >&2
    exit 1
fi
"$readelf" -r "$binary" | grep -q 'R_X86_64_RELATIVE'
"$binary"
