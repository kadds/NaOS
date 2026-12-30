#!/usr/bin/env python3
"""Build boot artifacts and run NaOS with build-local emulator state."""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

import disk
from build_paths import BuildDirectoryError, BuildPaths, build_paths, resolve_build_directory
from mod import run_shell, run_shell_input


REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
OVMF_PATHS = (
    Path("/usr/share/ovmf/x64/OVMF_CODE.fd"),
    Path("/usr/share/edk2/x64/OVMF.4m.fd"),
)

QEMU_GRAPHIC_ARGS = ["-display", "gtk"]
VBOX_COMMAND = "VBoxManage startvm boot"
KVM_DEVICE = Path("/dev/kvm")

# Fixed Multiboot authority tokens for the loader and the early services
# required to mount the system disk. initd is loaded from the disk later.
BOOT_MODULE_SOURCES = (
    ("ld-naos", "ld-naos"),
    ("configset", "services.toml"),
    ("platformd", "platformd"),
    ("pcied", "pcied"),
    ("vfsd", "vfsd"),
    ("rootfsd", "ext4d"),
)
# Only the root-disk driver is mandatory. Optional drivers need a matching PCI function.
# Test-only drivers such as edud are launched by opt-in smoke configurations.
OPTIONAL_BOOT_MODULE_TOKENS = frozenset({"pdrv-vio"})
MAX_BOOT_MODULES = 64
PCI_DRIVER_BOOT_MODULES = (("pdrv-vblk", "virtioblkd"), ("pdrv-vio", "virtioiod"))
EDU_BOOT_MODULE = ("pdrv-edud", "edud")
Q35_TEST_ROOT_LAYOUTS = {
    "amd": ("NAOS_EXTRA_PCI",),
    "edu": ("NAOS_EXTRA_PCI", "NAOS_EDU"),
    "edu-multi": ("NAOS_EXTRA_PCI", "NAOS_EDU", "NAOS_EDU_MULTI"),
    "rocker": ("NAOS_EXTRA_PCI", "NAOS_ROCKER"),
}
# Remove these opt-in files from a reused FAT image when the build root omits
# them. `/etc/init.sh` is only installed for an explicit smoke run.
OPTIONAL_ROOTFS_FILES = (
    "/bin/naos-smoke-suite",
    "/bin/rust-smoke-suite",
    "/bin/startup-needed-smoke",
    "/bin/dlopen-smoke-plugin.so",
    "/bin/dlopen-rust-plugin.so",
    "/bin/virtio-block-smoke",
    "/bin/virtio-io-smoke",
    "/bin/nanobox",
    "/bin/nsh",
    "/etc/init.sh",
)
# Exact paths owned by the former initramfs/root-image boot layout. Reconcile
# only these paths so existing user files elsewhere on a persistent volume stay
# untouched when a build directory or image is reused.
LEGACY_BOOT_PATHS = (
    "/bin/kernel",
    "/bin/ttyd",
    "/bin/consoled",
    "/bin/platformd",
    "/bin/pcied",
    "/bin/vfsd",
    "/bin/exfatd",
    "/bin/virtioblkd",
    "/bin/sys/rootfsd",
    "/bin/root.img",
    "/bin/sys/root.img",
    "/bin/system/root.img",
    "/bin/naos-vfsd",
    "/bin/naos-ramdiskd",
    "/bin/naos-exfatd",
    "/boot/kernel",
    "/boot/root.img",
    "/boot/init",
    "/boot/ttyd",
    "/boot/consoled",
    "/boot/platformd",
    "/boot/pcied",
    "/boot/vfsd",
    "/boot/exfatd",
    "/boot/virtioblkd",
)


def boot_module_sources(
    include_edu: bool = False, system_dir: Path | None = None
) -> tuple[tuple[str, str], ...]:
    """Return fixed boot modules plus explicitly configured PCI driver images.

    A configured image named ``pdrv-<name>`` is both the GRUB module token and
    its one-shot ServiceDirectory image URI suffix. Keeping the list explicit
    prevents stale files in a reused build directory from becoming boot modules.
    """
    drivers = PCI_DRIVER_BOOT_MODULES + ((EDU_BOOT_MODULE,) if include_edu else ())
    libraries: tuple[tuple[str, str], ...] = ()
    if system_dir is not None:
        discovered = []
        library_dir = system_dir / "lib"
        if library_dir.is_dir():
            for library in sorted(library_dir.glob("*.so")):
                token = library.name[:-3]
                if (
                    not token
                    or len(token) > 15
                    or re.fullmatch(r"[a-z0-9_-]+", token, flags=re.ASCII) is None
                ):
                    raise RunError(
                        f"shared library name cannot become a boot token: {library.name!r}"
                    )
                discovered.append((token, f"lib/{library.name}"))
        libraries = tuple(discovered)
    modules = BOOT_MODULE_SOURCES + drivers + libraries
    tokens = [token for token, _ in modules]
    if len(tokens) != len(set(tokens)):
        raise RunError("duplicate Multiboot module token")
    for token, source in drivers:
        if (
            len(token) > 15
            or re.fullmatch(r"pdrv-[a-z0-9_-]{1,10}", token, flags=re.ASCII) is None
            or not source
            or Path(source).name != source
        ):
            raise RunError(f"invalid PCI driver boot module mapping: {token!r} -> {source!r}")
    if len(modules) > MAX_BOOT_MODULES:
        raise RunError(
            f"boot image has {len(modules)} modules; kernel limit is {MAX_BOOT_MODULES}"
        )
    return modules


def module_guest_path(source_name: str) -> str:
    """Return the canonical path used by GRUB and the system-root layout."""
    if source_name == "services.toml":
        return "/etc/service/boot.toml"
    directory = "drive" if source_name in {"virtioblkd", "virtioiod", "edud"} else "sys"
    return f"/bin/{directory}/{source_name}"


