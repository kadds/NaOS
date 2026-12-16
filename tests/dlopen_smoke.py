#!/usr/bin/env python3
"""Boot the opt-in runtime loader smoke and check the guest verdict."""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile


def check_tls(image: Path, *symbols: str) -> str:
    """Check the linked fixtures still use general-dynamic TLS."""
    elf = subprocess.check_output(
        ["readelf", "-W", "-n", "-l", "-r", "--dyn-syms", image],
        text=True, env={**os.environ, "LC_ALL": "C"},
    )
    if not re.search(r"^\s*TLS\s+0x", elf, re.M) or not re.search(
        r"R_X86_64_(?:JUMP_SLOT|GLOB_DAT)\s+\w+\s+__tls_get_addr\b", elf
    ):
        raise ValueError(f"missing TLS template or resolver in {image}")
    for symbol in symbols:
        for field in ("TLS", "R_X86_64_DTPMOD64", "R_X86_64_DTPOFF64"):
            if not re.search(rf"\b{field}\s+.*\b{re.escape(symbol)}\b", elf):
                raise ValueError(f"missing {field} for {symbol} in {image}")
    return elf


def guest_script(repo: Path, guest: Path, image: Path, sharing: bool) -> Path:
    """Use the built ELF as an independent reference for the guest queries."""
    elf = check_tls(image, "rust_tls")
    identity = re.search(r"Build ID: ([0-9a-f]+)", elf)
    symbol = re.search(r"\d+:\s+([0-9a-f]+)\s+\d+ FUNC\s+GLOBAL\s+DEFAULT\s+\d+ plugin_value\b", elf)
    if not identity or not symbol:
        raise ValueError(f"missing Build ID or plugin_value in {image}")
    address = int(symbol[1], 16)
    bias = 0x40000000
    for line in elf.splitlines():
        fields = line.split()
        if fields[:1] != ["LOAD"] or "E" not in fields:
            continue
        offset, start, _, length = (int(item, 16) for item in fields[1:5])
        if start <= address < start + length:
            break
    else:
        raise ValueError("plugin_value is outside executable segments")
    script = (repo / "tests/dlopen_init.sh").read_text()
    for key, value in dict(SHARING="1" if sharing else "0", BUILD_ID=identity[1], PC=hex(bias + address), START=hex(bias + start),
                           END=hex(bias + start + length), OFFSET=hex(offset), BIAS=hex(bias)).items():
        script = script.replace(f"@{key}@", value)
    path = guest / "dlopen_init.sh"
    path.write_text(script)
    return path


