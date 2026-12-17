#!/usr/bin/env python3
"""Exercise live NaOS image resolution, the result channel, and both offline CLIs."""

import argparse
import os
from pathlib import Path
import re
import shutil
from struct import pack, pack_into, unpack_from
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BIAS = 0x40000000
EXPECTED = ["busybox;ash_main 2", "busybox;ash_main;grep_main;[syscall];[kernel] 0xffffffff80201340 1"]


def fixture(build, tmp):
    image = build / "bin/rfsroot/bin/busybox"
    debug = build / "debug/rfsroot/bin/busybox.dbg"
    elf = subprocess.check_output(["readelf", "-Wnl", image], text=True, env={**os.environ, "LC_ALL": "C"})
    identity = re.search(r"Build ID: ([0-9a-f]+)", elf)[1]
    names = subprocess.check_output(["nm", "-S", debug], text=True)
    ash, grep = (int(re.search(rf"^(\w+) \w+ [Tt] {name}_main$", names, re.M)[1], 16) + BIAS
                 for name in ("ash", "grep"))
    for line in elf.splitlines():
        parts = line.split()
        if parts[:1] == ["LOAD"] and "E" in parts:
            offset, start, _, length = (int(x, 16) for x in parts[1:5])
            start += BIAS
            if start <= min(ash, grep) and max(ash, grep) < start + length:
                break
    else:
        raise ValueError("missing executable BusyBox segment")

    header = pack("<8sII4Q4I64s32s", b"NAOSPERF", 1, 160, 1, 2, 3, 123, 99, 3, 1, len(identity)//2,
                  bytes.fromhex(identity), b"busybox")
    mapping = pack("<II5Q", 1, 48, 9, start, start+length, offset, BIAS)
    user = pack("<IIQQ4IQ", 2, 48, 1000000222, 456, 2, 0, 1, 0, ash+1)
    mixed = pack("<IIQQ4I3Q", 2, 64, 2000000000, 457, 3, 3, 2, 1, grep, ash, 0xffffffff80201340)
    recording = header + mapping + user * 2 + mixed + pack("<II3Q", 3, 32, 3, 4, 1)
    (tmp / "test.naosperf").write_bytes(recording)
    source = """
        #include "bpf_event.h"
        int filter(const struct naos_bpf_event_v1 *e) { return e->cpu == 2 && e->tid == 42; }
    """
    subprocess.run(["clang", "--target=bpfel", "-I", ROOT / "naos/src/usr/bin", "-O2", "-x", "c", "-c", "-", "-o", tmp / "filter.o"],
                   input=source, text=True, check=True)
    subprocess.run(["clang", "--target=bpfel", "-I", ROOT / "naos/src/usr/bin", "-O2", "-c",
                    ROOT / "doc/examples/count.bpf.c", "-o", tmp / "count.o"], check=True)
    obj = bytearray((tmp / "filter.o").read_bytes())
    table, = unpack_from("<Q", obj, 40)
    count, = unpack_from("<H", obj, 60)
    section = next(table + i*64 for i in range(count) if unpack_from("<Q", obj, table+i*64+8)[0] & 4)
    code, = unpack_from("<Q", obj, section+24)
    pack_into("<B", obj, code, 0x85)  # helper call
    (tmp / "invalid.o").write_bytes(obj)
    return identity, (ash+1, start, start+length, offset, BIAS), section, code


