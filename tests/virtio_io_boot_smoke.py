"""Boot the root disk alongside optional modern VirtIO PCI devices on Q35."""
import argparse
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time


def _recv_exact(conn: socket.socket, count: int) -> bytes:
    buf = bytearray()
    while len(buf) < count:
        chunk = conn.recv(count - len(buf))
        if not chunk:
            raise EOFError("peer closed before frame completed")
        buf.extend(chunk)
    return bytes(buf)


def _connect_unix(sock_path: Path, stop_event: threading.Event, timeout: float = 45.0) -> socket.socket | None:
    deadline = time.monotonic() + timeout
    while not stop_event.is_set() and time.monotonic() < deadline:
        if sock_path.exists():
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.settimeout(2.0)
                s.connect(str(sock_path))
                return s
            except OSError:
                s.close()
        time.sleep(0.05)
    return None


def _net_echo_peer(sock_path: Path, stop_event: threading.Event, errors: list[str]) -> None:
    conn = _connect_unix(sock_path, stop_event)
    if conn is None:
        errors.append(f"could not connect to QEMU netdev socket {sock_path}")
        return
    try:
        conn.settimeout(30.0)
        received = 0
        while not stop_event.is_set() and received < 24:
            header = _recv_exact(conn, 4)
            (frame_len,) = struct.unpack("!I", header)
            frame = _recv_exact(conn, frame_len)
            if len(frame) < 14 or frame[12:14] != b"\x88\xb5":
                continue
            payload = frame[14:]
            if not payload.startswith(b"NAOS-NET-PING-"):
                errors.append(f"unexpected net payload: {payload!r}")
                return
            reply_payload = b"NAOS-NET-PONG-" + payload[len(b"NAOS-NET-PING-"):]
            reply = frame[6:12] + frame[0:6] + b"\x88\xb5" + reply_payload
            conn.sendall(struct.pack("!I", len(reply)) + reply)
            received += 1
    except Exception as exc:
        if not stop_event.is_set():
            errors.append(f"net peer error: {exc}")
    finally:
        conn.close()


def _console_peer(sock_path: Path, stop_event: threading.Event, errors: list[str]) -> None:
    conn = _connect_unix(sock_path, stop_event)
    if conn is None:
        errors.append(f"could not connect to QEMU console socket {sock_path}")
        return
    try:
        conn.settimeout(30.0)
        line = _recv_exact(conn, len(b"NAOS-CON-HELLO\n"))
        if line != b"NAOS-CON-HELLO\n":
            errors.append(f"unexpected console hello: {line!r}")
            return
        conn.sendall(b"HOST-CON-ACK\n")
        burst_cmd = _recv_exact(conn, len(b"NAOS-CON-BURST\n"))
        if burst_cmd != b"NAOS-CON-BURST\n":
            errors.append(f"unexpected console burst command: {burst_cmd!r}")
            return
        burst = bytes(((i * 31 + 7) & 0xFF) for i in range(16 * 1024))
        conn.sendall(burst)
        # Keep socket open until guest finishes (or sends post-isolation OK\n).
        conn.settimeout(1.0)
        while not stop_event.is_set():
            try:
                data = conn.recv(256)
                if not data:
                    break
            except socket.timeout:
                continue
    except Exception as exc:
        if not stop_event.is_set():
            errors.append(f"console peer error: {exc}")
    finally:
        conn.close()


