#!/usr/bin/env python3
"""Exercise the managed console session on an isolated system disk."""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from boot_smoke import boot_succeeded
from initd_config_boot_smoke import copy_boot_fixture, install_boot_probe, replace_configset


ROOT = Path(__file__).resolve().parents[1]
CASES = (
    "directory",
    "publication",
    "no-framebuffer",
    "hook-missing",
    "hook-no-shell",
    "hook-invalid-shell",
    "hook-error",
    "hook-timeout",
    "shell-contract",
    "ttyd-restart",
    "consoled-restart",
    "initd-exit",
)
HOOK_STARTED = "initd: INFO: hook started pid="
HOOK_SKIPPED = "initd: INFO: hook skipped reason=profile-absent"
SHELL = re.compile(r"initd: INFO: shell started pid=(\d+) terminal_publication=(\d+) frontend=(None|Some\(\d+\))")


def replace_section(build: Path, name: str, body: str) -> None:
    config = build / "bin/system/services.toml"
    pattern = rf"(?ms)^\[{re.escape(name)}\]\n.*?(?=^\[|\Z)"
    source, replacements = re.subn(pattern, lambda _: f"[{name}]\n{body}\n\n", config.read_text(encoding="utf-8"))
    if replacements != 1:
        raise ValueError(f"expected one [{name}] section in {config}")
    replace_configset(build, source.encode("utf-8"))


def prepare_case(build: Path, case: str, command: list[str]) -> None:
    script = None
    if case == "directory":
        script = "/bin/rust-smoke-suite --initd-directory\n"
    elif case == "publication":
        install_boot_probe(build, "bin/rfsroot/bin/sys/initd")
        config = (build / "bin/system/services.toml").read_bytes()
        replace_configset(build, config + b'''
[[services]]
name = "watch-probe"
phase = "system"
image = { path = "/bin/rust-smoke-suite" }
args = ["--initd-watch-provider"]
provides = [{ uri = "naos://system/initd-smoke/watch", protocol = "ConsoleFrontend" }]
ready = { uris = ["naos://system/initd-smoke/watch"] }

[[services]]
name = "daemon-authority-probe"
phase = "system"
image = { path = "/bin/naos-smoke-suite" }
args = ["--initd-daemon-authority"]
root = "system"
provides = [{ uri = "naos://system/initd-smoke/daemon-authority", protocol = "ConsoleFrontend" }]
ready = { uris = ["naos://system/initd-smoke/daemon-authority"] }
''')
    elif case == "no-framebuffer":
        command.append("--no-vga")
    elif case == "hook-no-shell":
        root = build / "bin/rfsroot"
        (root / "bin/sh").unlink(missing_ok=True)
        (root / "etc/init.sh").write_text("#!/bin/sh\necho unexpected-hook-execution\n", encoding="utf-8")
    elif case == "hook-invalid-shell":
        shell = build / "bin/rfsroot/bin/sh"
        shell.unlink(missing_ok=True)
        shell.write_bytes(b"not an ELF image")
    elif case == "hook-error":
        script = "exit 7\n"
    elif case == "hook-timeout":
        replace_section(build, "session.hook", "timeout_ms = 1000\nstop_grace_ms = 2000")
        script = "exec /bin/busybox sleep 60\n"
    elif case == "shell-contract":
        replace_section(build, "session.shell", "\n".join((
            'path = "/bin/busybox"',
            'argv = ["sh", "/etc/initd-smoke-shell.sh", "initd-smoke-argv"]',
            'env = { PATH = "/bin:/bin/sys", INITD_SMOKE_ENV = "sealed-shell-environment" }',
        )))
        shell_script = build / "bin/rfsroot/etc/initd-smoke-shell.sh"
        shell_script.write_text(
            '/bin/naos-smoke-suite --initd-shell-contract "$1" || exit 1\n'
            'exec /bin/busybox sh -i\n',
            encoding="utf-8",
        )
        (build / "bin/rfsroot/bin/initd-invalid-elf").write_bytes(b"not an ELF image")
        script = "exit 0\n"
    elif case in {"ttyd-restart", "consoled-restart", "initd-exit"}:
        target = {"ttyd-restart": "ttyd", "consoled-restart": "consoled", "initd-exit": "initd"}[case]
        script = f"/bin/naos-smoke-suite --initd-peer-exit {target}\n"

    if script is not None:
        hook = build / "opt-in-init.sh"
        hook.write_text(f"#!/bin/sh\n{script}", encoding="utf-8")
        command.extend(("--init-script", str(hook)))


def replacement_ready(serial: str, service: str, before: int, expected_owner: str | None = None) -> bool:
    pattern = rf"initd: INFO: service={service} ready generation=(\d+) owner=(\d+)"
    old = re.search(pattern, serial[:before])
    new = re.search(pattern, serial[before:])
    return bool(
        old and new
        and (expected_owner is None or old[2] == expected_owner)
        and int(new[1]) > int(old[1])
        and new[2] != old[2]
    )


def count_initd_log_records(serial: str, marker: str) -> int:
    started = re.search(
        r"(?m)^\[\d+\]\s+\d+-(\d+)-\d+\s+\w+ vfsd: INFO: initd started pid=(\d+)",
        serial,
    )
    if started is None:
        return 0
    initd_pid = started[2]
    pattern = rf"(?m)^\[\d+\]\s+\d+-{initd_pid}-\d+\s+\w+ {re.escape(marker)}"
    return len(re.findall(pattern, serial))


