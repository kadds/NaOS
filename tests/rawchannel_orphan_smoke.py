#!/usr/bin/env python3
"""Run the opt-in RawChannel orphan-cycle guest smoke."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
BOOT_SMOKE = REPOSITORY_ROOT / "tests" / "boot_smoke.py"
INIT_SCRIPT = REPOSITORY_ROOT / "tests" / "rawchannel_orphan_init.sh"
KERNEL_MARKER = "rawchannel-orphan-test: PASS reaped=2"
USER_MARKER = "rawchannel-orphan: guest acceptance passed"
INIT_MARKER = "rawchannel-orphan: init hook PASS"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", required=True)
    parser.add_argument("--timeout", type=int, required=True)
    parser.add_argument("emulator_name", choices=["q"])
    parser.add_argument("qemu_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = [
        sys.executable,
        str(BOOT_SMOKE),
        "--build-dir",
        args.build_dir,
        "--timeout",
        str(args.timeout),
        "--no-gdb",
        "--nographic",
        "--check-boot",
        "--init-script",
        str(INIT_SCRIPT),
        "--expect-marker",
        KERNEL_MARKER,
        "--expect-marker-count",
        KERNEL_MARKER,
        "1",
        "--expect-marker",
        USER_MARKER,
        "--expect-marker",
        INIT_MARKER,
        args.emulator_name,
        *args.qemu_args,
    ]
    result = subprocess.run(command, cwd=REPOSITORY_ROOT, check=False)
    return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
