#!/bin/sh
set -e

for sample in 1 2 3; do
    echo "fs latency true begin sample=$sample"
    /bin/busybox true
    echo "fs latency true end sample=$sample"
done

for path in /bin/sys /etc; do
    for sample in 1 2 3; do
        echo "fs latency ls begin path=$path sample=$sample"
        /bin/busybox ls "$path"
        echo "fs latency ls end path=$path sample=$sample"
    done
done
echo 'fs latency workload finished'
