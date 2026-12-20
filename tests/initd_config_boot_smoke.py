#!/usr/bin/env python3
"""Exercise early configset admission using isolated boot fixtures."""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
RUNNER = REPOSITORY_ROOT / "util" / "run.py"
CONFIGSET_RELATIVE_PATH = Path("bin/system/services.toml")
BOOT_FIXTURE_DIRS = (Path("bin/system"), Path("bin/host"), Path("bin/rfsroot"))
VALID_CONFIGSET_SUFFIX = b"\n# initd config boot smoke fixture\n"
MALFORMED_UTF8_CONFIGSET = b"\xff\xfeinitd config boot smoke\n"
MALFORMED_TOML_CONFIGSET = b"version = 1\n[[services]\n"


def _hardlink_file(source: str, destination: str) -> str:
    """Copy a regular file into the isolated tree without duplicating its data."""
    os.link(source, destination)
    return destination


def copy_boot_fixture(source_build: Path, isolated_build: Path) -> None:
    """Hardlink boot inputs into *isolated_build*, preserving symlinks.

    The destination must be empty. Run state and generated ISO/disk artifacts are
    intentionally left to util/run.py inside the isolated build directory.
    """
    source_build = Path(source_build).expanduser().resolve()
    isolated_build = Path(isolated_build).expanduser().resolve()
    isolated_build.mkdir(parents=True, exist_ok=True)
    if any(isolated_build.iterdir()):
        raise ValueError(f"isolated build directory is not empty: {isolated_build}")

    for relative in BOOT_FIXTURE_DIRS:
        source = source_build / relative
        if not source.is_dir():
            raise FileNotFoundError(f"boot fixture directory is missing: {source}")
        destination = isolated_build / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(source, destination, symlinks=True, copy_function=_hardlink_file)

    # The opt-in hook belongs only to explicit test runs. Removing it in the
    # copied rootfs prevents an unrelated init script from running in this boot.
    (isolated_build / "bin/rfsroot/etc/init.sh").unlink(missing_ok=True)


def replace_configset(isolated_build: Path, content: bytes | None) -> None:
    """Replace the scratch configset without ever writing through a hardlink."""
    target = Path(isolated_build).expanduser().resolve() / CONFIGSET_RELATIVE_PATH
    target.unlink(missing_ok=True)
    if content is not None:
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)


def install_boot_probe(isolated_build: Path, destination: str) -> None:
    """Install the packaged opt-in smoke binary over one isolated boot artifact."""
    probe = isolated_build / "bin/rfsroot/bin/rust-smoke-suite"
    target = isolated_build / destination
    target.unlink()
    shutil.copy2(probe, target)


def boot_duplicate_configset(arguments: list[str]) -> int:
    """Add a second Multiboot module record only while packaging this fixture."""
    from unittest.mock import patch

    sys.path.insert(0, str(REPOSITORY_ROOT / "util"))
    import run as launcher

    append_drivers = launcher._append_pci_driver_modules
    stage_files = launcher._stage_system_files

    def stage_duplicate(paths, target_root, *args, **kwargs):
        staged = stage_files(paths, target_root, *args, **kwargs)
        root = target_root / "etc/service"
        shutil.copy2(root / "boot.toml", root / "boot-duplicate.toml")
        return staged

    def append_duplicate(config: str, *args, **kwargs) -> str:
        config = append_drivers(config, *args, **kwargs)
        module_line = "    module2 /etc/service/boot.toml configset\n"
        if module_line not in config:
            raise ValueError("GRUB configset module line is absent")
        duplicate_line = "    module2 /etc/service/boot-duplicate.toml configset\n"
        config = config.replace(
            "    insmod all_video\n",
            "    insmod all_video\n"
            "    insmod serial\n"
            "    serial --unit=0 --speed=115200\n"
            "    terminal_output serial\n"
            "    echo initd duplicate fixture: before configset module\n",
        )
        return config.replace(
            module_line,
            module_line
            + "    echo initd duplicate fixture: after first configset module\n"
            + "    echo initd duplicate fixture: before duplicate configset module\n"
            + duplicate_line
            + "    echo initd duplicate fixture: after duplicate configset module\n",
        )

    with patch.object(launcher, "_stage_system_files", stage_duplicate), patch.object(
        launcher, "_append_pci_driver_modules", append_duplicate
    ):
        return launcher.main(arguments)


