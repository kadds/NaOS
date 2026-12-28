#!/usr/bin/env python3
"""Create and edit NaOS disk images directly, without loop devices or sudo."""

from __future__ import annotations

import argparse
import json
import math
import os
import posixpath
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path
from typing import Iterator, Sequence


from build_paths import build_paths, resolve_build_directory


SECTOR_SIZE = 512
PARTITION_NUMBER = 1
FSTOOL_INSTALL_HINT = "cargo install --git https://github.com/KarpelesLab/fstool --locked --force fstool"
GRUB_I386_PC_DIRECTORY = Path("/usr/lib/grub/i386-pc")
GRUB_CORE_LBA = 1
_EXT4_ACTIVE_BATCH: dict[Path, Path] = {}


class DiskError(RuntimeError):
    """A disk-image lifecycle error suitable for command-line output."""


def image_path(image_file: str | Path) -> Path:
    """Resolve an image path without changing the caller's working directory."""
    return Path(image_file).expanduser().resolve()


def command_text(command: Sequence[str]) -> str:
    return shlex.join(command)


def run(
    command: Sequence[str], *, input_text: str | None = None, check: bool = True
) -> subprocess.CompletedProcess[str]:
    """Run a text command without shell interpolation and report useful failures."""
    print(f"> {command_text(command)}")
    process = subprocess.run(
        command,
        input=input_text,
        text=True,
        capture_output=True,
        check=False,
    )
    if check and process.returncode != 0:
        details = (process.stderr or process.stdout).strip()
        suffix = f": {details}" if details else ""
        raise DiskError(f"command failed ({process.returncode}): {command_text(command)}{suffix}")
    return process


def require_command(name: str, package_hint: str) -> str:
    command = shutil.which(name)
    if command is None:
        raise DiskError(f"required command '{name}' is unavailable; install {package_hint} and retry")
    return command


def fstool_command() -> str:
    configured = os.environ.get("NAOS_FSTOOL_EXECUTABLE")
    if configured:
        if Path(configured).is_file() and os.access(configured, os.X_OK):
            return configured
        raise DiskError(f"NAOS_FSTOOL_EXECUTABLE is not executable: {configured}")
    return require_command("fstool", FSTOOL_INSTALL_HINT)


def partition_geometry(image_file: str | Path, partition: int = PARTITION_NUMBER) -> tuple[int, int]:
    """Return a partition's byte offset and byte length from its image MBR/GPT."""
    image = image_path(image_file)
    output = run([require_command("sfdisk", "util-linux"), "--json", str(image)]).stdout
    try:
        table = json.loads(output)["partitiontable"]
        partitions = table["partitions"]

        def partition_number(node: str) -> int:
            match = re.search(r"(\d+)$", node)
            if match is None:
                raise ValueError(f"partition node has no numeric suffix: {node}")
            return int(match.group(1))

        entry = next(
            item
            for item in partitions
            if partition_number(item["node"]) == partition
        )
        return int(entry["start"]) * SECTOR_SIZE, int(entry["size"]) * SECTOR_SIZE
    except (KeyError, StopIteration, TypeError, ValueError) as error:
        raise DiskError(f"partition {partition} is not available in {image}") from error


def image_target(image_file: str | Path, partition: int = PARTITION_NUMBER) -> str:
    return f"{image_path(image_file)}:{partition}"


def filesystem_kind(image_file: str | Path, partition: int = PARTITION_NUMBER) -> str | None:
    """Probe a partition filesystem (ext4 superblock first, then fstool for FAT/exFAT)."""
    image = image_path(image_file)
    try:
        offset, size = partition_geometry(image, partition)
    except DiskError:
        return None
    if size >= 2048 and image.is_file() and image.stat().st_size >= offset + 2048:
        with image.open("rb") as f:
            f.seek(offset + 1024 + 0x38)
            if f.read(2) == b"\x53\xef":
                return "ext4"
    process = run([fstool_command(), "info", image_target(image, partition)], check=False)
    if process.returncode != 0:
        return None
    match = re.search(r"^fs kind:\s+(\S+)", process.stdout, flags=re.MULTILINE)
    return match.group(1).lower() if match else None


