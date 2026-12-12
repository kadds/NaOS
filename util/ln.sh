#!/bin/bash
set -e

r=${1}/bin
mkdir -p "${r}"
rm -f "${r}/nanobox" "${r}/nsh"

for applet in sh ls cat echo pwd true false mkdir rmdir touch rm env cp mv grep sed find xargs test sleep time date head tail wc vi; do
    ln -sf busybox "${r}/${applet}"
done

# NaOS process and memory status use native kernel APIs rather than procfs.
# `free`, `ps`, `poweroff` and `reboot` are standalone NaOS commands with
# kernel/service protocol dependencies. All general-purpose utilities use
# BusyBox applet links above.