def replace_dynamic_string(image: bytes, original: str, replacement: str) -> bytes:
    old = original.encode("ascii") + b"\0"
    new = replacement.encode("ascii") + b"\0"
    if len(old) != len(new) or image.count(old) != 1:
        raise ValueError(f"unexpected dynamic string layout for {original}")
    return image.replace(old, new)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=45)
    parser.add_argument("--check-sharing", action="store_true", help="compare live CLI page frames via QEMU")
    parser.add_argument("--inject-failures", action="store_true", help="use the dlopen_fault_loader test target")
    args = parser.parse_args()

    repo = Path(__file__).resolve().parent.parent
    build = args.build_dir.resolve()
    fixtures = build / "test-only/dlopen"
    check_tls(fixtures / "dlopen-smoke-plugin.so", "initialized_tls", "uninitialized_tls")
    launcher_log = build / "dlopen-qemu-launch.log"
    serial_log = build / "dlopen-kernel_out.log"
    serial_log.unlink(missing_ok=True)
    # The guest gets its own disk, GRUB manifest and ISO. Even a killed run
    # cannot publish fixtures to another boot of the selected build.
    with tempfile.TemporaryDirectory(dir=build, prefix="dlopen-boot-") as directory:
        guest = Path(directory)
        for tree in ("system", "rfsroot", "host"):
            shutil.copytree(build / "bin" / tree, guest / "bin" / tree, symlinks=True)
        programs = guest / "bin/rfsroot/bin"
        if args.inject_failures:
            for directory in (guest / "bin/system", programs):
                shutil.copy2(fixtures / "ld-naos", directory / "ld-naos")
        for name in ("dlopen-smoke-plugin.so", "dlopen-rust-plugin.so", "dlopen-diamond.so"):
            shutil.copy2(fixtures / name, programs / name)
        # Keep the ELF layout intact while forcing failures before and after
        # the loader has acquired the dependency. Only the disposable guest
        # ever receives these negative fixtures.
        plugin = (fixtures / "dlopen-smoke-plugin.so").read_bytes()
        (programs / "dlopen-truncated.so").write_bytes(plugin[:64])
        for name, original, missing in (
            ("dlopen-denied.so", "libdlopendep.so", "libdlopenbad.so"),
            ("dlopen-unresolved.so", "dependency_value", "dependency_bogus"),
        ):
            (programs / name).write_bytes(replace_dynamic_string(plugin, original, missing))
        libraries = guest / "bin/system/lib"
        libraries.mkdir(exist_ok=True)
        for name in ("libdlopendep.so", "libdlopenlft.so", "libdlopenrgt.so", "libnaosstart.so"):
            shutil.copy2(fixtures / name, libraries)
        # The first branch is loadable. A cycle on the second must prevent
        # even the first branch's constructors from running.
        right = (fixtures / "libdlopenrgt.so").read_bytes()
        cyclic = replace_dynamic_string(right, "libdlopenrgt.so", "libdlopencyc.so")
        (libraries / "libdlopencyc.so").write_bytes(
            replace_dynamic_string(cyclic, "libdlopendep.so", "libdlopencyc.so")
        )
        diamond = (fixtures / "dlopen-diamond.so").read_bytes()
        (programs / "dlopen-cycle.so").write_bytes(
            replace_dynamic_string(diamond, "libdlopenrgt.so", "libdlopencyc.so")
        )
        shutil.copy2(fixtures / "libdlopenlft.so", programs)
        (programs / "dlopen-conflict.so").write_bytes(
            replace_dynamic_string(right, "libdlopenrgt.so", "libdlopenlft.so")
        )
        command = [
            sys.executable, str(repo / "util/run.py"),
            "--build-dir", str(guest), "--no-gdb", "--nographic",
            "--timeout", str(args.timeout),
            "--init-script", str(guest_script(repo, guest, fixtures / "dlopen-rust-plugin.so", args.check_sharing)),
            "q", "--iso",
        ]
        if args.check_sharing:
            from dlopen_frames import compare_frames
            for name in ("perf", "bpf"):
                (programs / name).unlink()
                subprocess.run(["strip", "-o", programs / name, fixtures / f"dlopen-{name}"], check=True)
            command[2:2] = ["-c", "4", "--monitor", str(guest / "frames.sock")]
        observation_error = None
        with launcher_log.open("w", encoding="utf-8") as log:
            with subprocess.Popen(command, cwd=repo, stdout=log, stderr=subprocess.STDOUT,
                                  start_new_session=True) as launcher:
                if args.check_sharing:
                    try:
                        compare_frames(guest, launcher, args.timeout)
                    except (OSError, RuntimeError) as error:
                        observation_error = error
        if (guest / "kernel_out.log").is_file():
            shutil.copy2(guest / "kernel_out.log", serial_log)
    if observation_error:
        print(f"sharing check failed: {observation_error} ({serial_log})", file=sys.stderr)
        return 1
    if launcher.returncode != 0:
        print(f"loader smoke launcher exited {launcher.returncode}: {launcher_log}", file=sys.stderr)
        return 1

    serial = serial_log.read_text(encoding="utf-8", errors="replace")
    verdicts = (
        "mlibc-tls: shared Rust/C++ PT_TLS, TCB, destructor, join, detach ready",
        "startup-needed smoke: main exports and TLS passed",
        "dlopen smoke: rollback passed",
        "dlopen smoke: threads=1 cold_ns=",
        "dlopen smoke: threads=2 open_ns=",
        "dlopen smoke: fatal plugin signal isolated",
        "dlopen smoke: exec passed",
        "dlopen smoke: guest child passed",
        "dlopen smoke: process exit passed",
        "dlopen smoke: Rust native passed",
        "dlopen smoke: Rust process exit passed",
        "dlopen smoke: passed",
        "plugin_value [plugin_value] elf=",
        "plugin_value+0x0",
        "dlopen smoke: status=0",
    )
    if args.inject_failures:
        verdicts += ("dlopen smoke: stage failures and release retry passed",)
    elif "dlopen smoke: stage failures and release retry passed" in serial:
        print("test fault injector active in normal loader", file=sys.stderr)
        return 1
    for verdict in verdicts:
        if verdict not in serial:
            print(f"loader smoke missing {verdict!r}: {serial_log}", file=sys.stderr)
            return 1
    print(f"loader smoke passed: {serial_log}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
