#!/usr/bin/env python3
"""Boot the opt-in 4096-capability test and require its exact guest verdict."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
BOOT_SMOKE = REPOSITORY_ROOT / "tests" / "boot_smoke.py"
INIT_SCRIPT = REPOSITORY_ROOT / "tests" / "capability_capacity_init.sh"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", required=True)
    parser.add_argument("--timeout", required=True, type=int)
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")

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
        "--measure-startup",
        "--startup-samples",
        "1",
        "--init-script",
        str(INIT_SCRIPT),
        "--expect-marker",
        "capability-capacity: PASS entries=4096 limit=4096 receive-rollback=PASS",
        "--expect-marker",
        "capability-capacity: guest acceptance passed",
        "--expect-marker",
        "capability-capacity: init hook PASS",
        "q",
    ]
    return subprocess.run(command, cwd=REPOSITORY_ROOT, check=False).returncode


if __name__ == "__main__":
    raise SystemExit(main())