def _input_injector(
    mon_path: Path,
    log_path: Path,
    stop_event: threading.Event,
    errors: list[str],
) -> None:
    # Wait for QEMU to start (monitor socket appears after run.py truncates
    # kernel_out.log) so we never match a stale marker from a previous test.
    conn = _connect_unix(mon_path, stop_event, timeout=45.0)
    if conn is None:
        if not stop_event.is_set():
            errors.append(f"could not connect to QEMU monitor socket {mon_path}")
        return
    try:
        deadline = time.monotonic() + 50.0
        ready = False
        while not stop_event.is_set() and time.monotonic() < deadline:
            if log_path.exists():
                text = log_path.read_text(encoding="utf-8", errors="replace")
                if "Virtio input subscriber ready" in text:
                    ready = True
                    break
            time.sleep(0.1)
        if not ready:
            if not stop_event.is_set():
                errors.append("timed out waiting for Virtio input subscriber ready marker")
            return
        conn.settimeout(2.0)
        time.sleep(0.15)
        conn.sendall(b"sendkey shift-a\n")
        time.sleep(0.25)
        conn.sendall(b"sendkey ctrl-right\n")
        time.sleep(0.25)
    except Exception as exc:
        if not stop_event.is_set():
            errors.append(f"input injector error: {exc}")
    finally:
        conn.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--mode", choices=("rng", "net", "console", "input", "all"), default="rng")
    parsed = parser.parse_args()
    build = parsed.build_dir.resolve()
    tests = Path(__file__).resolve().parent
    manifest = (build / "bin/system/services.toml").read_text(encoding="utf-8")
    hook = "[session.hook_namespace]\nconnect = ["
    if manifest.count(hook) != 1:
        raise RuntimeError("expected a single hook namespace connect list")

    with tempfile.TemporaryDirectory(dir=build, prefix=f"virtio-{parsed.mode}-") as tmpdir:
        tmp = Path(tmpdir)
        script_path = tmp / "init.sh"
        script_path.write_text(
            f"#!/bin/sh\n/bin/virtio-io-smoke {parsed.mode}\nstatus=$?\necho \"virtio io smoke exit=${{status}}\"\n/bin/reboot\nexit \"$status\"\n",
            encoding="utf-8",
        )

        grants: list[str] = []
        extra_args: list[str] = []
        threads: list[threading.Thread] = []
        stop_event = threading.Event()
        errors: list[str] = []
        ssdt = build / "acpi-test-fixtures/qemu_virtio_blk_ssdt.aml"

        klog_file: Path | None = None
        if parsed.mode == "rng":
            grants.append('\n  { uri = "naos://system/pci/rng", protocol = "VirtioDeviceAccess", rights = ["invoke"] },')
            extra_args.extend([
                "--qemu-device",
                "virtio-rng-pci,addr=03.0,disable-legacy=on,iommu_platform=on,max-bytes=16,period=100",
                "--expect-marker",
                "Virtio RNG verified short reads and bounds",
            ])
        elif parsed.mode == "net":
            ssdt = build / "acpi-test-fixtures/qemu_virtio_p0_ssdt.aml"
            sock_path = tmp / "vnet0.sock"
            grants.append('\n  { uri = "naos://system/pci/net", protocol = "VirtioDeviceAccess", rights = ["invoke"] },')
            extra_args.extend([
                "--qemu-netdev", f"stream,id=vnet0,server=on,addr.type=unix,addr.path={sock_path}",
                "--qemu-device", "virtio-net-pci,netdev=vnet0,mac=52:54:00:12:34:56,romfile=,addr=03.0,disable-legacy=on,iommu_platform=on",
                "--expect-marker", "Virtio net verified bidirectional frames and congestion recovery",
            ])
            threads.append(threading.Thread(target=_net_echo_peer, args=(sock_path, stop_event, errors), daemon=True))
        elif parsed.mode == "console":
            sock_path = tmp / "vc0.sock"
            klog_file = tmp / "virtio_klog.log"
            grants.append('\n  { uri = "naos://system/pci/console", protocol = "VirtioDeviceAccess", rights = ["invoke"] },')
            extra_args.extend([
                "--qemu-chardev", f"socket,id=vc0,path={sock_path},server=on,wait=off",
                "--qemu-chardev", f"file,id=vklog,path={klog_file}",
                "--qemu-device", "virtio-serial-pci,max_ports=4,addr=03.0,disable-legacy=on,iommu_platform=on",
                "--qemu-device", "virtconsole,nr=0,name=console0,chardev=vc0",
                "--qemu-device", "virtserialport,nr=1,name=kernel_log,chardev=vklog",
                "--expect-marker", "Virtio console verified bidirectional stream and backpressure recovery",
            ])
            threads.append(threading.Thread(target=_console_peer, args=(sock_path, stop_event, errors), daemon=True))
        elif parsed.mode == "input":
            mon_path = tmp / "mon.sock"
            grants.append('\n  { uri = "naos://system/pci/input", protocol = "VirtioDeviceAccess", rights = ["invoke"] },')
            extra_args.extend([
                "--monitor", str(mon_path),
                "--qemu-device", "virtio-keyboard-pci,addr=03.0,disable-legacy=on,iommu_platform=on",
                "--expect-marker", "Virtio input verified keyboard press, release, and modifiers",
            ])
            threads.append(threading.Thread(
                target=_input_injector,
                args=(mon_path, build / "kernel_out.log", stop_event, errors),
                daemon=True,
            ))
        elif parsed.mode == "all":
            ssdt = build / "acpi-test-fixtures/qemu_virtio_p0_ssdt.aml"
            net_sock = tmp / "vnet0.sock"
            con_sock = tmp / "vc0.sock"
            mon_path = tmp / "mon.sock"
            grants.append(
                '\n  { uri = "naos://system/pci/block-device-catalog", protocol = "PciBlockDeviceCatalog", rights = ["invoke", "pci_block_catalog_list", "pci_block_catalog_open"] },'
            )
            for uri in (
                "naos://system/pci/rng",
                "naos://system/pci/net",
                "naos://system/pci/console",
                "naos://system/pci/input",
            ):
                grants.append(f'\n  {{ uri = "{uri}", protocol = "VirtioDeviceAccess", rights = ["invoke"] }},')
            extra_args.extend([
                "--monitor", str(mon_path),
                "--qemu-device", "virtio-rng-pci,addr=03.0,disable-legacy=on,iommu_platform=on,max-bytes=16,period=100",
                "--qemu-netdev", f"stream,id=vnet0,server=on,addr.type=unix,addr.path={net_sock}",
                "--qemu-device", "virtio-net-pci,netdev=vnet0,mac=52:54:00:12:34:56,romfile=,addr=04.0,disable-legacy=on,iommu_platform=on",
                "--qemu-chardev", f"socket,id=vc0,path={con_sock},server=on,wait=off",
                "--qemu-chardev", f"file,id=vklog,path={tmp / 'virtio_klog.log'}",
                "--qemu-device", "virtio-serial-pci,max_ports=4,addr=05.0,disable-legacy=on,iommu_platform=on",
                "--qemu-device", "virtconsole,nr=0,name=console0,chardev=vc0",
                "--qemu-device", "virtserialport,nr=1,name=kernel_log,chardev=vklog",
                "--qemu-device", "virtio-keyboard-pci,addr=06.0,disable-legacy=on,iommu_platform=on",
                "--expect-marker", "Virtio P0 concurrent 5-device IO verified",
                "--expect-marker", "Virtio P0 verified per-class fault isolation for input, console, net, and rng",
                "--expect-marker", "Virtio P0 all 5 devices verified concurrently",
            ])
            threads.append(threading.Thread(target=_net_echo_peer, args=(net_sock, stop_event, errors), daemon=True))
            threads.append(threading.Thread(target=_console_peer, args=(con_sock, stop_event, errors), daemon=True))
            threads.append(threading.Thread(
                target=_input_injector,
                args=(mon_path, build / "kernel_out.log", stop_event, errors),
                daemon=True,
            ))

        config_path = tmp / "services.toml"
        config_path.write_text(manifest.replace(hook, hook + "".join(grants)), encoding="utf-8")

        for thread in threads:
            thread.start()
        try:
            rc = subprocess.call([
                sys.executable, str(tests / "boot_smoke.py"), "--build-dir", str(build),
                "--timeout", "80", "--no-gdb", "--intel-iommu-ir",
                "--acpi-ssdt", str(ssdt),
                "--init-manifest", str(config_path), "--init-script", str(script_path),
                "--expect-qemu-exit", "--expect-marker", "initd: INFO: service=ttyd ready",
                *extra_args,
                "q", "--machine", "q35", "--iso", "-m", "512", "-n", "--no-reboot",
            ])
        finally:
            stop_event.set()
            for thread in threads:
                thread.join(timeout=5.0)
        if errors:
            for err in errors:
                print(err, file=sys.stderr)
            return 1
        if rc == 0 and klog_file is not None:
            klog_text = klog_file.read_text(encoding="utf-8", errors="replace") if klog_file.exists() else ""
            if "INFO" not in klog_text or len(klog_text) < 64:
                print(f"expected kernel logs in {klog_file}, got {len(klog_text)} bytes", file=sys.stderr)
                return 1
        return rc


if __name__ == "__main__":
    sys.exit(main())