def host(build, tmp, identity, addresses, section, code, collapse, flamegraph):
    src = ROOT / "naos/src/usr"
    subprocess.run(["cargo", "build", "--locked", "-p", "naos-symbols", "--target-dir", build / "observation-host"],
                   cwd=ROOT, check=True)
    env = {**os.environ, "LD_LIBRARY_PATH": str(build / "observation-host/debug")}
    for name, other in [("perf", "perf_script"), ("bpf", "bpf_verify")]:
        subprocess.run(["c++", "-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror",
                        "-I", src / "rust/naos-symbols/include", "-I", src / "rust/naos-sys/include",
                        *([src / "bin/bpf_program.cc"] if name == "bpf" else ["-DNAOS_PERF=1"]), src / "bin/symbol_command.cc", src / "bin/symbol_image.cc",
                        src / f"bin/{other}.cc", "-o", tmp / name], check=True)

    def run(name, *args, fail=False):
        p = subprocess.run([tmp / name, *args], cwd=tmp, env=env, text=True, capture_output=True)
        if p.returncode != int(fail) or (fail and p.stdout):
            raise RuntimeError(f"{args}: exit {p.returncode}, {p.stdout}, {p.stderr}")
        return p.stdout

    image = build / "bin/rfsroot/bin/busybox"
    debug = build / "debug/rfsroot/bin/busybox.dbg"
    wrong = build / "bin/rfsroot/bin/perf"
    query = ("lookup", image, identity, "ash_main", "--debug-file")
    assert "elf=" + hex(addresses[0]-BIAS-1) in run("bpf", *query, debug)
    run("bpf", *query, wrong, fail=True)
    assert run("perf", "symbolize", image, identity, *map(hex, addresses), "--debug-file", debug) == "ash_main+0x1\n"
    args = ("script", "-i", "test.naosperf")
    assert "busybox+" in run("perf", *args, "--format", "folded")
    run("perf", *args, "--debug-file", wrong, fail=True)
    text = run("perf", *args, "--debug-file", debug)
    assert "busybox 123/456 [002] 1.000000222: cpu-clock:" in text
    folded = run("perf", *args, "--debug-file", debug, "--format", "folded")
    assert folded.splitlines() == EXPECTED, folded
    if collapse:
        upstream = subprocess.check_output(["perl", collapse], input=text, text=True)
        assert sorted(upstream.splitlines()) == EXPECTED, upstream
    if flamegraph:
        svg = subprocess.check_output(["perl", flamegraph], input=folded, text=True)
        assert "<svg" in svg and "ash_main" in svg and "grep_main" in svg
        (build / "observation-flamegraph.svg").write_text(svg)
    original = (tmp / "test.naosperf").read_bytes()
    for at, value in [(8, 2), (16, 0), (56, 0xffffffff), (164, 0), (192, 0), (212, 1), (240, 65),
                      (len(original)-24, 4)]:
        broken = bytearray(original)
        pack_into("<I", broken, at, value)
        (tmp / "bad").write_bytes(broken)
        run("perf", "script", "-i", "bad", "--debug-file", debug, "--format", "folded", fail=True)
    for data in [original[:159], original[:-1], original + b"x"]:
        (tmp / "bad").write_bytes(data)
        run("perf", "script", "-i", "bad", fail=True)

    verify = ("verify", "--section", ".text", "--program")
    assert "verified" in run("bpf", *verify, "filter.o")
    run("bpf", *verify, "invalid.o", fail=True)
    run("bpf", "verify", "--section", ".other", "--program", "filter.o", fail=True)
    original = (tmp / "filter.o").read_bytes()
    for at, value in [(5, 2), (18, 62), (section+4, 4), (section+8, 7)]:
        obj = bytearray(original)
        obj[at] = value
        (tmp / "bad").write_bytes(obj)
        run("bpf", *verify, "bad", fail=True)

    def check(instructions, fail=True):
        obj = bytearray(original)
        payload = b"".join(pack("<BBhi", *ins) for ins in instructions)
        pack_into("<Q", obj, section+32, len(payload))
        obj[code:code+len(payload)] = payload
        (tmp / "custom.o").write_bytes(obj)
        run("bpf", *verify, "custom.o", fail=fail)

    end = (0x95, 0, 0, 0)
    load = (0x61, 0x12, 16, 0)
    branch = (0x15, 2, 1, 2)
    ret = (0xb7, 0, 0, 1)
    store = (0x7a, 10, -8, 1)
    read = (0x79, 0xa0, -8, 0)
    check([store, read, end], fail=False)
    check([load, branch, store, read, end])
    check([load, branch, ret, end])
    check([ret, (0x05, 0, -1, 0), end])
    check([ret, (0x05, 0, 1, 0), end])
    check([(0x79, 0x10, 64, 0), end])
    check([(0x79, 0xa0, -520, 0), end])
    check([(0xbf, 0x10, 0, 0), end])
    check([ret])
    print("offline observation host tests passed")