def _append_pci_driver_modules(config: str, modules: tuple[tuple[str, str], ...], root: str = "") -> str:
    drivers = [(token, source) for token, source in modules if token.startswith("pdrv-")]
    if not drivers or not any(token == "pcied" for token, _ in modules):
        return config
    root_prefix = root.rstrip("/")
    anchor = f"    module2 {root_prefix}{module_guest_path('pcied')} pcied\n"
    if anchor not in config:
        raise RunError("GRUB config is missing the PCIED boot module")
    lines = "".join(
        f"    module2 {root_prefix}{module_guest_path(source)} {token}\n"
        for token, source in drivers
        if f"    module2 {root_prefix}{module_guest_path(source)} {token}\n" not in config
    )
    return config.replace(anchor, anchor + lines)


def _append_system_library_modules(
    config: str, modules: tuple[tuple[str, str], ...], root: str = ""
) -> str:
    libraries = [(token, source) for token, source in modules if source.startswith("lib/")]
    if not libraries:
        return config
    root_prefix = root.rstrip("/")
    lines = "".join(
        f"    module2 {root_prefix}{module_guest_path(source)} {token}\n"
        for token, source in libraries
    )
    return config.replace("    boot\n", lines + "    boot\n")


def _remove_missing_module_entries(
    config: str,
    modules: tuple[tuple[str, str], ...],
    system_dir: Path,
    allow_missing: tuple[str, ...] = (),
) -> str:
    allowed = set(allow_missing)
    for token, source_name in modules:
        if (system_dir / source_name).is_file():
            continue
        if token in OPTIONAL_BOOT_MODULE_TOKENS or _is_allowed_missing(token, source_name, allowed):
            config = config.replace(
                f"    module2 {module_guest_path(source_name)} {token}\n", ""
            )
    return config


class RunError(RuntimeError):
    """A build or emulator error suitable for the CLI."""


@dataclass
class QemuResult:
    """The bounded QEMU result used by the launcher."""

    returncode: int
    stdout: str
    stderr: str
    timed_out: bool


def kvm_available() -> bool:
    """Return whether the host exposes a usable KVM device node."""
    return KVM_DEVICE.is_char_device()


