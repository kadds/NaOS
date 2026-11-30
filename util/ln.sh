#!/bin/bash
set -e

r=${1}/bin
mkdir -p "${r}"

for applet in sh ls cat echo pwd true false mkdir rmdir touch rm env cp mv grep sed find xargs test sleep time; do
    ln -sf busybox "${r}/${applet}"
done

# NaOS process and memory status use native kernel APIs rather than procfs.
ln -sf nanobox "${r}/free"
ln -sf nanobox "${r}/ps"

# Keep the original NaOS shell entry point available for existing scripts.
ln -sf nanobox "${r}/nsh"

# Machine teardown is the boot driver's decision, not a test binary's: an
# opt-in /etc/init.sh runs a smoke and then powers the machine off so a QEMU
# run ends on the guest's own schedule instead of the launcher's wall clock.
ln -sf nanobox "${r}/poweroff"
