#!/usr/bin/env python3
"""Run an opt-in KASAN negative boot and require its expected failure report."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
BOOT_SMOKE = REPOSITORY_ROOT / "tests" / "boot_smoke.py"
MODES = {
    "strcpy_write": "write",
    "strstr_read": "read",
    "memcpy_read": "read",
    "memcpy_write": "write",
}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", required=True)
    parser.add_argument("--timeout", type=int, default=30)
    parser.add_argument("--mode", choices=sorted(MODES), required=True)
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("--timeout must be positive")

    build_dir = Path(args.build_dir).resolve()
    serial_log = build_dir / "kernel_out.log"
    trigger_marker = f"KASAN TEST trigger mode={args.mode}"
    failure_marker = f"KASAN {MODES[args.mode]} failure="
    command = [
        sys.executable,
        str(BOOT_SMOKE),
        "--build-dir",
        str(build_dir),
        "--timeout",
        str(args.timeout),
        "--no-gdb",
        "--nographic",
        "q",
    ]
    result = subprocess.run(command, cwd=REPOSITORY_ROOT, capture_output=True, text=True, check=False)

    try:
        serial = serial_log.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        print(f"KASAN memory smoke: cannot read {serial_log}: {error}", file=sys.stderr)
        print(result.stdout, end="")
        print(result.stderr, end="", file=sys.stderr)
        return 1

    trigger_position = serial.find(trigger_marker)
    failure_position = serial.find(failure_marker)
    earlier_failure = re.search(r"KASAN (?:read|write) failure=", serial)
    if result.returncode not in (0, 124) or trigger_position < 0 or failure_position <= trigger_position or (
        earlier_failure is not None and earlier_failure.start() < trigger_position
    ):
        print(
            f"KASAN memory smoke: expected {failure_marker!r} after {trigger_marker!r}; "
            f"launcher status={result.returncode}",
            file=sys.stderr,
        )
        print("--- launcher stdout ---", file=sys.stderr)
        print(result.stdout, end="", file=sys.stderr)
        print("--- launcher stderr ---", file=sys.stderr)
        print(result.stderr, end="", file=sys.stderr)
        print("--- serial tail ---", file=sys.stderr)
        print(serial[-5000:], file=sys.stderr)
        return 1

    print(f"KASAN memory smoke PASS mode={args.mode} report={failure_marker}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