def positive_timeout(value: str) -> int:
    """Parse a positive QEMU timeout in seconds."""
    try:
        timeout = int(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError("timeout must be a positive integer") from error
    if timeout <= 0:
        raise argparse.ArgumentTypeError("timeout must be a positive integer")
    return timeout


def _gdb_port(value: str | None) -> int:
    if value is None:
        return 1234
    try:
        port = int(value)
    except (TypeError, ValueError) as error:
        raise ValueError(f"invalid GDB port: {value}") from error
    if not 1 <= port <= 65535:
        raise ValueError(f"GDB port must be between 1 and 65535: {port}")
    return port


def build_qemu_argv(args: argparse.Namespace, paths: BuildPaths | None = None) -> list[str]:
    """Build one QEMU argv for ISO, disk, and UEFI runs."""
    paths = paths or build_paths(getattr(args, "build_dir", REPOSITORY_ROOT / "build"))
    cores = int(args.cores)
    if cores < 1:
        raise ValueError("CPU core count must be positive")
    max_cpus = getattr(args, "max_cpus", None)
    if max_cpus is None:
        smp_config = f"{cores},sockets=1,cores={cores}"
    else:
        max_cpus = int(max_cpus)
        if max_cpus < cores:
            raise ValueError("maximum CPU count cannot be smaller than the boot CPU count")
        smp_config = f"{cores},sockets=1,cores={max_cpus},maxcpus={max_cpus}"
    use_kvm = kvm_available()
    machine = getattr(args, "machine", "q35")
    intel_iommu = getattr(args, "intel_iommu", False)
    intel_iommu_ir = getattr(args, "intel_iommu_ir", False)
    if intel_iommu and machine != "q35":
        raise ValueError("--intel-iommu requires --machine q35")
    if intel_iommu_ir and machine != "q35":
        raise ValueError("--intel-iommu-ir requires --machine q35")
    if intel_iommu_ir:
        intel_iommu = True
        irqchip_mode = "split" if use_kvm else "off"
        machine = f"q35,kernel-irqchip={irqchip_mode}"

    argv = [
        "qemu-system-x86_64",
        "-machine",
        machine,
        "-serial",
        f"file:{paths.serial_log}",
        "-cpu",
        "host,migratable=off,+invtsc" if use_kvm else "Haswell-v4,pdpe1gb",
        "-smp",
        smp_config,
        "-m",
        str(args.memory),
    ]
    if use_kvm:
        argv[1:1] = ["-accel", "kvm"]
    if intel_iommu:
        iommu_device = "intel-iommu,intremap=on" if intel_iommu_ir else "intel-iommu"
        argv.extend(["-device", iommu_device])
    for drive in getattr(args, "qemu_drive", ()):
        if not drive:
            raise ValueError("QEMU drive arguments must not be empty")
        argv.extend(["-drive", drive])
    for netdev in getattr(args, "qemu_netdev", ()):
        if not netdev:
            raise ValueError("QEMU netdev arguments must not be empty")
        argv.extend(["-netdev", netdev])
    for chardev in getattr(args, "qemu_chardev", ()):
        if not chardev:
            raise ValueError("QEMU chardev arguments must not be empty")
        argv.extend(["-chardev", chardev])
    for event in getattr(args, "qemu_trace_event", ()):
        if not re.fullmatch(r"[A-Za-z0-9_.*]+", event):
            raise ValueError(f"invalid QEMU trace event pattern: {event!r}")
        argv.extend(["-trace", f"enable={event}"])
    for device in getattr(args, "qemu_device", ()):
        if not device:
            raise ValueError("QEMU device arguments must not be empty")
        argv.extend(["-device", device])

    for acpi_ssdt in getattr(args, "acpi_ssdt", ()):
        ssdt_path = Path(acpi_ssdt).expanduser().resolve()
        if not ssdt_path.is_file():
            raise FileNotFoundError(f"ACPI SSDT fixture does not exist: {ssdt_path}")
        argv.extend(["-acpitable", f"sig=SSDT,file={ssdt_path}"])

    no_gdb = getattr(args, "no_gdb", False)
    if no_gdb and (args.gdb_port is not None or args.wait_gdb):
        raise ValueError("--no-gdb cannot be combined with --gdb-port or --wait-gdb")
    if not no_gdb:
        port = _gdb_port(args.gdb_port)
        if args.gdb_port is None:
            argv.append("-s")
        else:
            argv.extend(["-gdb", f"tcp::{port}"])
    if args.wait_gdb and not no_gdb:
        argv.append("-S")

    if args.uefi:
        firmware = next((path for path in OVMF_PATHS if path.is_file()), None)
        if firmware is None:
            searched = ", ".join(str(path) for path in OVMF_PATHS)
            raise RunError(f"OVMF firmware not found at {searched}")
        argv.extend(["-drive", f"file={firmware},format=raw,readonly=on,if=pflash"])
        if getattr(args, "root_virtio_profile", False):
            # Keep OVMF's BAR assignment inside the profile's 32-bit PCI aperture.
            argv.extend(["-fw_cfg", "name=opt/ovmf/X-PciMmio64Mb,string=0"])
    # -nographic muxes the serial port onto stdio and conflicts with an
    # explicit `-serial file:` capture; keep headless mode display-only.
    vnc = getattr(args, "vnc", None)
    if args.nographic and vnc is not None:
        raise ValueError("--nographic cannot be combined with --vnc")
    if args.nographic:
        argv.extend(["-display", "none"])
        if args.monitor is None:
            argv.extend(["-monitor", "none"])
    elif vnc is not None:
        if not vnc:
            raise ValueError("--vnc display specification must not be empty")
        argv.extend(["-display", "none", "-vnc", vnc])
    else:
        argv.extend(QEMU_GRAPHIC_ARGS)
    gpu_mode = getattr(args, "gpu", "simplefb")
    if getattr(args, "no_vga", False) or gpu_mode == "virtio-vga":
        argv.extend(["-vga", "none"])
    gpu_addr = ",addr=07.0" if getattr(args, "root_virtio_profile", False) and not getattr(args, "no_vga", False) else ""
    if gpu_mode == "virtio-vga":
        argv.extend(["-device", f"virtio-vga{gpu_addr},disable-legacy=on,iommu_platform=on"])
    elif gpu_mode == "virtio-2d":
        argv.extend(["-device", f"virtio-gpu-pci{gpu_addr},disable-legacy=on,iommu_platform=on"])
    if args.iso:
        # A prepared system disk also contains BIOS GRUB. Select the DVD
        # explicitly so the ISO's module list is the one that runs.
        argv.extend(["-boot", "order=d", "-cdrom", str(paths.iso_image)])
    if not getattr(args, "no_system_disk", False):
        root_drive = f"file={paths.disk_image},format=raw,if=none,id=naos-root"
        if getattr(args, "read_only_system_disk", False):
            root_drive += ",readonly=on"
        argv.extend(["-drive", root_drive])
        root_device = "virtio-blk-pci,drive=naos-root,id=naos-root-device"
        if getattr(args, "no_vga", False):
            # Keep the root disk on the ACPI-described Q35 root function when
            # removing VGA would otherwise shift QEMU's automatic placement.
            root_device += ",addr=0x3"
        if not args.iso:
            root_device += ",bootindex=1"
        amd_iommu = any(
            device.split(",", 1)[0] == "amd-iommu" for device in getattr(args, "qemu_device", ())
        )
        if intel_iommu or amd_iommu:
            root_device += ",disable-legacy=on,iommu_platform=on"
        argv.extend(["-device", root_device])

    if args.qemu_debug:
        argv.extend(["-d", "int,guest_errors,unimp,cpu_reset", "-D", str(paths.qemu_debug_log)])
    if args.monitor is not None:
        monitor_path = Path(args.monitor).expanduser().resolve()
        if monitor_path.exists():
            raise FileExistsError(f"QEMU monitor path already exists: {monitor_path}")
        monitor_path.parent.mkdir(parents=True, exist_ok=True)
        argv.extend(["-monitor", f"unix:{monitor_path},server=on,wait=off"])
    if args.no_reboot:
        # Keep -no-reboot so a guest reset parks the machine, but let a guest
        # power-off (ACPI S5) exit QEMU: opt-in smoke runs end by powering off
        # and would otherwise idle until the launcher's wall-clock limit.
        argv.extend(["-no-reboot"])
    return argv


def _is_allowed_missing(token: str, source: str, allowed: set[str]) -> bool:
    return token in allowed or source in allowed


def require_boot_artifacts(
    paths: BuildPaths, allow_missing: tuple[str, ...] = (), *, include_edu: bool = False
) -> None:
    """Reject a boot before QEMU when required build outputs are absent."""
    allowed = set(allow_missing)
    missing = [
        path
        for path in [paths.system_dir / "kernel"]
        + [
            paths.system_dir / source
            for token, source in boot_module_sources(include_edu, paths.system_dir)
            if token not in OPTIONAL_BOOT_MODULE_TOKENS and not _is_allowed_missing(token, source, allowed)
        ]
        if not path.is_file()
    ]
    if missing:
        joined = ", ".join(str(path) for path in missing)
        raise RunError(f"missing NaOS build artifact(s): {joined}; build the system first")


def validate_configset(paths: BuildPaths, modules: tuple[tuple[str, str], ...]) -> None:
    validator = paths.build_dir / "bin" / "host" / "initd-config-host"
    manifest = _boot_manifest_path(paths, modules)
    command = [
        str(validator),
        "--manifest", str(manifest),
        "--system-root", str(paths.rootfs_dir),
    ]
    for token, source_name in modules:
        if token in OPTIONAL_BOOT_MODULE_TOKENS and not (paths.system_dir / source_name).is_file():
            continue
        command.extend(("--module", f"{token}={paths.system_dir / source_name}"))
    if subprocess.run(command, check=False).returncode != 0:
        raise RunError("invalid boot configset")


def _boot_manifest_path(
    paths: BuildPaths, modules: tuple[tuple[str, str], ...]
) -> Path:
    """Create the boot manifest with the exact shared-library module allowlist."""
    source = paths.init_manifest or paths.system_dir / "services.toml"
    content = source.read_text(encoding="utf-8")
    boot_header = re.search(r"(?m)^\[boot\]\s*$", content)
    if boot_header is None:
        raise RunError("services.toml is missing its [boot] table")
    next_table = re.search(r"(?m)^\[", content[boot_header.end():])
    boot_end = boot_header.end() + next_table.start() if next_table else len(content)
    boot_block = content[boot_header.end():boot_end]
    tokens = [token for token, source_name in modules if source_name.startswith("lib/")]
    setting = f"library_modules = {json.dumps(tokens)}"
    if re.search(r"(?m)^library_modules\s*=.*$", boot_block):
        boot_block = re.sub(r"(?m)^library_modules\s*=.*$", setting, boot_block, count=1)
    else:
        boot_block = f"\n{setting}" + boot_block
    content = content[:boot_header.end()] + boot_block + content[boot_end:]
    generated = paths.build_dir / "boot-config" / "services.toml"
    generated.parent.mkdir(parents=True, exist_ok=True)
    generated.write_text(content, encoding="utf-8")
    return generated


def _stage_boot_manifest(
    paths: BuildPaths, target_root: Path, modules: tuple[tuple[str, str], ...]
) -> None:
    source = _boot_manifest_path(paths, modules)
    destination = target_root / module_guest_path("services.toml").lstrip("/")
    _reject_symlink_path_components(target_root, destination)
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)