def extract_partition(image_file: Path, destination_file: Path, offset: int, size: int) -> None:
    """Extract a partition slice from an image file using regular-file I/O."""
    if image_file.stat().st_size < offset + size:
        raise DiskError(f"partition extends beyond image size: {image_file}")
    with image_file.open("rb") as source, destination_file.open("wb") as destination:
        source.seek(offset)
        remaining = size
        while remaining:
            chunk = source.read(min(1024 * 1024, remaining))
            if not chunk:
                raise DiskError("short read while extracting partition")
            destination.write(chunk)
            remaining -= len(chunk)


@contextmanager
def ext4_batch(image_file: str | Path, partition: int = PARTITION_NUMBER) -> Iterator[Path]:
    """Extract an ext4 partition once, apply multiple debugfs ops, and commit once."""
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH:
        yield _EXT4_ACTIVE_BATCH[image]
        return
    offset, size = partition_geometry(image, partition)
    with tempfile.TemporaryDirectory(prefix="naos-ext4-batch-", dir=image.parent) as directory:
        part_img = Path(directory) / "p1.ext4"
        extract_partition(image, part_img, offset, size)
        _EXT4_ACTIVE_BATCH[image] = part_img
        try:
            yield part_img
        finally:
            _EXT4_ACTIVE_BATCH.pop(image, None)
        copy_into_partition(image, part_img, offset, size)


def _debugfs_run(part_img: Path, commands: str, *, write: bool = False, check: bool = True) -> subprocess.CompletedProcess[str]:
    debugfs = require_command("debugfs", "e2fsprogs")
    cmd = [debugfs]
    if write:
        cmd.append("-w")
    cmd.append(str(part_img))
    return run(cmd, input_text=commands, check=check)


def _debugfs_quote(value: str) -> str:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _ext4_stat(part_img: Path, guest_path: str) -> str | None:
    proc = _debugfs_run(part_img, f"stat {_debugfs_quote(guest_path)}\n", write=False, check=False)
    if proc.returncode != 0 or "File not found" in proc.stderr or "Inode:" not in proc.stdout:
        return None
    return proc.stdout


def mkext4(image_file: str | Path, label: str = "NAOS_ROOT") -> None:
    """Format p1 as ext4 without root privileges or loop devices."""
    image = image_path(image_file)
    if not image.is_file():
        raise DiskError(f"disk image does not exist: {image}; run 'disk.py create' first")
    offset, size = partition_geometry(image)
    current = filesystem_kind(image)
    if current == "ext4":
        print("p1 is already ext4; leaving it unchanged")
        return
    if current is not None:
        raise DiskError(f"refusing to replace existing {current} filesystem on p1")

    mkfs = require_command("mkfs.ext4", "e2fsprogs")
    with tempfile.TemporaryDirectory(prefix="naos-ext4-format-", dir=image.parent) as directory:
        formatted = Path(directory) / "filesystem.ext4"
        with formatted.open("wb") as f:
            f.truncate(size)
        run(
            [
                mkfs,
                "-F",
                "-q",
                "-b",
                "4096",
                "-L",
                label,
                "-O",
                "^orphan_file,^metadata_csum_seed",
                "-E",
                "root_owner=0:0",
                str(formatted),
            ]
        )
        copy_into_partition(image, formatted, offset, size)
    print(f"formatted p1 as ext4 at byte offset {offset} ({size} bytes)")


def copy_into_partition(image_file: Path, source_file: Path, offset: int, size: int) -> None:
    """Copy a freshly formatted filesystem into an image partition using regular-file I/O."""
    if source_file.stat().st_size != size:
        raise DiskError(
            f"fstool produced {source_file.stat().st_size} bytes, expected exactly {size} bytes for p1"
        )
    if image_file.stat().st_size < offset + size:
        raise DiskError(f"partition p1 extends beyond image size: {image_file}")
    with source_file.open("rb") as source, image_file.open("r+b") as destination:
        destination.seek(offset)
        remaining = size
        while remaining:
            chunk = source.read(min(1024 * 1024, remaining))
            if not chunk:
                raise DiskError("short read from fstool's formatted image")
            destination.write(chunk)
            remaining -= len(chunk)
        destination.flush()
        os.fsync(destination.fileno())