def session_result(serial: str, case: str) -> str | None:
    if case == "publication":
        if "initd watch passed" in serial and "initd daemon authority passed" in serial and "PANIC:" not in serial:
            return None
        return "publication probe did not complete inside the alternate supervisor"
    if case == "initd-exit":
        inject = serial.find("initd fault injection stopping initd pid=")
        fatal = serial.find("vfsd: ERROR: initd exited pid=")
        fatal_line_start = serial.rfind("\n", 0, fatal) + 1 if fatal >= 0 else -1
        fatal_line = serial[fatal_line_start:].splitlines()[0] if fatal >= 0 else ""
        fatal_time = re.match(r"\[(\d+)\]", fatal_line)
        fatal_ticks = int(fatal_time[1]) if fatal_time else -1
        shell_times = [int(match[1]) for match in re.finditer(r"\[(\d+)\].*initd: INFO: shell started", serial)]
        if (inject >= 0 and fatal > inject and fatal_ticks >= 0 and boot_succeeded(serial[:fatal])
                and all(started <= fatal_ticks for started in shell_times)):
            return None
        return "initd exit did not stop the managed boot after the injected fault"
    if not boot_succeeded(serial):
        return "managed startup markers are incomplete"
    shells = list(SHELL.finditer(serial))
    if case == "directory" and "rust-smoke-suite: initd directory passed" not in serial:
        return "ordinary session authority probe did not pass"
    if case in {"no-framebuffer", "hook-missing", "hook-no-shell", "hook-invalid-shell"}:
        if (
            count_initd_log_records(serial, HOOK_SKIPPED) != 1
            or HOOK_STARTED in serial
            or "unexpected-hook-execution" in serial
        ):
            return "absent hook or interpreter was not skipped exactly once"
        if case == "hook-invalid-shell":
            if "optional /etc/init.sh hook skipped: /bin/sh is not a supported ELF image" not in serial:
                return "vfsd did not reject the invalid optional interpreter"
            if not shells:
                return "shell did not start after the invalid optional interpreter was skipped"
    elif count_initd_log_records(serial, HOOK_STARTED) != 1:
        return "hook did not start exactly once"

    if case == "no-framebuffer" and (not shells or shells[0][3] != "None" or "service=consoled ready" in serial):
        return "headless guest did not use the ttyd-only session"
    if case in {"hook-error", "hook-timeout"}:
        marker = "hook failed pid=" if case == "hook-error" else "hook stopped pid="
        outcome = serial.find(marker)
        if not shells or not (serial.find(HOOK_STARTED) < outcome < shells[0].start()):
            return "hook failure or timeout did not finish before starting the shell"
    if case == "shell-contract" and "initd shell contract passed" not in serial:
        return "configured argv, environment, foreground group, or shared stdio contract failed"
    if case == "shell-contract":
        for marker in (
            "initd shell contract: namespace-less exec rejected",
            "initd shell contract: exec fd 0/1/2 passed",
        ):
            if marker not in serial:
                return f"exec descriptor contract did not preserve {marker}"
    if case in {"ttyd-restart", "consoled-restart"}:
        service = case.removesuffix("-restart")
        fault = re.search(rf"initd fault injection stopping {service} pid=(\d+)", serial)
        if fault is None or not replacement_ready(serial, service, fault.start(), fault[1]):
            return f"{service} did not publish readiness from a new instance after the fault"
        if not shells or not any(shell.start() > fault.start() and shell[1] != shells[0][1] for shell in shells):
            return "interactive shell was not replaced after the lost publication"
        if case == "ttyd-restart":
            if not replacement_ready(serial, "consoled", fault.start()):
                return "consoled did not rebind after ttyd was replaced"
            if not any(shell[2] != shells[0][2] for shell in shells):
                return "shell did not attach to the replacement terminal publication"
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=55)
    parser.add_argument("case", choices=CASES)
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    source = args.build_dir.resolve()

    with tempfile.TemporaryDirectory(prefix=f"initd-{args.case}-", dir=source) as temporary:
        build = Path(temporary)
        command = [sys.executable, str(ROOT / "util/run.py"), "--build-dir", str(build),
                   "--no-gdb", "--timeout", str(args.timeout)]
        try:
            copy_boot_fixture(source, build)
            prepare_case(build, args.case, command)
            result = subprocess.run([*command, "q", "--iso", "-n", "--no-reboot"], cwd=ROOT, check=False)
            log = build / "kernel_out.log"
            serial = log.read_text(encoding="utf-8", errors="replace")
            if result.returncode not in (0, 124):
                failure_log = source / f"initd-{args.case}-failure.log"
                shutil.copyfile(log, failure_log)
                reason = f"runner exited {result.returncode}"
            else:
                reason = session_result(serial, args.case)
            if reason is None:
                return 0
            if result.returncode in (0, 124):
                failure_log = source / f"initd-{args.case}-failure.log"
                shutil.copyfile(log, failure_log)
            print(f"{reason}. Serial log: {failure_log}", file=sys.stderr)
        except (OSError, ValueError) as error:
            print(f"initd session smoke: {error}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
