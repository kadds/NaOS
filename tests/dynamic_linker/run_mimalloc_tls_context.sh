#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
naos_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
hex_to_dec()
{
    case "$1" in
        0x*|0X*) printf '%d' "$1" ;;
        *) printf '%d' "0x$1" ;;
    esac
}
: "${NAOS_BUILD_DIR:?NAOS_BUILD_DIR must point to a build-tree probe directory}"
cc=${CC:-cc}
readelf=${READELF:-readelf}

cmake -S "$script_dir/mimalloc_tls" -B "$NAOS_BUILD_DIR" \
    -DNAOS_ROOT="$naos_root" -DCMAKE_C_COMPILER="$cc"
cmake --build "$NAOS_BUILD_DIR" --target mimalloc_tls_context -j2

binary="$NAOS_BUILD_DIR/mimalloc_tls_context"
type=$($readelf -h "$binary" | awk -F: '/Type:/ {gsub(/^[ \t]+/, "", $2); print $2}')
case "$type" in
    DYN*) ;;
    *) echo "expected a PIE ET_DYN, got: $type" >&2; exit 1 ;;
esac

tls_info=$($readelf -lW "$binary" | awk '$1 == "TLS" { count++; print $3, $5, $6, $8 } END { if (count != 1) exit 1 }')
set -- $tls_info
if [ "$#" -ne 4 ] || [ "$4" != "0x8" ]; then
    echo "expected one PT_TLS with p_align=8, got: $tls_info" >&2
    exit 1
fi
tls_vaddr=$1
tls_filesz=$2
tls_memsz=$3

tls_start=$($readelf -sW "$binary" | awk '$NF == "__naos_tls_start" { value = $2; found = 1 } END { if (!found) exit 1; print value }')
tls_file_end=$($readelf -sW "$binary" | awk '$NF == "__naos_tls_file_end" { value = $2; found = 1 } END { if (!found) exit 1; print value }')
tls_memory_end=$($readelf -sW "$binary" | awk '$NF == "__naos_tls_memory_end" { value = $2; found = 1 } END { if (!found) exit 1; print value }')
pt_vaddr=$(hex_to_dec "$tls_vaddr")
pt_filesz=$(hex_to_dec "$tls_filesz")
pt_memsz=$(hex_to_dec "$tls_memsz")
tls_start_value=$(hex_to_dec "$tls_start")
tls_file_end_value=$(hex_to_dec "$tls_file_end")
tls_memory_end_value=$(hex_to_dec "$tls_memory_end")
if [ "$pt_vaddr" -ne "$tls_start_value" ] ||
   [ "$pt_filesz" -ne "$((tls_file_end_value - tls_start_value))" ] ||
   [ "$pt_memsz" -ne "$((tls_memory_end_value - tls_start_value))" ]; then
    echo "PT_TLS does not match linker TLS template symbols" >&2
    exit 1
fi
if $readelf -dW "$binary" | grep -q TEXTREL; then
    echo "mimalloc TLS PIE unexpectedly contains DT_TEXTREL" >&2
    exit 1
fi

"$binary"
