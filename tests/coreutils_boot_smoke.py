#!/usr/bin/env python3
"""Boot the selected built image and verify the opt-in coreutils smoke."""

import argparse
from pathlib import Path
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()
    build_dir = args.build_dir.resolve()
    with (build_dir / "coreutils-launch.log").open("w") as output:
        launcher = subprocess.Popen(
            [
                sys.executable, str(ROOT / "util/run.py"),
                "--build-dir", str(build_dir), "q", "--iso", "--nographic",
                "--no-gdb", "--timeout", str(args.timeout), "--init-script",
                str(ROOT / "tests/coreutils_init.sh"),
            ],
            cwd=ROOT,
            stdout=output,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        status = launcher.wait()
    serial = (build_dir / "kernel_out.log").read_text(errors="replace")
    if status != 0 or "coreutils-smoke: status=0" not in serial:
        print("coreutils smoke failed; inspect", build_dir / "kernel_out.log")
        return 1
    if any(marker in serial for marker in ("coreutils-smoke: status=1", "PANIC:", "Kernel Oops")):
        return 1
    print("coreutils smoke passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
