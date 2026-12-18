#!/usr/bin/env python3
"""Run the opt-in Virtio Block MSI-X and data-path smoke on a private disk."""

from __future__ import annotations

import argparse
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPOSITORY_ROOT / "util"))
import disk as disk_util


DISK_BYTES = 32 * 1024 * 1024
PERSIST_MARKER = "/etc/naos-virtio-root-persist"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--build-dir", required=True, type=Path)
    parser.add_argument("--timeout", required=True, type=int)
    parser.add_argument("--uefi", action="store_true")
    parser.add_argument("--disk-boot", action="store_true", help="boot BIOS GRUB from the FAT32 root disk")
    parser.add_argument("--terminal-fault", action="store_true")
    parser.add_argument("--gdb-port", help="enable the QEMU GDB server on this TCP port")
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    if args.uefi and args.disk_boot:
        parser.error("--uefi requires the ISO boot path")

    build_dir = args.build_dir.resolve()
    test_device = "virtio-blk-pci,drive=blk0,disable-legacy=on,iommu_platform=on"
    if args.disk_boot:
        test_device += ",bootindex=2"
    image_dir = build_dir / "image"
    image_dir.mkdir(parents=True, exist_ok=True)
    disk_image: Path | None = None
    token: str | None = None
    result_code = 1
    # Limit catalog access to this opt-in hook. The interactive shell and
    # normal boot configset retain their existing namespace.
    manifest = (build_dir / "bin/system/services.toml").read_text(encoding="utf-8")
    hook = "[session.hook_namespace]\nconnect = ["
    if manifest.count(hook) != 1:
        raise RuntimeError("expected a single hook namespace connect list")
    grant = ('\n  { uri = "naos://system/pci/block-device-catalog", protocol = "PciBlockDeviceCatalog", '
             'rights = ["invoke", "pci_block_catalog_list", "pci_block_catalog_open"] },')
    with tempfile.NamedTemporaryFile(dir=build_dir, suffix=".toml", delete=False) as config:
        config.write(manifest.replace(hook, hook + grant).encode())
    try:
        descriptor, disk_image_name = tempfile.mkstemp(
            prefix="virtio-blk-msix-smoke-", suffix=".img", dir=image_dir
        )
        disk_image = Path(disk_image_name)
        try:
            os.ftruncate(descriptor, DISK_BYTES)
        finally:
            os.close(descriptor)

        def boot_command(init_script: Path, extra_markers: tuple[str, ...], *, run_block_smoke: bool) -> list[str]:
            command = [
                sys.executable,
                str(REPOSITORY_ROOT / "tests" / "boot_smoke.py"),
                "--build-dir",
                str(build_dir),
                "--timeout",
                str(args.timeout),
                *(["--gdb-port", args.gdb_port] if args.gdb_port else ["--no-gdb"]),
                *(["--uefi"] if args.uefi else []),
                "--intel-iommu-ir",
                "--acpi-ssdt",
                str(build_dir / "acpi-test-fixtures" / "qemu_virtio_blk_ssdt.aml"),
                "--init-manifest", config.name,
                "--init-script",
                str(init_script),
                "--qemu-drive",
                f"file={disk_image},format=raw,if=none,id=blk0",
                "--qemu-device",
                test_device,
                "--expect-qemu-exit",
                "--expect-marker",
                "initd: INFO: service=ttyd ready",
                "--expect-marker",
                "PCI device resource attestation bound address=0000:00:03.0",
                "--expect-marker",
                "PCI device resource attestation bound address=0000:00:04.0",
                "--expect-marker",
                "Virtio block provider registered address=0000:00:03.0",
                "--expect-marker",
                "Virtio block provider registered address=0000:00:04.0",
                "--expect-marker",
                "Virtio block online",
                "--expect-marker",
                "reboot: submitting PlatformPowerControl reboot request",
            ]
            if args.terminal_fault:
                command.extend(
                    [
                        "--qemu-trace-event",
                        "vtd_dmar_fault",
                        "--expect-marker",
                        "Virtio test injected unmapped DMA IOVA=0x20000000",
                        "--expect-marker",
                        "Virtio DMA fault iova=0x20000000",
                        "--expect-marker",
                        "Virtio block fault smoke received the expected BlockDevice EIO",
                        "--expect-marker",
                        "Virtio failure path dropped its MSI-X route capability",
                        "--expect-marker",
                        "Virtio block fault smoke waiting for catalog cleanup",
                        "--expect-marker",
                        "removed PCI block provider after driver exit address=0000:00:03.0 factory_id=1",
                        "--expect-marker",
                        "Virtio block fault smoke received a catalog snapshot after driver exit",
                        "--expect-marker",
                        "Virtio block fault smoke observed its provider missing from the catalog",
                        "--expect-marker",
                        "Virtio block fault smoke verified terminal DMA failure and catalog removal",
                        "--expect-marker",
                        "PCI DMA domain teardown complete segment=0 bus=0 device=3 function=0",
                        "--expect-marker",
                        "PCI MSI route teardown complete segment=0 bus=0 device=3 function=0",
                        "--expect-qemu-trace-regex",
                        r"vtd_dmar_fault sid 0x18 fault [0-9]+ addr 0x20000000 write 0",
                    ]
                )
            else:
                command.extend(["--qemu-trace-event", "vtd_ir_remap_msi_req"])
                if run_block_smoke:
                    command.extend(
                        [
                            "--expect-marker",
                            "Virtio block smoke verified write, flush and read-back through BlockDevice",
                        ]
                    )
                command.extend(
                    ["--expect-qemu-trace-regex", r"vtd_ir_remap_msi_req addr 0xfee000[0-9a-f]+ data 0x0"]
                )
            for marker in extra_markers:
                command.extend(["--expect-marker", marker])
            command.extend(["q", "--machine", "q35"])
            if not args.disk_boot:
                command.append("--iso")
            command.extend(["-m", "512", "-n", "--no-reboot"])
            return command

        if args.terminal_fault:
            init_script = REPOSITORY_ROOT / "tests" / "virtio_block_fault_init.sh"
            command = boot_command(init_script, (), run_block_smoke=False)
            result_code = subprocess.run(command, cwd=REPOSITORY_ROOT, check=False).returncode
        else:
            token = secrets.token_hex(16)
            template = (REPOSITORY_ROOT / "tests" / "virtio_block_root_persist_init.sh").read_text(encoding="utf-8")
            if template.count("@TOKEN@") != 1:
                raise RuntimeError("root persistence init script must contain one @TOKEN@ placeholder")
            with tempfile.TemporaryDirectory(prefix="naos-root-persist-") as temporary:
                init_script = Path(temporary) / "init.sh"
                init_script.write_text(template.replace("@TOKEN@", token), encoding="utf-8")
                first = boot_command(
                    init_script,
                    (f"Virtio root filesystem persistence marker flushed token={token}",),
                    run_block_smoke=True,
                )
                first_result = subprocess.run(first, cwd=REPOSITORY_ROOT, check=False)
                if first_result.returncode != 0:
                    result_code = first_result.returncode
                else:
                    root_image = build_dir / "image" / "disk.img"
                    shutil.copyfile(
                        build_dir / "kernel_out.log", build_dir / "virtio-root-first-boot.log"
                    )
                    if disk_util.read_file(root_image, PERSIST_MARKER) != (token + "\n").encode():
                        print("first boot did not persist the exact root marker", file=sys.stderr)
                    else:
                        second = boot_command(
                            init_script,
                            (f"Virtio root filesystem persistence verified token={token}",),
                            run_block_smoke=False,
                        )
                        result_code = subprocess.run(
                            second, cwd=REPOSITORY_ROOT, check=False
                        ).returncode
                        if result_code == 0 and disk_util.entry_exists(root_image, PERSIST_MARKER):
                            print("second boot did not persist root marker removal", file=sys.stderr)
                            result_code = 1
    finally:
        Path(config.name).unlink(missing_ok=True)
        if disk_image is not None:
            try:
                disk_image.unlink(missing_ok=True)
            except OSError as error:
                print(f"failed to remove temporary Virtio test disk {disk_image}: {error}", file=sys.stderr)
                if result_code == 0:
                    result_code = 1
        if token is not None:
            root_image = build_dir / "image" / "disk.img"
            try:
                if (
                    disk_image is not None
                    and root_image.is_file()
                    and disk_util.entry_exists(root_image, PERSIST_MARKER)
                ):
                    stored_token = disk_util.read_file(root_image, PERSIST_MARKER)
                    if stored_token == (token + "\n").encode():
                        disk_util.remove_file(root_image, PERSIST_MARKER)
                    else:
                        print(
                            f"leaving root persistence marker with non-matching token in {root_image}",
                            file=sys.stderr,
                        )
            except Exception as error:
                print(f"failed to clean root persistence marker from {root_image}: {error}", file=sys.stderr)
                if result_code == 0:
                    result_code = 1
    return result_code


if __name__ == "__main__":
    raise SystemExit(main())