def _run_case(source_build: Path, case: str, timeout: int, gdb_port: str | None) -> int:
    source_configset = source_build / CONFIGSET_RELATIVE_PATH
    try:
        original_configset = source_configset.read_bytes()
    except OSError as error:
        print(f"initd config boot smoke: cannot read {source_configset}: {error}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory(prefix=f"initd-config-{case}-", dir=source_build) as temporary:
        isolated_build = Path(temporary)
        # TemporaryDirectory creates the destination; fixture copying requires
        # it to be empty, which it is at this point.
        try:
            copy_boot_fixture(source_build, isolated_build)
            if case == "valid":
                configset = original_configset + VALID_CONFIGSET_SUFFIX
                replace_configset(isolated_build, configset)
            elif case == "missing":
                configset = None
                replace_configset(isolated_build, None)
            elif case == "malformed-utf8":
                configset = MALFORMED_UTF8_CONFIGSET
                replace_configset(isolated_build, configset)
            elif case == "malformed-toml":
                configset = MALFORMED_TOML_CONFIGSET
                replace_configset(isolated_build, configset)
            elif case == "early-authority":
                configset = original_configset
                install_boot_probe(isolated_build, "bin/system/vfsd")
            else:
                configset = original_configset
        except (OSError, ValueError) as error:
            print(f"initd config boot smoke: cannot prepare fixture: {error}", file=sys.stderr)
            return 1

        command = [
            sys.executable,
            str(RUNNER),
            "--build-dir", str(isolated_build),
            "--timeout", str(timeout),
        ]
        command.extend(("--gdb-port", gdb_port) if gdb_port is not None else ("--no-gdb",))
        if case in ("missing", "duplicate", "malformed-utf8", "malformed-toml"):
            # Let the invalid boot module reach the kernel's admission checks.
            command.extend(("--no-system-disk", "--allow-missing-artifact", "configset"))
        elif case == "early-authority":
            # Keep the valid configset in the ISO so util/run.py performs its
            # host-side validation before the early authority probe runs.
            command.append("--no-system-disk")
        command.extend(("q", "--iso", "-n"))

        if case == "duplicate":
            status = boot_duplicate_configset(command[2:])
        else:
            status = subprocess.run(command, cwd=REPOSITORY_ROOT, check=False).returncode
        if status not in (0, 124):
            print(
                f"initd config boot smoke: util/run.py exited with {status}",
                file=sys.stderr,
            )
            return 1

        serial_log = isolated_build / "kernel_out.log"
        try:
            serial = serial_log.read_text(encoding="utf-8", errors="replace")
        except OSError as error:
            print(f"initd config boot smoke: cannot read {serial_log}: {error}", file=sys.stderr)
            return 1

        def fail(message: str) -> int:
            failure_log = source_build / f"initd-config-{case}-failure.log"
            shutil.copyfile(serial_log, failure_log)
            print(f"initd config boot smoke: {message}. Serial log: {failure_log}", file=sys.stderr)
            return 1

        if any(marker in serial for marker in ("PANIC:", "Kernel Oops", "exception ")):
            return fail("kernel reported a panic, oops, or exception")

        if case == "valid":
            assert configset is not None
            staged = isolated_build / "boot-config" / "services.toml"
            boot_config = staged.read_bytes() if staged.is_file() else configset
            config_hash = hashlib.sha256(boot_config).hexdigest()
            expected = (
                f"vfsd: INFO: boot configset bytes={len(boot_config)} sha256={config_hash}",
                f"initd: INFO: configset bytes={len(boot_config)} sha256={config_hash}",
                "initd: INFO: shell started",
            )
            missing = [marker for marker in expected if marker not in serial]
            if missing:
                return fail(f"missing hash marker(s): {missing!r}")
        elif case == "early-authority":
            if (
                "vfsd boot authority passed" not in serial
                or "PANIC:" in serial
                or "Kernel Oops" in serial
            ):
                return fail("early authority probe did not pass")
        else:
            marker = {
                "missing": "required configset boot module missing",
                "duplicate": "duplicate boot module 'configset'",
                "malformed-utf8": "configset is not valid UTF-8",
                "malformed-toml": "vfsd: ERROR: boot config invalid",
            }[case]
            if marker not in serial:
                return fail(f"expected marker not found: {marker!r}")
            if "PANIC:" in serial or "Kernel Oops" in serial:
                return fail("kernel reported a panic or oops")
            if "vfsd: INFO: initd started pid=" in serial:
                return fail("service startup continued after configset rejection")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True, help="source build containing boot artifacts")
    parser.add_argument("--timeout", type=int, default=35)
    parser.add_argument("--gdb-port")
    parser.add_argument("case", choices=("valid", "missing", "duplicate", "malformed-utf8", "malformed-toml",
                                         "early-authority"))
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    return _run_case(args.build_dir.expanduser().resolve(), args.case, args.timeout, args.gdb_port)


if __name__ == "__main__":
    raise SystemExit(main())