def format_partition(image_file: str | Path, filesystem: str) -> None:
    """Format p1 as FAT32 or exFAT without opening a block device."""
    if filesystem not in {"fat32", "exfat"}:
        raise DiskError(f"unsupported filesystem: {filesystem}")
    image = image_path(image_file)
    if not image.is_file():
        raise DiskError(f"disk image does not exist: {image}; run 'disk.py create' first")
    offset, size = partition_geometry(image)
    current = filesystem_kind(image)
    accepted = {"fat32", "vfat"} if filesystem == "fat32" else {"exfat"}
    if current in accepted:
        print(f"p1 is already {filesystem}; leaving it unchanged")
        return
    if current is not None:
        raise DiskError(f"refusing to replace existing {current} filesystem on p1")

    with tempfile.TemporaryDirectory(prefix="naos-fstool-format-") as directory:
        formatted = Path(directory) / "filesystem.img"
        run(
            [
                fstool_command(),
                "create",
                "--type",
                filesystem,
                "--size",
                f"{size}B",
                "--output",
                str(formatted),
            ]
        )
        copy_into_partition(image, formatted, offset, size)
    print(f"formatted p1 as {filesystem} at byte offset {offset} ({size} bytes)")


def mkfat(image_file: str | Path) -> None:
    """Format p1 as FAT32 through fstool."""
    format_partition(image_file, "fat32")


def mkexfat(image_file: str | Path) -> None:
    """Format p1 as exFAT through fstool."""
    format_partition(image_file, "exfat")


def add_file(
    image_file: str | Path,
    host_file: str | Path,
    guest_path: str,
    *,
    replace: bool = False,
) -> None:
    """Copy a host file into p1, preserving identical entries on replacement."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    source = Path(host_file).expanduser().resolve()
    if not source.is_file():
        raise DiskError(f"host source is not a file: {source}")
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        mode = 0o100755 if os.access(source, os.X_OK) else 0o100644
        with ext4_batch(image) as part_img:
            cmds: list[str] = []
            if replace and _ext4_stat(part_img, guest_path) is not None:
                cmds.append(f"rm {_debugfs_quote(guest_path)}")
            cmds.append(f"write {_debugfs_quote(str(source))} {_debugfs_quote(guest_path)}")
            cmds.append(f"set_inode_field {_debugfs_quote(guest_path)} uid 0")
            cmds.append(f"set_inode_field {_debugfs_quote(guest_path)} gid 0")
            cmds.append(f"set_inode_field {_debugfs_quote(guest_path)} mode 0{mode:o}")
            _debugfs_run(part_img, "\n".join(cmds) + "\n", write=True)
        return
    if replace and entry_exists(image_file, guest_path):
        if read_file(image_file, guest_path) == source.read_bytes():
            return
        run([fstool_command(), "rm", image_target(image_file), guest_path])
    run([fstool_command(), "add", image_target(image_file), str(source), guest_path])


def add_symlink(
    image_file: str | Path,
    target: str,
    guest_path: str,
    *,
    replace: bool = True,
) -> None:
    """Create a symbolic link inside an ext4 p1 partition."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    image = image_path(image_file)
    with ext4_batch(image) as part_img:
        cmds: list[str] = []
        if replace and _ext4_stat(part_img, guest_path) is not None:
            cmds.append(f"rm {_debugfs_quote(guest_path)}")
        cmds.append(f"symlink {_debugfs_quote(guest_path)} {_debugfs_quote(target)}")
        cmds.append(f"set_inode_field {_debugfs_quote(guest_path)} uid 0")
        cmds.append(f"set_inode_field {_debugfs_quote(guest_path)} gid 0")
        _debugfs_run(part_img, "\n".join(cmds) + "\n", write=True)


def _ext4_stat_inode_and_links(stat_out: str) -> tuple[int, int] | None:
    ino_match = re.search(r"Inode:\s+(\d+)", stat_out)
    links_match = re.search(r"Links:\s+(\d+)", stat_out)
    if ino_match is None or links_match is None:
        return None
    return int(ino_match.group(1)), int(links_match.group(1))


