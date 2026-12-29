#!/bin/bash
set -e

r=${1}/bin
shift
mkdir -p "${r}"
rm -f "${r}/nanobox" "${r}/nsh"

# Remove managed coreutils links from earlier builds, including extensions
# omitted from the current feature list.
for link in "$r"/*; do
    if [[ -L "$link" && "$(readlink "$link")" == coreutils ]]; then
        rm -f "$link"
    fi
done

for applet in sh grep sed find xargs time vi clear reset stty which; do
    ln -sf busybox "${r}/${applet}"
done

for applet in "$@"; do
    ln -sf coreutils "${r}/${applet}"
done