def guest(build, tmp, identity, addresses):
    for tree in ("system", "rfsroot", "host"):
        shutil.copytree(build / "bin" / tree, tmp / "bin" / tree, symlinks=True)
    programs = tmp / "bin/rfsroot/bin"
    for name in ["filter.o", "count.o", "invalid.o", "test.naosperf"]:
        shutil.copy2(tmp / name, programs)
    (programs / "live.naosperf").write_bytes(b"\x00" * 65536)
    (programs / "denied.naosperf").write_bytes(b"")
    shutil.copy2(build / "debug/rfsroot/bin/busybox.dbg", programs)
    subprocess.run(["objcopy", "--strip-debug", str(build / "debug/rfsroot/bin/naos-smoke-suite.dbg"),
                    str(programs / "naos-smoke-suite.dbg")], check=True)
    script = (ROOT / "tests/observation_init.sh").read_text().replace("@ID@", identity)
    for key, value in zip(["PC", "START", "END", "OFFSET", "BIAS"], addresses):
        script = script.replace(f"@{key}@", hex(value))
    (tmp / "init.sh").write_text(script)
    cmd = [sys.executable, ROOT / "util/run.py", "--build-dir", tmp, "--no-gdb", "--nographic",
           "--timeout", "90", "--init-script", tmp / "init.sh", "q", "--iso"]
    with (build / "observation-launch.log").open("w") as log:
        p = subprocess.run(cmd, cwd=ROOT, start_new_session=True, stdout=log, stderr=subprocess.STDOUT)
    serial = (tmp / "kernel_out.log").read_text(errors="replace")
    (build / "observation-kernel_out.log").write_text(serial)
    if p.returncode:
        raise RuntimeError(f"launcher failed: {p.returncode}")
    expected = re.search(r"image snapshot: expected pc=(0x[0-9a-f]+)", serial)
    resolved = re.search(r"resolved /bin/naos-smoke-suite!observation_fixture [^\n]* pc=(0x[0-9a-f]+)", serial)
    if not expected or not resolved or int(expected[1], 16) != int(resolved[1], 16):
        raise RuntimeError("live probe address does not match the target function")
    for marker in ["attached pid=", "done delivered=37 filtered=0 kernel_dropped=0 output_dropped=0", "bpf attach: live in-target JIT attach passed", "recorded pid=", "perf_workload_", "perf record: live mixed-stack profiling passed", "image snapshot: live grant, pagination and revocation passed", "bpf channel results, backpressure and stop passed", "ash_main [ash_main] elf=", "ash_main+0x1", "verified ", "unsupported jump or invalid operands",
                   "Build ID mismatch", *EXPECTED, "observation smoke: status=0"]:
        if marker not in serial:
            raise RuntimeError(f"guest missing {marker!r}")
    print("live and offline observation guest tests passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--stackcollapse", type=Path)
    parser.add_argument("--flamegraph", type=Path)
    parser.add_argument("--guest", action="store_true")
    args = parser.parse_args()
    build = args.build_dir.resolve()
    with tempfile.TemporaryDirectory(dir=build, prefix="observation-") as directory:
        tmp = Path(directory)
        params = fixture(build, tmp)
        host(build, tmp, *params, args.stackcollapse, args.flamegraph)
        if args.guest:
            guest(build, tmp, *params[:2])
