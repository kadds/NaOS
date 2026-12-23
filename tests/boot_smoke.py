#!/usr/bin/env python3
"""Run a boot smoke and assert its test-owned serial-log contract."""

from __future__ import annotations

import argparse
import math
import re
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
RUNNER = REPOSITORY_ROOT / "util" / "run.py"

BOOT_MARKERS = (
    "vfsd: INFO: mount authority ready service=",
    "vfsd: INFO: boot role started role=rootfsd",
    "exfatd: INFO: mount committed mount=",
    "vfsd: INFO: root route ready service=",
    "vfsd: INFO: ready service=",
    "vfsd: INFO: initd started pid=",
    "initd: INFO: configset bytes=",
    "initd: INFO: shell started",
)


def boot_succeeded(serial: str) -> bool:
    """Check required startup markers and only their causal ordering."""
    if any(marker in serial for marker in ("PANIC:", "Kernel Oops", "exception ")):
        return False
    positions = {marker: serial.find(marker) for marker in BOOT_MARKERS}
    if not all(position >= 0 for position in positions.values()):
        return False

    ordered_pairs = (
        (BOOT_MARKERS[0], BOOT_MARKERS[1]),
        (BOOT_MARKERS[1], BOOT_MARKERS[2]),
        (BOOT_MARKERS[1], BOOT_MARKERS[3]),
        (BOOT_MARKERS[3], BOOT_MARKERS[4]),
        (BOOT_MARKERS[4], BOOT_MARKERS[5]),
        (BOOT_MARKERS[4], BOOT_MARKERS[6]),
        (BOOT_MARKERS[6], BOOT_MARKERS[7]),
    )
    if any(positions[before] >= positions[after] for before, after in ordered_pairs):
        return False
    return "init: exfatd started" not in serial and "init: exfatd spawn failed" not in serial


def request_qemu_quit(monitor_path: Path) -> bool:
    """Ask the test-owned QEMU monitor to stop after the shell marker."""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as monitor:
            monitor.settimeout(1.0)
            monitor.connect(str(monitor_path))
            monitor.sendall(b"quit\n")
        return True
    except OSError as error:
        print(f"boot smoke: cannot stop QEMU through {monitor_path}: {error}", file=sys.stderr)
        return False


def run_timed_boot(
    command: list[str], launcher_tail: list[str], build_dir: Path, kernel_span: tuple[str, str] | None
) -> tuple[int, int | None, int | None]:
    """Measure QEMU process start to shell readiness and an optional kernel marker span."""
    build_dir.mkdir(parents=True, exist_ok=True)
    serial_log = build_dir / "kernel_out.log"
    shell_marker = BOOT_MARKERS[-1].encode("utf-8")
    kernel_span_start = kernel_span[0].encode("utf-8") if kernel_span is not None else None
    kernel_span_end = kernel_span[1].encode("utf-8") if kernel_span is not None else None
    marker_time_ns = None
    kernel_span_start_time_ns = None
    kernel_span_end_time_ns = None
    start_time_ns = None
    serial_offset = 0
    serial_tail = b""

    with tempfile.TemporaryDirectory(prefix="boot-startup-", dir=build_dir) as temporary_directory:
        temporary_path = Path(temporary_directory)
        monitor_path = temporary_path / "qemu-monitor.sock"
        start_time_path = temporary_path / "qemu-start-ns"
        stdout_path = temporary_path / "launcher.stdout"
        stderr_path = temporary_path / "launcher.stderr"
        prefix = command[: len(command) - len(launcher_tail)]
        measured_command = [
            *prefix,
            "--monitor",
            str(monitor_path),
            "--qemu-start-time-file",
            str(start_time_path),
            *launcher_tail,
        ]

        with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
            process = subprocess.Popen(measured_command, cwd=REPOSITORY_ROOT, stdout=stdout, stderr=stderr)
            while process.poll() is None:
                if start_time_ns is None and start_time_path.is_file():
                    try:
                        start_time_ns = int(start_time_path.read_text(encoding="ascii").strip())
                    except (OSError, ValueError):
                        start_time_ns = None

                if start_time_ns is not None and serial_log.is_file():
                    try:
                        with serial_log.open("rb") as serial:
                            serial.seek(serial_offset)
                            chunk = serial.read()
                            serial_offset = serial.tell()
                    except OSError:
                        chunk = b""
                    combined = serial_tail + chunk
                    if kernel_span_start is not None and kernel_span_start_time_ns is None:
                        if kernel_span_start in combined:
                            kernel_span_start_time_ns = time.monotonic_ns()
                    if kernel_span_end is not None and kernel_span_end_time_ns is None:
                        if kernel_span_end in combined:
                            kernel_span_end_time_ns = time.monotonic_ns()
                    if marker_time_ns is None and shell_marker in combined:
                        marker_time_ns = time.monotonic_ns()
                        request_qemu_quit(monitor_path)
                    tail_size = max(
                        len(shell_marker), len(kernel_span_start or b""), len(kernel_span_end or b"")
                    ) - 1
                    serial_tail = combined[-tail_size:] if tail_size != 0 else b""

                time.sleep(0.001)

            returncode = process.wait()

        stdout_text = stdout_path.read_text(encoding="utf-8", errors="replace")
        stderr_text = stderr_path.read_text(encoding="utf-8", errors="replace")
        if returncode not in (0, 124) and stdout_text:
            print(stdout_text, end="")
        if stderr_text:
            print(stderr_text, end="", file=sys.stderr)

    if marker_time_ns is None or start_time_ns is None:
        return returncode, None, None
    kernel_span_elapsed_ns = None
    if kernel_span_start_time_ns is not None and kernel_span_end_time_ns is not None:
        kernel_span_elapsed_ns = kernel_span_end_time_ns - kernel_span_start_time_ns
    return returncode, marker_time_ns - start_time_ns, kernel_span_elapsed_ns