def add_hardlink(
    image_file: str | Path,
    target_guest_path: str,
    link_guest_path: str,
    *,
    replace: bool = True,
) -> None:
    """Create a hard link inside an ext4 p1 partition and maintain i_links_count."""
    if not target_guest_path.startswith("/") or not link_guest_path.startswith("/"):
        raise DiskError(
            f"hardlink paths must be absolute: {target_guest_path} -> {link_guest_path}"
        )
    image = image_path(image_file)
    with ext4_batch(image) as part_img:
        target_stat = _ext4_stat(part_img, target_guest_path)
        if target_stat is None:
            raise DiskError(f"hardlink target does not exist: {target_guest_path}")
        target_info = _ext4_stat_inode_and_links(target_stat)
        if target_info is None:
            raise DiskError(f"failed to parse stat for hardlink target: {target_guest_path}")
        target_ino, target_links = target_info

        existing_stat = _ext4_stat(part_img, link_guest_path)
        if existing_stat is not None:
            existing_info = _ext4_stat_inode_and_links(existing_stat)
            if existing_info is not None and existing_info[0] == target_ino:
                return
            if not replace:
                raise DiskError(f"hardlink destination already exists: {link_guest_path}")
            _debugfs_run(part_img, f"rm {_debugfs_quote(link_guest_path)}\n", write=True)

        # debugfs `ln` creates the directory entry without bumping i_links_count,
        # so update links_count explicitly to keep the filesystem e2fsck-clean.
        cmds = [
            f"ln {_debugfs_quote(target_guest_path)} {_debugfs_quote(link_guest_path)}",
            f"set_inode_field {_debugfs_quote(target_guest_path)} links_count {target_links + 1}",
        ]
        _debugfs_run(part_img, "\n".join(cmds) + "\n", write=True)


def remove_file(image_file: str | Path, guest_path: str) -> None:
    """Remove a file from an image partition when it exists."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        with ext4_batch(image) as part_img:
            if _ext4_stat(part_img, guest_path) is not None:
                _debugfs_run(part_img, f"rm {_debugfs_quote(guest_path)}\n", write=True)
        return
    if entry_exists(image_file, guest_path):
        run([fstool_command(), "rm", image_target(image_file), guest_path])


def read_file(image_file: str | Path, guest_path: str) -> bytes:
    """Read a file from an image partition without mounting it."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        with ext4_batch(image) as part_img:
            with tempfile.NamedTemporaryFile(prefix="naos-ext4-cat-", delete=False) as tmp:
                tmp_path = Path(tmp.name)
            try:
                _debugfs_run(
                    part_img,
                    f"dump {_debugfs_quote(guest_path)} {_debugfs_quote(str(tmp_path))}\n",
                    write=False,
                )
                return tmp_path.read_bytes()
            finally:
                tmp_path.unlink(missing_ok=True)
    command = [fstool_command(), "cat", image_target(image_file), guest_path]
    print(f"> {command_text(command)}")
    process = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    if process.returncode != 0:
        details = process.stderr.decode(errors="replace").strip()
        suffix = f": {details}" if details else ""
        raise DiskError(f"command failed ({process.returncode}): {command_text(command)}{suffix}")
    return process.stdout


def create(image_file: str | Path, size: str = "384M", fs_type: str = "ext4") -> None:
    """Create a raw image with a DOS partition table and a single p1 slot."""
    image = image_path(image_file)
    if image.exists():
        print(f"disk image already exists: {image}")
        return
    part_type = "83" if fs_type == "ext4" else "c"
    qemu_img = require_command("qemu-img", "qemu-img")
    sfdisk = require_command("sfdisk", "util-linux")
    image.parent.mkdir(parents=True, exist_ok=True)
    run([qemu_img, "create", "-f", "raw", str(image), size])
    try:
        run(
            [sfdisk, "--no-reread", "--no-tell-kernel", str(image)],
            input_text=f"label: dos\nunit: sectors\n\nstart=2048, type={part_type}, bootable\n",
        )
    except DiskError:
        image.unlink(missing_ok=True)
        raise
    print(f"created {image} ({size}) with DOS partition p1 (type={part_type})")


def mount(image_file: str | Path) -> None:
    """Validate p1 for direct-image access; no host mount is performed."""
    image = image_path(image_file)
    kind = filesystem_kind(image)
    if kind is None:
        raise DiskError(f"p1 is not a recognized filesystem in {image}; run mkext4, mkfat, or mkexfat first")
    print(f"direct image mode: p1 is {kind}; no loop device or host mount is needed")


