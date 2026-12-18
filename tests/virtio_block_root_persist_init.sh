#!/bin/sh

# Use the worker directory endpoint for mutations so the VFS namespace
# service can handle reservation and commit callbacks during creation.
cd /etc || exit 1
marker=naos-virtio-root-persist
expected_token="@TOKEN@"

if [ -f "$marker" ]; then
    if {
        IFS= read -r stored_token &&
            [ "$stored_token" = "$expected_token" ] &&
            ! IFS= read -r extra &&
            [ -z "$extra" ]
    } < "$marker"; then
        /bin/rm -f "$marker"
        remove_status=$?
        if [ "$remove_status" -ne 0 ]; then
            echo "Virtio root filesystem persistence marker removal failed status=$remove_status"
            /bin/reboot
            exit "$remove_status"
        fi
        /bin/busybox fsync /etc
        flush_status=$?
        if [ "$flush_status" -ne 0 ]; then
            echo "Virtio root filesystem persistence cleanup sync failed status=$flush_status"
            /bin/reboot
            exit "$flush_status"
        fi
        echo "Virtio root filesystem persistence verified token=$expected_token"
        /bin/reboot
        exit $?
    fi
    echo "Virtio root filesystem persistence marker mismatch"
    /bin/reboot
    exit 1
fi

echo "Virtio root filesystem persistence starting block smoke"
/bin/virtio-block-smoke
smoke_status=$?
if [ "$smoke_status" -ne 0 ]; then
    echo "Virtio block smoke failed before root persistence check status=$smoke_status"
    /bin/reboot
    exit "$smoke_status"
fi

printf '%s\n' "$expected_token" > "$marker"
write_status=$?
if [ "$write_status" -ne 0 ]; then
    echo "Virtio root filesystem persistence marker write failed status=$write_status"
    /bin/reboot
    exit "$write_status"
fi

/bin/busybox fsync "$marker"
flush_status=$?
if [ "$flush_status" -ne 0 ]; then
    echo "Virtio root filesystem persistence sync failed status=$flush_status"
    /bin/reboot
    exit "$flush_status"
fi

echo "Virtio root filesystem persistence marker flushed token=$expected_token"
/bin/reboot
exit $?