def percentile(values: list[int], fraction: float) -> int:
    ordered = sorted(values)
    return ordered[max(0, math.ceil(fraction * len(ordered)) - 1)]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", required=True)
    parser.add_argument("--timeout", type=int, required=True)
    parser.add_argument("--gdb-port")
    parser.add_argument("--no-gdb", action="store_true")
    parser.add_argument("--nographic", action="store_true", help="run QEMU without opening a display")
    parser.add_argument("--cores", type=int)
    parser.add_argument("--uefi", action="store_true")
    parser.add_argument("--intel-iommu", action="store_true")
    parser.add_argument("--intel-iommu-ir", action="store_true")
    parser.add_argument("--no-root-virtio-profile", action="store_true")
    parser.add_argument("--no-system-disk", action="store_true")
    parser.add_argument("--root-virtio-layout")
    parser.add_argument("--boot-edu-driver", action="store_true")
    parser.add_argument("--read-only-system-disk", action="store_true")
    parser.add_argument("--qemu-device", action="append", default=[])
    parser.add_argument("--qemu-drive", action="append", default=[])
    parser.add_argument("--qemu-netdev", action="append", default=[])
    parser.add_argument("--qemu-chardev", action="append", default=[])
    parser.add_argument("--monitor")
    parser.add_argument("--qemu-trace-event", action="append", default=[])
    parser.add_argument("--acpi-ssdt", type=Path, action="append", default=[])
    parser.add_argument("--init-script", type=Path)
    parser.add_argument("--init-manifest", type=Path)
    parser.add_argument("--expect-qemu-exit", action="store_true")
    parser.add_argument("--check-boot", action="store_true")
    parser.add_argument("--measure-startup", action="store_true", help="measure QEMU start to shell-ready time")
    parser.add_argument("--startup-samples", type=int, default=5, help="sample count for startup or kernel-span measurement")
    parser.add_argument(
        "--measure-kernel-span",
        nargs=2,
        metavar=("START_MARKER", "END_MARKER"),
        help="measure host-monotonic arrival time between two kernel serial markers",
    )
    parser.add_argument("--expect-marker", action="append", default=[])
    parser.add_argument("--expect-marker-order", action="append", nargs="+", default=[])
    parser.add_argument("--forbid-marker", action="append", default=[])
    parser.add_argument(
        "--expect-marker-count",
        action="append",
        nargs=2,
        metavar=("MARKER", "COUNT"),
        default=[],
    )
    parser.add_argument("--expect-qemu-trace-regex", action="append", default=[])
    parser.add_argument("--require-absent")
    parser.add_argument("emulator_name", choices=["q"])
    parser.add_argument("qemu_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()

    measure_samples = args.measure_startup or args.measure_kernel_span
    if measure_samples and (not args.check_boot or args.expect_qemu_exit or args.startup_samples < 1):
        parser.error("measurement requires --check-boot, a positive --startup-samples, and no --expect-qemu-exit")

    if args.require_absent:
        artifact = Path(args.build_dir).resolve() / "bin" / "system" / args.require_absent
        if artifact.is_file():
            print(f"Skipping negative boot: {artifact} is present")
            return 0

    command = [
        sys.executable,
        str(RUNNER),
        "--build-dir",
        args.build_dir,
        "--timeout",
        str(args.timeout),
    ]
    if args.gdb_port is not None:
        command.extend(["--gdb-port", args.gdb_port])
    if args.no_gdb:
        command.append("--no-gdb")
    if args.nographic:
        command.append("--nographic")
    if args.cores is not None:
        command.extend(["-c", str(args.cores)])
    if args.uefi:
        command.append("--uefi")
    if args.intel_iommu:
        command.append("--intel-iommu")
    if args.intel_iommu_ir:
        command.append("--intel-iommu-ir")
    if args.no_root_virtio_profile:
        command.append("--no-root-virtio-profile")
    if args.no_system_disk:
        command.append("--no-system-disk")
    if args.root_virtio_layout is not None:
        command.extend(["--root-virtio-layout", args.root_virtio_layout])
    if args.boot_edu_driver:
        command.append("--boot-edu-driver")
    if args.read_only_system_disk:
        command.append("--read-only-system-disk")
    for device in args.qemu_device:
        command.extend(["--qemu-device", device])
    for drive in args.qemu_drive:
        command.extend(["--qemu-drive", drive])
    for netdev in args.qemu_netdev:
        command.extend(["--qemu-netdev", netdev])
    for chardev in args.qemu_chardev:
        command.extend(["--qemu-chardev", chardev])
    if args.monitor is not None:
        command.extend(["--monitor", args.monitor])
    for event in args.qemu_trace_event:
        command.extend(["--qemu-trace-event", event])
    for ssdt in args.acpi_ssdt:
        command.extend(["--acpi-ssdt", str(ssdt)])
    if args.require_absent:
        command.extend(["--allow-missing-artifact", args.require_absent])
    if args.init_manifest is not None:
        command.extend(["--init-manifest", str(args.init_manifest)])
    if args.init_script is not None:
        command.extend(["--init-script", str(args.init_script)])
    launcher_tail = [args.emulator_name, *args.qemu_args]
    command.extend(launcher_tail)
    if measure_samples:
        startup_samples = []
        kernel_span_samples = []
        run_returncode = 0
        for sample in range(args.startup_samples):
            run_returncode, elapsed_ns, kernel_span_elapsed_ns = run_timed_boot(
                command,
                launcher_tail,
                Path(args.build_dir).resolve(),
                tuple(args.measure_kernel_span) if args.measure_kernel_span else None,
            )
            if run_returncode not in (0, 124):
                return run_returncode
            serial_log = Path(args.build_dir).resolve() / "kernel_out.log"
            try:
                serial = serial_log.read_text(encoding="utf-8", errors="replace")
            except OSError as error:
                print(f"boot smoke: cannot read {serial_log}: {error}", file=sys.stderr)
                return 1
            if not boot_succeeded(serial):
                print(f"boot smoke: sample {sample + 1} did not reach the required shell-ready sequence", file=sys.stderr)
                return 1
            if elapsed_ns is None:
                print(f"boot smoke: sample {sample + 1} has no QEMU-start or shell-ready timestamp", file=sys.stderr)
                return 1
            if args.measure_startup:
                startup_samples.append(elapsed_ns)
            if args.measure_kernel_span:
                if kernel_span_elapsed_ns is None:
                    print(
                        f"boot smoke: sample {sample + 1} did not emit kernel marker span "
                        f"{args.measure_kernel_span!r}",
                        file=sys.stderr,
                    )
                    return 1
                kernel_span_samples.append(kernel_span_elapsed_ns)
        if startup_samples:
            startup_us = [value // 1000 for value in startup_samples]
            print(
                "boot smoke startup qemu_to_shell_us "
                f"p50={int(statistics.median(startup_us))} "
                f"p95={percentile(startup_us, 0.95)} min={min(startup_us)} max={max(startup_us)} "
                f"n={len(startup_us)} poll_interval_ms=1"
            )
        if kernel_span_samples:
            kernel_span_us = [value // 1000 for value in kernel_span_samples]
            print(
                f"boot smoke kernel_span_us start={args.measure_kernel_span[0]!r} "
                f"end={args.measure_kernel_span[1]!r} "
                f"p50={int(statistics.median(kernel_span_us))} "
                f"p95={percentile(kernel_span_us, 0.95)} min={min(kernel_span_us)} "
                f"max={max(kernel_span_us)} n={len(kernel_span_us)} poll_interval_ms=1"
            )
    else:
        result = subprocess.run(command, cwd=REPOSITORY_ROOT, check=False)
        run_returncode = result.returncode

    if args.expect_qemu_exit and run_returncode != 0:
        print(
            f"boot smoke: expected QEMU to exit cleanly after the guest transition, got {run_returncode}",
            file=sys.stderr,
        )
        return 1
    if run_returncode not in (0, 124):
        return run_returncode

    if (
        not args.check_boot
        and not args.expect_marker
        and not args.expect_marker_order
        and not args.expect_marker_count
        and not args.forbid_marker
        and not args.expect_qemu_trace_regex
    ):
        return run_returncode

    serial_log = Path(args.build_dir).resolve() / "kernel_out.log"
    try:
        serial = serial_log.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        print(f"boot smoke: cannot read {serial_log}: {error}", file=sys.stderr)
        return 1
    if args.expect_qemu_exit and any(marker in serial for marker in ("PANIC:", "Kernel Oops", "exception ")):
        print(f"boot smoke: unexpected kernel fault during transition test in {serial_log}", file=sys.stderr)
        return 1
    if args.check_boot and not boot_succeeded(serial):
        print(f"boot smoke: service-start sequence missing from {serial_log}", file=sys.stderr)
        return 1
    missing = [marker for marker in args.expect_marker if marker not in serial]
    if missing:
        print(f"boot smoke: missing marker(s) {missing!r} in {serial_log}", file=sys.stderr)
        return 1
    for ordered_markers in args.expect_marker_order:
        positions = [serial.find(marker) for marker in ordered_markers]
        if any(position < 0 for position in positions):
            print(
                f"boot smoke: ordered marker group has missing marker(s) {ordered_markers!r} in {serial_log}",
                file=sys.stderr,
            )
            return 1
        if positions != sorted(positions):
            print(
                f"boot smoke: marker order violated for {ordered_markers!r} in {serial_log}",
                file=sys.stderr,
            )
            return 1
    forbidden = [marker for marker in args.forbid_marker if marker in serial]
    if forbidden:
        print(f"boot smoke: forbidden marker(s) {forbidden!r} in {serial_log}", file=sys.stderr)
        return 1
    for marker, expected_text in args.expect_marker_count:
        try:
            expected_count = int(expected_text)
        except ValueError:
            print(f"boot smoke: invalid marker count {expected_text!r} for {marker!r}", file=sys.stderr)
            return 2
        actual_count = serial.count(marker)
        if actual_count != expected_count:
            print(
                f"boot smoke: marker {marker!r} occurred {actual_count} times; expected {expected_count}",
                file=sys.stderr,
            )
            return 1
    if args.expect_qemu_trace_regex:
        trace_log = Path(args.build_dir).resolve() / "qemu-trace.log"
        try:
            trace = trace_log.read_text(encoding="utf-8", errors="replace")
        except OSError as error:
            print(f"boot smoke: cannot read {trace_log}: {error}", file=sys.stderr)
            return 1
        missing = [pattern for pattern in args.expect_qemu_trace_regex if re.search(pattern, trace) is None]
        if missing:
            print(f"boot smoke: missing QEMU trace pattern(s) {missing!r} in {trace_log}", file=sys.stderr)
            return 1
    return run_returncode


if __name__ == "__main__":
    raise SystemExit(main())