def _reject_symlink_path_components(root: Path, path: Path) -> None:
    """Prevent writes through rootfs symlinks into paths outside the ISO tree."""
    try:
        relative = path.relative_to(root)
    except ValueError as error:
        raise RunError(f"refusing to stage outside target root: {path}") from error
    current = root
    if current.is_symlink():
        raise RunError(f"refusing to stage through symlink: {current}")
    for component in relative.parts:
        current = current / component
        if current.is_symlink():
            raise RunError(f"refusing to stage through symlink: {current}")


def _stage_system_files(
    paths: BuildPaths,
    target_root: Path,
    allow_missing: tuple[str, ...],
    modules: tuple[tuple[str, str], ...],
) -> tuple[tuple[str, str], ...]:
    """Overlay the fixed boot artifacts at their canonical system-root paths."""
    sources = (("kernel", "kernel"),) + tuple((source, source) for _, source in modules)
    staged: list[tuple[str, str]] = []
    for source_name, _ in sources:
        source = paths.system_dir / source_name
        guest_path = module_guest_path(source_name)
        destination = target_root / guest_path.lstrip("/")
        _reject_symlink_path_components(target_root, destination)
        if not source.is_file():
            token = next((token for token, name in modules if name == source_name), source_name)
            if source_name != "kernel" and (
                token in OPTIONAL_BOOT_MODULE_TOKENS
                or _is_allowed_missing(token, source_name, set(allow_missing))
            ):
                destination.unlink(missing_ok=True)
                continue
            raise FileNotFoundError(f"{source} does not exist; build NaOS before starting QEMU")
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, destination)
        if source_name != "kernel":
            token = next(token for token, name in modules if name == source_name)
            staged.append((token, source_name))
    return tuple(staged)


def prepare_iso(
    paths: BuildPaths, allow_missing: tuple[str, ...] = (), *, include_edu: bool = False
) -> None:
    """Stage GRUB, the kernel, the loader and early services on the ISO."""
    if paths.iso_dir.is_symlink():
        raise RunError(f"refusing to replace symlinked ISO staging directory: {paths.iso_dir}")
    if paths.iso_dir.is_dir():
        shutil.rmtree(paths.iso_dir)
    elif paths.iso_dir.exists():
        paths.iso_dir.unlink()
    paths.iso_dir.mkdir(parents=True, exist_ok=True)
    paths.image_dir.mkdir(parents=True, exist_ok=True)
    shutil.copytree(
        REPOSITORY_ROOT / "run/iso/boot",
        paths.iso_dir / "boot",
        dirs_exist_ok=True,
    )
    modules = boot_module_sources(include_edu, paths.system_dir)
    staged_modules = _stage_system_files(paths, paths.iso_dir, allow_missing, modules)
    _stage_boot_manifest(paths, paths.iso_dir, modules)

    grub_config = paths.iso_dir / "boot" / "grub" / "grub.cfg"
    _reject_symlink_path_components(paths.iso_dir, grub_config)
    content = grub_config.read_text(encoding="utf-8")
    content = _remove_missing_module_entries(
        content, modules, paths.system_dir, allow_missing
    )
    content = _append_pci_driver_modules(content, staged_modules)
    content = _append_system_library_modules(content, staged_modules)
    grub_config.write_text(content, encoding="utf-8")

    subprocess.run(
        ["grub-mkrescue", "-o", str(paths.iso_image), str(paths.iso_dir)],
        check=True,
    )


def _stage_rootfs_on_disk(paths: BuildPaths, *, is_ext4: bool = False) -> None:
    if not paths.rootfs_dir.is_dir():
        raise FileNotFoundError(f"{paths.rootfs_dir} does not exist; build the system root first")
    for guest in OPTIONAL_ROOTFS_FILES:
        if not (paths.rootfs_dir / guest.lstrip("/")).is_file():
            disk.remove_file(paths.disk_image, guest)
    deferred_links: list[tuple[Path, str]] = []
    for source in sorted(paths.rootfs_dir.rglob("*")):
        relative = source.relative_to(paths.rootfs_dir).as_posix()
        guest = f"/{relative}"
        if guest in LEGACY_BOOT_PATHS:
            continue
        if source.is_symlink():
            if is_ext4:
                deferred_links.append((source, guest))
                continue
            # FAT32 has no symbolic links. Stage applet aliases from the
            # build tree without dereferencing paths in the host filesystem.
            target = source.resolve()
            if not target.is_relative_to(paths.rootfs_dir) or not target.is_file():
                raise RunError(f"invalid FAT32 system-tree alias: {source}")
            source = target
        if source.is_dir():
            disk.ensure_directory(paths.disk_image, guest)
        elif source.is_file():
            disk.ensure_directory(paths.disk_image, str(Path(guest).parent))
            disk.add_file(paths.disk_image, source, guest, replace=True)

    for source, guest in deferred_links:
        disk.ensure_directory(paths.disk_image, str(Path(guest).parent))
        resolved = source.resolve()
        if resolved.is_relative_to(paths.rootfs_dir) and resolved.is_file():
            target_guest = f"/{resolved.relative_to(paths.rootfs_dir).as_posix()}"
            disk.add_hardlink(paths.disk_image, target_guest, guest, replace=True)
        else:
            disk.add_symlink(paths.disk_image, os.readlink(source), guest, replace=True)