def directory_exists(image_file: str | Path, guest_path: str) -> bool:
    """Return whether ``guest_path`` names a directory in the image."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        with ext4_batch(image) as part_img:
            st = _ext4_stat(part_img, guest_path)
            return st is not None and "Type: directory" in st
    process = run(
        [fstool_command(), "ls", image_target(image_file), guest_path],
        check=False,
    )
    return process.returncode == 0


def ensure_directory(image_file: str | Path, guest_path: str) -> None:
    """Create each missing component of an absolute image directory path."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        with ext4_batch(image) as part_img:
            current = ""
            cmds: list[str] = []
            for component in guest_path.strip("/").split("/"):
                if not component:
                    continue
                current += f"/{component}"
                if _ext4_stat(part_img, current) is not None:
                    continue
                cmds.append(f"mkdir {_debugfs_quote(current)}")
                cmds.append(f"set_inode_field {_debugfs_quote(current)} uid 0")
                cmds.append(f"set_inode_field {_debugfs_quote(current)} gid 0")
                cmds.append(f"set_inode_field {_debugfs_quote(current)} mode 040755")
            if cmds:
                _debugfs_run(part_img, "\n".join(cmds) + "\n", write=True)
        return
    current = ""
    for component in guest_path.strip("/").split("/"):
        if not component:
            continue
        current += f"/{component}"
        if directory_exists(image_file, current):
            continue
        run(
            [fstool_command(), "shell", image_target(image_file)],
            input_text=f"mkdir {shlex.quote(current)}\nquit\n",
        )
        if not directory_exists(image_file, current):
            raise DiskError(f"failed to create directory {current} in {image_path(image_file)}")


def install_bios_grub(image_file: str | Path, config: bytes) -> None:
    """Install a rootless BIOS GRUB loader and its config into p1."""
    image = image_path(image_file)
    if not image.is_file():
        raise DiskError(f"disk image does not exist: {image}")
    kind = "ext4" if image in _EXT4_ACTIVE_BATCH else filesystem_kind(image)
    if kind not in {"ext4", "fat32", "vfat", "exfat"}:
        raise DiskError(f"p1 is not a supported filesystem in {image}; format it before installing GRUB")

    grub_mkimage = shutil.which("grub-mkimage")
    if grub_mkimage is None or not GRUB_I386_PC_DIRECTORY.is_dir():
        raise DiskError("BIOS GRUB tools are unavailable; install grub-pc-bin")

    with tempfile.TemporaryDirectory(prefix="naos-grub-", dir=image.parent) as directory:
        stage = Path(directory)
        core_path = stage / "core.img"
        run(
            [
                grub_mkimage,
                "-O",
                "i386-pc",
                "-o",
                str(core_path),
                "-p",
                "(hd0,msdos1)/boot/grub",
                "biosdisk",
                "part_msdos",
                "ext2",
                "exfat",
                "fat",
                "multiboot2",
                "configfile",
                "normal",
            ]
        )

        core = bytearray(core_path.read_bytes())
        core_sectors = math.ceil(len(core) / SECTOR_SIZE)
        if core_sectors <= 1:
            raise DiskError("GRUB core image is unexpectedly small")
        if GRUB_CORE_LBA + core_sectors >= 2048:
            raise DiskError("GRUB core image does not fit in the post-MBR gap")
        core.extend(b"\0" * (core_sectors * SECTOR_SIZE - len(core)))
        core[0x1E8:0x1F4] = b"\0" * 12
        core[0x1F4:0x200] = struct.pack("<QHH", GRUB_CORE_LBA + 1, core_sectors - 1, 0x820)

        boot = bytearray((GRUB_I386_PC_DIRECTORY / "boot.img").read_bytes())
        if len(boot) != SECTOR_SIZE:
            raise DiskError("GRUB boot.img is not one sector")
        original_mbr = image.read_bytes()[:SECTOR_SIZE]
        boot[0x5C:0x64] = struct.pack("<Q", GRUB_CORE_LBA)
        boot[0x64] = 0xFF
        boot[0x66:0x68] = b"\x90\x90"
        boot[0x1B8:0x1FE] = original_mbr[0x1B8:0x1FE]

        with image.open("r+b") as destination:
            destination.seek(GRUB_CORE_LBA * SECTOR_SIZE)
            destination.write(core)
            destination.seek(0)
            destination.write(boot)
            destination.flush()
            os.fsync(destination.fileno())

        ensure_directory(image, "/boot/grub/i386-pc")
        config_path = stage / "grub.cfg"
        config_path.write_bytes(config)
        add_file(image, config_path, "/boot/grub/grub.cfg", replace=True)

        # normal.mod loads additional commands and filesystem helpers from
        # this directory at boot, so retain the complete platform module set.
        if kind == "ext4":
            with ext4_batch(image) as part_img:
                cmds: list[str] = []
                for module in sorted(GRUB_I386_PC_DIRECTORY.iterdir()):
                    if module.is_file():
                        dst = f"/boot/grub/i386-pc/{module.name}"
                        if _ext4_stat(part_img, dst) is not None:
                            cmds.append(f"rm {_debugfs_quote(dst)}")
                        cmds.append(f"write {_debugfs_quote(str(module))} {_debugfs_quote(dst)}")
                        cmds.append(f"set_inode_field {_debugfs_quote(dst)} uid 0")
                        cmds.append(f"set_inode_field {_debugfs_quote(dst)} gid 0")
                if cmds:
                    _debugfs_run(part_img, "\n".join(cmds) + "\n", write=True)
        else:
            for module in sorted(GRUB_I386_PC_DIRECTORY.iterdir()):
                if module.is_file():
                    add_file(image, module, f"/boot/grub/i386-pc/{module.name}", replace=True)


