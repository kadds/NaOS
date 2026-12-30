#!/usr/bin/env python3
"""Exercise system-root failures in QEMU and verify that startup fails closed."""

from __future__ import annotations

import argparse
import hashlib
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "util"))
import disk


def digest(path: Path) -> bytes:
    sha = hashlib.sha256()
    with path.open("rb") as image:
        while data := image.read(1024 * 1024):
            sha.update(data)
    return sha.digest()


def damaged_ext4(image: Path) -> None:
    disk.create(image)
    disk.mkext4(image)
    offset, _ = disk.partition_geometry(image)
    with image.open("r+b") as stream:
        # Corrupt the primary ext4 superblock magic (at offset + 1024 + 0x38).
        stream.seek(offset + 1024 + 0x38)
        stream.write(b"\0\0")


def damaged_fat(image: Path) -> None:
    disk.create(image)
    disk.mkfat(image)
    offset, _ = disk.partition_geometry(image)
    with image.open("r+b") as stream:
        stream.seek(offset)
        boot = stream.read(disk.SECTOR_SIZE)
        backup_sector = int.from_bytes(boot[50:52], "little")
        stream.seek(offset + (backup_sector + 1) * disk.SECTOR_SIZE - 2)
        stream.write(b"\0\0")
        stream.seek(offset + disk.SECTOR_SIZE - 2)
        stream.write(b"\0\0")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int)
    parser.add_argument(
        "case",
        choices=("missing", "damaged-ext4", "damaged-fat", "worker-exit", "driver-exit"),
    )
    args = parser.parse_args()
    build = args.build_dir.resolve()
    early_failure = args.case in {"missing", "damaged-ext4", "damaged-fat"}
    timeout = args.timeout if args.timeout is not None else (25 if early_failure else 45)
    command = [
        sys.executable,
        str(ROOT / "tests" / "boot_smoke.py"),
        "--build-dir", str(build),
        "--timeout", str(timeout),
        "--no-gdb",
    ]

    def expect(marker: str) -> None:
        command.extend(("--expect-marker", marker))

    with tempfile.TemporaryDirectory(prefix="root-failure-", dir=build) as temporary:
        scratch = Path(temporary)
        image = None
        if args.case == "missing":
            command.append("--no-system-disk")
            expect("PCI block catalog online entries=0")
        elif args.case in {"damaged-ext4", "damaged-fat"}:
            image = scratch / "damaged.img"
            if args.case == "damaged-ext4":
                damaged_ext4(image)
            else:
                damaged_fat(image)
            initial_digest = digest(image)
            prefix = scratch / "root-virtio"
            subprocess.run(
                ["iasl", "-p", str(prefix), str(ROOT / "run/cfg/qemu_virtio_root.asl")],
                check=True,
            )
            command.extend((
                "--no-system-disk", "--intel-iommu-ir",
                "--acpi-ssdt", str(prefix.with_suffix(".aml")),
                "--qemu-drive", f"file={image},format=raw,if=none,id=damaged",
                "--qemu-device", "virtio-blk-pci,drive=damaged,disable-legacy=on,iommu_platform=on",
            ))
            expect("ext4d failed to acquire block volume")
        else:
            daemon = "ext4d" if args.case == "worker-exit" else "virtioblkd"
            script = scratch / "init.sh"
            script.write_text(
                f"#!/bin/sh\n/bin/naos-smoke-suite --root-peer-exit {daemon}\n",
                encoding="utf-8",
            )
            command.extend(("--init-script", str(script)))
            command.extend((
                "--expect-marker-order", "initd: INFO: configset bytes=",
                f"root fault injection stopping {daemon}", "committed system root is unavailable",
                "--forbid-marker", "schedule no preemptible",
            ))
            if args.case == "driver-exit":
                expect("system block lease lost with an active mount")
        if early_failure:
            # `start_early` can observe the service process exiting while it is
            # still waiting for readiness, before the worker monitor set has
            # been returned. In that race vfsd reports the concrete early-role
            # exit from `wait_early_ready` instead of the post-start monitor
            # wording used by the later exit path.
            expect("vfsd: ERROR: early role exited before readiness outcome=")
            command.extend(("--forbid-marker", "vfsd: INFO: initd started pid="))
        command.extend(("q", "--iso", "-n"))
        result = subprocess.run(command, cwd=ROOT, check=False)
        if image is not None and digest(image) != initial_digest:
            print("damaged FAT test image changed during failed startup", file=sys.stderr)
            return 1
        return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