def prepare_disk_image(paths: BuildPaths, allow_missing: tuple[str, ...] = ()) -> None:
    """Stage the system root and install GRUB on the build-local disk image."""
    if not paths.disk_image.is_file():
        disk.create(paths.disk_image)
        disk.mkext4(paths.disk_image)
    kind = disk.filesystem_kind(paths.disk_image)
    if kind not in {"ext4", "fat32", "vfat"}:
        raise RunError(
            f"p1 must be ext4 (default) or FAT32 (found {kind or 'unformatted'}); "
            "format it explicitly with util/disk.py mkext4"
        )
    is_ext4 = kind == "ext4"
    disk.mount(paths.disk_image)
    modules = boot_module_sources(system_dir=paths.system_dir)
    staged_modules = tuple(
        (token, source_name)
        for token, source_name in modules
        if (paths.system_dir / source_name).is_file()
    )
    allowed = set(allow_missing)
    for token, source_name in modules:
        if (token, source_name) in staged_modules:
            continue
        if token in OPTIONAL_BOOT_MODULE_TOKENS or _is_allowed_missing(token, source_name, allowed):
            continue
        raise FileNotFoundError(
            f"{paths.system_dir / source_name} does not exist; build NaOS before starting QEMU"
        )

    def _populate() -> None:
        for guest_path in LEGACY_BOOT_PATHS:
            disk.remove_file(paths.disk_image, guest_path)
        if not (paths.system_dir / "lib/libdlopendep.so").is_file():
            disk.remove_file(paths.disk_image, "/bin/sys/lib/libdlopendep.so")
        _stage_rootfs_on_disk(paths, is_ext4=is_ext4)
        # Stage system boot files via the direct image API after ensuring their dirs.
        for source_name in ("kernel",) + tuple(source_name for _, source_name in modules):
            source = paths.system_dir / source_name
            if not source.is_file():
                continue
            guest = module_guest_path(source_name)
            disk.ensure_directory(paths.disk_image, str(Path(guest).parent))
            disk.add_file(paths.disk_image, source, guest, replace=True)
        generated_manifest = _boot_manifest_path(paths, modules)
        disk.ensure_directory(paths.disk_image, "/etc/service")
        disk.add_file(
            paths.disk_image,
            generated_manifest,
            module_guest_path("services.toml"),
            replace=True,
        )
        disk.ensure_directory(paths.disk_image, "/boot/grub")
        config = (REPOSITORY_ROOT / "run/iso/boot/grub/grub.cfg").read_text(encoding="utf-8")
        config = _remove_missing_module_entries(config, modules, paths.system_dir, allow_missing)
        config = _append_pci_driver_modules(config, staged_modules)
        config = _append_system_library_modules(config, staged_modules)
        disk.install_bios_grub(paths.disk_image, config.encode("utf-8"))

    if is_ext4:
        with disk.ext4_batch(paths.disk_image):
            _populate()
    else:
        _populate()
    disk.umount(paths.disk_image)


def prepare_bochs_config(paths: BuildPaths) -> Path:
    """Create a build-local Bochs config with build-local state paths."""
    template = REPOSITORY_ROOT / "run/cfg/bochs/bochsrc.txt"
    config = paths.build_dir / "bochsrc.txt"
    paths.build_dir.mkdir(parents=True, exist_ok=True)
    content = template.read_text(encoding="utf-8")
    replacements = {
        'path="./../run/image/disk.img"': f'path="{paths.disk_image}"',
        "log: ../run/bochsout.txt": f"log: {paths.build_dir / 'bochsout.txt'}",
        "dev=kernel_out.log": f"dev={paths.serial_log}",
    }
    for old, new in replacements.items():
        content = content.replace(old, new)
    config.write_text(content, encoding="utf-8")
    return config