def entry_exists(image_file: str | Path, guest_path: str) -> bool:
    """Return whether a file-system entry exists, without reading its data."""
    if not guest_path.startswith("/"):
        raise DiskError(f"guest path must be absolute: {guest_path}")
    normalized = posixpath.normpath(guest_path)
    if normalized == "/":
        return True
    image = image_path(image_file)
    if image in _EXT4_ACTIVE_BATCH or filesystem_kind(image) == "ext4":
        with ext4_batch(image) as part_img:
            return _ext4_stat(part_img, normalized) is not None
    parent = posixpath.dirname(normalized) or "/"
    name = posixpath.basename(normalized)
    process = run(
        [fstool_command(), "ls", image_target(image_file), parent],
        check=False,
    )
    if process.returncode != 0:
        return False
    for line in process.stdout.splitlines():
        fields = line.split("\t", 2)
        if len(fields) == 3 and fields[2] == name:
            return True
    return False


def umount(image_file: str | Path) -> None:
    """Finalize direct-image access; fstool mutations are already flushed."""
    print(f"direct image mode: no host mount to detach for {image_path(image_file)}")


def add_image_option(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--build-dir",
        help="CMake build directory owning the image (default: build or the only build-* directory)",
    )
    parser.add_argument(
        "-i",
        "--input",
        help="raw disk image (default: <build-dir>/image/disk.img)",
    )


def image_argument(args: argparse.Namespace) -> str:
    """Resolve an explicit image or the selected build-local disk image."""
    if args.input:
        return args.input
    return str(build_paths(resolve_build_directory(args.build_dir)).disk_image)


def parse_arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    create_parser = subparsers.add_parser("create", help="create disk.img and a DOS p1 partition")
    add_image_option(create_parser)
    create_parser.add_argument("--size", default="96M", help="raw image size for a new disk (default: 96M)")

    commands = (
        ("mkext4", "format p1 as ext4"),
        ("mkfat", "format p1 as FAT32"),
        ("mkexfat", "format p1 as exFAT"),
        ("add", "copy a host file into p1"),
        ("cat", "print a file from p1"),
        ("mount", "validate p1 in direct-image mode"),
        ("umount", "flush/no-op direct-image detach"),
    )
    for name, help_text in commands:
        subparser = subparsers.add_parser(name, help=help_text)
        add_image_option(subparser)
        if name == "add":
            subparser.add_argument("source")
            subparser.add_argument("destination")
        elif name == "cat":
            subparser.add_argument("path")
    return parser.parse_args()


def main() -> int:
    args = parse_arguments()
    try:
        image = image_argument(args)
        if args.command == "create":
            create(image, args.size)
        elif args.command == "mkext4":
            mkext4(image)
        elif args.command == "mkfat":
            mkfat(image)
        elif args.command == "mkexfat":
            mkexfat(image)
        elif args.command == "add":
            add_file(image, args.source, args.destination)
        elif args.command == "cat":
            sys.stdout.buffer.write(read_file(image, args.path))
        elif args.command == "mount":
            mount(image)
        elif args.command == "umount":
            umount(image)
        return 0
    except (DiskError, OSError, ValueError) as error:
        print(f"disk: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
