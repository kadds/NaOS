#!/bin/sh

/bin/virtio-io-smoke
status=$?
echo "virtio io smoke exit=${status}"
/bin/reboot
exit "$status"