@contextmanager
def exclusive_boot(paths: BuildPaths):
    """Serialize QEMU and all mutable boot preparation for one build tree."""
    paths.build_dir.mkdir(parents=True, exist_ok=True)
    with paths.boot_lock.open("a+") as boot_lock:
        fcntl.flock(boot_lock.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(boot_lock.fileno(), fcntl.LOCK_UN)


def run_qemu(args: argparse.Namespace, paths: BuildPaths) -> QemuResult:
    """Run QEMU with an optional wall-clock bound."""
    paths.serial_log.parent.mkdir(parents=True, exist_ok=True)
    paths.serial_log.write_text("", encoding="utf-8")
    started_ns = time.monotonic_ns()
    started_file = getattr(args, "qemu_start_time_file", None)
    if started_file is not None:
        started_path = Path(started_file).expanduser().resolve()
        try:
            started_path.relative_to(paths.build_dir)
        except ValueError as error:
            raise RunError("QEMU start-time output must be inside the selected build directory") from error
        started_path.write_text(f"{started_ns}\n", encoding="ascii")
    trace_events = getattr(args, "qemu_trace_event", ())
    trace_log = None
    if trace_events:
        trace_log = paths.qemu_trace_log.open("w", encoding="utf-8")
    try:
        process = subprocess.Popen(
            build_qemu_argv(args, paths),
            stdout=subprocess.PIPE,
            stderr=trace_log if trace_log is not None else subprocess.PIPE,
            text=True,
        )
    except BaseException:
        if trace_log is not None:
            trace_log.close()
        raise
    try:
        stdout, stderr = process.communicate(timeout=args.timeout)
        return QemuResult(process.returncode, stdout, stderr or "", False)
    except subprocess.TimeoutExpired:
        process.kill()
        stdout, stderr = process.communicate()
        return QemuResult(124, stdout, stderr or "", True)
    finally:
        if trace_log is not None:
            trace_log.close()
        managed_vcon = getattr(args, "_managed_vcon_socket", None)
        if managed_vcon is not None:
            Path(managed_vcon).unlink(missing_ok=True)


def prepare_qemu_root_profile(args: argparse.Namespace, paths: BuildPaths) -> None:
    """Supply firmware BAR descriptions for the selected Q35 root-disk layout."""
    layout = getattr(args, "root_virtio_layout", None)
    if args.no_root_virtio_profile or args.no_system_disk:
        return
    if layout is None and (
        args.machine != "q35"
        or args.acpi_ssdt
        or args.qemu_device
        or args.qemu_drive
        or getattr(args, "qemu_netdev", None)
        or getattr(args, "qemu_chardev", None)
        or args.intel_iommu
    ):
        return
    if args.machine.split(",", 1)[0] != "q35" or (args.uefi and layout in Q35_TEST_ROOT_LAYOUTS):
        raise RunError("the selected VirtIO root layout requires Q35 and a supported firmware")
    default_p0_full = layout is None and not getattr(args, "no_vga", False)
    prefix = paths.build_dir / "qemu-virtio-root"
    source = REPOSITORY_ROOT / "run" / "cfg" / "qemu_virtio_root.asl"
    command = ["iasl", "-p", str(prefix)]
    if getattr(args, "no_vga", False):
        command.extend(["-D", "NAOS_NO_VGA"])
    if args.uefi:
        command.extend(["-D", "NAOS_OVMF"])
    if default_p0_full:
        command.extend(["-D", "NAOS_P0_FULL"])
        if getattr(args, "gpu", "simplefb") in ("virtio-2d", "virtio-vga"):
            command.extend(["-D", "NAOS_VIRTIO_GPU"])
    for define in Q35_TEST_ROOT_LAYOUTS.get(layout, ()):
        command.extend(["-D", define])
    try:
        subprocess.run([*command, str(source)], check=True, capture_output=True, text=True)
    except subprocess.CalledProcessError as error:
        raise RunError(f"could not compile the Q35 root SSDT: {error.stderr.strip()}") from error
    args.acpi_ssdt = [*args.acpi_ssdt, prefix.with_suffix(".aml")]
    if default_p0_full:
        klog_path = paths.build_dir / "virtio_klog.log"
        klog_path.parent.mkdir(parents=True, exist_ok=True)
        netdev_spec = "user,id=naos-net0"
        if not getattr(args, "no_ssh_port", False):
            ssh_port = getattr(args, "ssh_port", 2222)
            if ssh_port is None:
                ssh_port = 2222
            if ssh_port != 0:
                if not (1 <= ssh_port <= 65535):
                    raise ValueError(f"--ssh-port must be 0 or in 1..65535, got {ssh_port}")
                netdev_spec = f"{netdev_spec},hostfwd=tcp:127.0.0.1:{ssh_port}-:22"
        args.qemu_netdev = [*getattr(args, "qemu_netdev", ()), netdev_spec]
        if getattr(args, "no_vcon_socket", False):
            vcon_socket_path = None
        else:
            custom_vcon = getattr(args, "vcon_socket", None)
            vcon_socket_path = (
                Path(custom_vcon).expanduser().resolve() if custom_vcon is not None else paths.vcon_socket
            )
            vcon_socket_path.parent.mkdir(parents=True, exist_ok=True)
        args._managed_vcon_socket = vcon_socket_path
        extra_chardevs: list[str] = []
        extra_console_devices: list[str] = []
        if getattr(args, "nographic", False):
            if vcon_socket_path is not None:
                vcon0_chardev = f"socket,id=naos-vcon0,path={vcon_socket_path},server=on,wait=off"
            else:
                vcon0_chardev = "null,id=naos-vcon0"
            klog_chardev = f"file,id=naos-klog,path={klog_path}"
            extra_chardevs.extend([vcon0_chardev, klog_chardev])
        else:
            vcon0_chardev = "vc,id=naos-vcon0"
            klog_chardev = f"vc,id=naos-klog,logfile={klog_path},logappend=off"
            extra_chardevs.extend([vcon0_chardev, klog_chardev])
            if vcon_socket_path is not None:
                extra_chardevs.append(f"socket,id=naos-vcon1,path={vcon_socket_path},server=on,wait=off")
                extra_console_devices.append("virtconsole,nr=2,name=console1,chardev=naos-vcon1")
        args.qemu_chardev = [
            *getattr(args, "qemu_chardev", ()),
            *extra_chardevs,
        ]
        args.qemu_device = [
            *args.qemu_device,
            "virtio-rng-pci,addr=03.0,disable-legacy=on,iommu_platform=on",
            "virtio-net-pci,netdev=naos-net0,romfile=,addr=04.0,disable-legacy=on,iommu_platform=on",
            "virtio-serial-pci,max_ports=4,addr=05.0,disable-legacy=on,iommu_platform=on",
            "virtconsole,nr=0,name=console0,chardev=naos-vcon0",
            "virtserialport,nr=1,name=kernel_log,chardev=naos-klog",
            *extra_console_devices,
            "virtio-keyboard-pci,addr=06.0,disable-legacy=on,iommu_platform=on",
        ]
    if not any(device.split(",", 1)[0] == "amd-iommu" for device in args.qemu_device):
        args.intel_iommu_ir = True
    args.root_virtio_profile = True


def parse_arguments(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--build-dir",
        help="CMake build directory owning all boot artifacts and emulator state",
    )
    parser.add_argument(
        "--machine",
        default="q35",
        help="QEMU machine type (default: q35; use pc for the legacy i440FX platform)",
    )
    parser.add_argument(
        "--intel-iommu",
        action="store_true",
        help="attach QEMU's Intel VT-d device (requires --machine q35)",
    )
    parser.add_argument(
        "--intel-iommu-ir",
        action="store_true",
        help="enable QEMU VT-d interrupt remapping with the user-mode irqchip (requires --machine q35)",
    )
    parser.add_argument(
        "--qemu-device",
        action="append",
        default=[],
        help="attach one additional QEMU device; may be repeated",
    )
    parser.add_argument(
        "--qemu-drive",
        action="append",
        default=[],
        help="attach one additional QEMU drive backend; may be repeated",
    )
    parser.add_argument(
        "--qemu-netdev",
        action="append",
        default=[],
        help="attach one additional QEMU netdev backend; may be repeated",
    )
    parser.add_argument(
        "--qemu-chardev",
        action="append",
        default=[],
        help="attach one additional QEMU chardev backend; may be repeated",
    )
    parser.add_argument(
        "--qemu-trace-event",
        action="append",
        default=[],
        help="enable one QEMU trace event or wildcard; trace output goes to qemu-trace.log",
    )
    parser.add_argument(
        "--acpi-ssdt",
        action="append",
        default=[],
        type=Path,
        help="inject an SSDT table for a firmware integration test; may be repeated",
    )
    parser.add_argument(
        "--no-root-virtio-profile",
        action="store_true",
        help="omit the standard Q35 root-disk SSDT and VT-d setup for custom hardware tests",
    )
    parser.add_argument(
        "--root-virtio-layout",
        choices=("single", *Q35_TEST_ROOT_LAYOUTS),
        help="select the firmware layout for the root disk on a custom Q35 test topology",
    )
    parser.add_argument(
        "--boot-edu-driver",
        action="store_true",
        help="include the opt-in EDU driver in the QEMU ISO",
    )
    display_group = parser.add_mutually_exclusive_group()
    display_group.add_argument("-n", "--nographic", action="store_true", help="run without a graphical display")
    display_group.add_argument(
        "--vnc",
        help="expose QEMU display over VNC (for example ':0,websocket=5700')",
    )
    parser.add_argument("--no-vga", action="store_true", help="disable the guest VGA device")
    parser.add_argument(
        "--gpu",
        choices=("simplefb", "virtio-2d", "virtio-vga"),
        default="simplefb",
        help="graphics backend device (default: simplefb; virtio-2d / virtio-vga for VirtIO-GPU 2D)",
    )
    parser.add_argument("-u", "--uefi", action="store_true", help="boot QEMU with UEFI firmware")
    parser.add_argument("--iso", action="store_true", help="build and boot an ISO from this build")
    parser.add_argument(
        "--no-system-disk",
        action="store_true",
        help="boot the ISO without staging or attaching the build-local system disk",
    )
    parser.add_argument(
        "--read-only-system-disk",
        action="store_true",
        help="attach the prepared system disk read-only to QEMU",
    )
    parser.add_argument("-m", "--memory", default="512", help="guest memory in MiB (default: 512)")
    parser.add_argument("-c", "--cores", default="2", help="guest CPU core count")
    parser.add_argument("--max-cpus", type=int, help="maximum CPU slots; enables CPU hotplug when greater than -c")
    parser.add_argument("--wait-gdb", action="store_true", help="pause QEMU until GDB connects")
    gdb_group = parser.add_mutually_exclusive_group()
    gdb_group.add_argument("--gdb-port", help="GDB TCP port; replaces the default -s/1234 listener")
    gdb_group.add_argument("--no-gdb", action="store_true", help="do not start a GDB server")
    parser.add_argument("--qemu-debug", action="store_true", help="write QEMU debug output into the build dir")
    parser.add_argument("--monitor", help="QEMU monitor Unix socket path")
    vcon_group = parser.add_mutually_exclusive_group()
    vcon_group.add_argument(
        "--vcon-socket",
        type=Path,
        help="Unix socket path for the automated VirtioConsole shell (default: <build-dir>/vcon.sock)",
    )
    vcon_group.add_argument(
        "--no-vcon-socket",
        action="store_true",
        help="disable the default Unix socket backend on the VirtioConsole shell",
    )
    ssh_group = parser.add_mutually_exclusive_group()
    ssh_group.add_argument(
        "--ssh-port",
        type=int,
        default=2222,
        help="forward host TCP 127.0.0.1:<PORT> to guest port 22 (SSH) on naos-net0 (default: 2222; 0 disables)",
    )
    ssh_group.add_argument(
        "--no-ssh-port",
        action="store_true",
        help="disable the default host SSH port forwarding on naos-net0",
    )
    parser.add_argument("--qemu-start-time-file", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--no-reboot", action="store_true", help="keep QEMU stopped after guest shutdown or reset")
    parser.add_argument("--timeout", type=positive_timeout, help="stop QEMU after this many seconds")
    parser.add_argument("--init-manifest", type=Path, help="use a temporary services manifest for --init-script")
    parser.add_argument(
        "--init-script",
        type=Path,
        help="temporarily install this opt-in /etc/init.sh and repack the build-local rootfs",
    )
    parser.add_argument(
        "--allow-missing-artifact",
        action="append",
        default=[],
        help="allow a named boot module to be absent (for a test-specific negative boot)",
    )
    parser.add_argument("emulator_name", choices=["q", "b", "v"], help="q: QEMU, b: Bochs, v: VirtualBox")
    args = parser.parse_args(argv)
    if args.no_gdb and args.wait_gdb:
        parser.error("--no-gdb cannot be combined with --wait-gdb")
    if args.no_system_disk and (
        args.emulator_name != "q" or not args.iso or args.init_script or args.read_only_system_disk
    ):
        parser.error("--no-system-disk requires a QEMU ISO boot without system-disk options")
    if args.root_virtio_layout and (args.no_root_virtio_profile or args.no_system_disk):
        parser.error("--root-virtio-layout requires the Q35 root disk")
    if args.boot_edu_driver and (args.emulator_name != "q" or not args.iso):
        parser.error("--boot-edu-driver requires a QEMU ISO boot")
    return args


def print_process_output(result: QemuResult) -> None:
    """Print launcher diagnostics when QEMU exits unsuccessfully."""
    if result.stdout:
        print("QEMU stdout:", file=sys.stderr)
        print(result.stdout.rstrip(), file=sys.stderr)
    if result.stderr:
        print("QEMU stderr:", file=sys.stderr)
        print(result.stderr.rstrip(), file=sys.stderr)


def run_checked_qemu(args: argparse.Namespace, paths: BuildPaths) -> int:
    """Run QEMU; test-specific wrappers own any serial-log assertions."""
    result = run_qemu(args, paths)
    if result.returncode != 0 and not result.timed_out:
        print_process_output(result)
        raise RunError(f"QEMU exited with status {result.returncode}")
    if result.timed_out:
        print(f"QEMU reached the {args.timeout}s limit; inspect {paths.serial_log}.")
        return result.returncode
    return 0


def run_with_init_script(args: argparse.Namespace, paths: BuildPaths) -> int:
    """Run an opt-in init script while restoring the normal root tree."""
    script = args.init_script.expanduser().resolve()
    target = paths.rootfs_dir / "etc" / "init.sh"
    if not script.is_file():
        raise RunError(f"init script does not exist: {script}")
    if not target.parent.is_dir():
        raise RunError(f"temporary init-script boot requires {paths.rootfs_dir}")
    if target.exists() and not target.is_file():
        raise RunError(f"init-script target is not a regular file: {target}")

    with tempfile.TemporaryDirectory(prefix="naos-run-") as temporary:
        temporary_dir = Path(temporary)
        target_backup = temporary_dir / "init.sh"
        target_existed = target.is_file()
        if target_existed:
            shutil.copy2(target, target_backup)

        disk_init_exists = False
        disk_init_backup: bytes | None = None
        disk_shell_exists = False
        disk_shell_backup: bytes | None = None
        if paths.disk_image.is_file() and disk.filesystem_kind(paths.disk_image) in {"ext4", "fat32", "vfat"}:
            disk_init_exists = disk.entry_exists(paths.disk_image, "/etc/init.sh")
            if disk_init_exists:
                disk_init_backup = disk.read_file(paths.disk_image, "/etc/init.sh")
            disk_shell_exists = disk.entry_exists(paths.disk_image, "/bin/sh")
            if disk_shell_exists:
                disk_shell_backup = disk.read_file(paths.disk_image, "/bin/sh")
        shell_alias = paths.rootfs_dir / "bin" / "sh"
        busybox = paths.rootfs_dir / "bin" / "busybox"
        shell_alias_source = temporary_dir / "sh"
        needs_shell_alias = not shell_alias.is_file()
        try:
            shutil.copy2(script, target)
            if needs_shell_alias and busybox.is_file():
                # Keep the root tree (and ISO tree) untouched. FAT32 cannot
                # represent its /bin/sh symlink, so stage a temporary copy only
                # on the system disk used by this opt-in hook run.
                shutil.copy2(busybox, shell_alias_source)
            prepare_disk_image(paths, tuple(getattr(args, "allow_missing_artifact", ())))
            if shell_alias_source.is_file():
                disk.add_file(paths.disk_image, shell_alias_source, "/bin/sh", replace=True)
            if args.iso:
                prepare_iso(
                    paths, tuple(getattr(args, "allow_missing_artifact", ())),
                    include_edu=getattr(args, "boot_edu_driver", False),
                )
            return run_checked_qemu(args, paths)
        finally:
            if target_existed:
                shutil.copy2(target_backup, target)
            else:
                target.unlink(missing_ok=True)
            if paths.init_manifest is not None:
                paths = BuildPaths(paths.build_dir)
            # Restore the prepared system partition, including any pre-existing
            # /etc/init.sh that the temporary run replaced.
            try:
                prepare_disk_image(paths, tuple(getattr(args, "allow_missing_artifact", ())))
            finally:
                if paths.disk_image.is_file() and disk.filesystem_kind(paths.disk_image) in {"ext4", "fat32", "vfat"}:
                    if disk_init_backup is not None:
                        disk_restore = temporary_dir / "disk-init.sh"
                        disk_restore.write_bytes(disk_init_backup)
                        disk.add_file(paths.disk_image, disk_restore, "/etc/init.sh", replace=True)
                    elif not disk_init_exists and not target_existed:
                        disk.remove_file(paths.disk_image, "/etc/init.sh")
                    if disk_shell_backup is not None:
                        shell_restore = temporary_dir / "disk-sh"
                        shell_restore.write_bytes(disk_shell_backup)
                        disk.add_file(paths.disk_image, shell_restore, "/bin/sh", replace=True)
                    elif not disk_shell_exists and needs_shell_alias:
                        disk.remove_file(paths.disk_image, "/bin/sh")


def main(argv: list[str] | None = None) -> int:
    args = parse_arguments(argv)
    try:
        paths = build_paths(resolve_build_directory(args.build_dir))
        if args.init_manifest is not None:
            if args.init_script is None:
                raise RunError("--init-manifest requires --init-script")
            paths = BuildPaths(paths.build_dir, args.init_manifest.resolve())
        if args.init_script is not None and args.emulator_name != "q":
            raise RunError("--init-script is only supported with QEMU")

        if args.emulator_name == "q":
            allowed_missing = tuple(args.allow_missing_artifact)
            modules = boot_module_sources(args.boot_edu_driver, paths.system_dir)
            known_modules = {name for token, name in modules} | {
                token for token, _ in modules
            }
            unknown = sorted(set(allowed_missing) - known_modules)
            if unknown:
                raise RunError(f"unknown boot module in --allow-missing-artifact: {', '.join(unknown)}")
            require_boot_artifacts(paths, allowed_missing, include_edu=args.boot_edu_driver)
            with exclusive_boot(paths):
                if not allowed_missing:
                    validate_configset(paths, modules)
                prepare_qemu_root_profile(args, paths)
                if args.init_script is not None:
                    return run_with_init_script(args, paths)
                if not args.no_system_disk:
                    prepare_disk_image(paths, allowed_missing)
                if args.iso:
                    prepare_iso(paths, allowed_missing, include_edu=args.boot_edu_driver)
                return run_checked_qemu(args, paths)

        if args.emulator_name == "b":
            config = prepare_bochs_config(paths)
            run_shell_input(f"bochs -f {shlex.quote(str(config))}")
        else:
            run_shell(VBOX_COMMAND)
        return 0
    except (BuildDirectoryError, RunError, disk.DiskError, OSError, ValueError) as error:
        print(f"run: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
