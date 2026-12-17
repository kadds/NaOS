#!/usr/bin/env python3
"""Opt-in Linux dynamic attach preflight. Requires user hardware perf events."""

import argparse
import fcntl
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile

root = Path(__file__).resolve().parents[2]
src = root / "naos/src/usr/bin"


def build(directory, target):
    subprocess.run(["cargo", "build", "--locked", "--target-dir", target, "-p", "naos-bpf-agent",
                    "-p", "naos-symbols"], cwd=root, check=True)
    for lib in ("libnaos_bpf_agent.so", "libnaos_symbols.so"):
        shutil.copy2(target / "debug" / lib, directory)
    for exe, sources in [("identity", ["identity.cc"]), ("fixture", ["fixture.cc"]), ("bpf", ["controller.cc", src / "symbol_image.cc"])]:
        subprocess.run(["c++", "-std=c++20", "-O2", "-Wall", "-Wextra", "-Werror", "-I", src,
                        "-I", src.parent / "rust/naos-symbols/include",
                        *(root / "tests/bpf_attach" / name for name in sources),
                        "-Wl,--build-id=sha1", "-ldl", "-pthread", "-o", directory / exe], check=True)


def run(directory, program, approved, *, wrong_pid=False, symbol="handle_request", success=True):
    fd = os.memfd_create("approved-filter", os.MFD_ALLOW_SEALING)
    try:
        os.write(fd, approved)
        fcntl.fcntl(fd, fcntl.F_ADD_SEALS, fcntl.F_SEAL_WRITE | fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW)
        client, server = socket.socketpair(type=socket.SOCK_SEQPACKET)
        with client, server, subprocess.Popen(["./fixture", str(server.fileno()), str(fd)], cwd=directory,
                stdout=subprocess.PIPE, pass_fds=[server.fileno(), fd], text=True) as target:
            server.close()
            assert target.stdout.readline().strip() == "business started"
            assert "libnaos_bpf_agent" not in Path(f"/proc/{target.pid}/maps").read_text()
            result = subprocess.run(["./bpf", "attach", "--pid", str(target.pid + int(wrong_pid)), "--symbol",
                    "fixture!" + symbol, "--program", str(program), "--section", ".text", "--duration", "1s"],
                    cwd=directory, pass_fds=[client.fileno()], timeout=8, capture_output=True, text=True,
                    env={**os.environ, "LD_LIBRARY_PATH": str(directory), "NAOS_TEST_BPF_ENDPOINT": str(client.fileno())})
            client.close()
            remaining = target.communicate(timeout=5)[0]
            if success:
                assert result.returncode == target.returncode == 0, (result, remaining, target.returncode)
                assert "business finished calls=39" in remaining
                assert result.stdout.startswith(f"attached pid={target.pid} ")
            else:
                assert result.returncode == target.returncode == 1, (result, target.returncode)
                assert not result.stdout and "business finished calls=2" in remaining
            return result
    finally:
        os.close(fd)


def compile_filter(directory, name, expression):
    program = directory / name
    subprocess.run(["clang", "--target=bpfel", "-O2", "-I", src, "-x", "c", "-c", "-", "-o", program],
                   input='#include "bpf_event.h"\n__UINT64_TYPE__ filter(const struct naos_bpf_event_v1 *e) { return '
                         + expression + '; }', text=True, check=True)
    return program


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-dir", type=Path, required=True)
    parser.add_argument("--program", type=Path, help="authorize this .text filter instead of running regression cases")
    options = parser.parse_args()
    base = options.build_dir.resolve()
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base, prefix="bpf-attach-") as path:
        directory = Path(path)
        build(directory, base / "observation-host")
        subprocess.run([directory / "identity"], check=True)
        if options.program:
            program = options.program.resolve()
            if not 0 < program.stat().st_size <= 65536:
                parser.error("the Linux fixture accepts objects of 1 to 65536 bytes")
            result = run(directory, program, program.read_bytes())
            print(result.stdout, end="")
            return
        all_hits = compile_filter(directory, "all.o", "e->sequence")
        odds = compile_filter(directory, "odd.o", "e->sequence & 1")
        for program, delivered, filtered in [(all_hits, 37, 0), (odds, 19, 18)]:
            response = run(directory, program, program.read_bytes())
            lines = response.stdout.splitlines()
            assert len(lines) == delivered + 2
            assert lines[-1] == f"done delivered={delivered} filtered={filtered} kernel_dropped=0 output_dropped=0"
            for i, line in enumerate(lines[1:-1], 1):
                assert line.startswith(f"hit seq={i if not filtered else 2*i-1} ")
                assert line.endswith(f"value={i if not filtered else 1}")
            print(lines[0], lines[-1])
        run(directory, all_hits, odds.read_bytes(), success=False)
        run(directory, all_hits, all_hits.read_bytes(), success=False, wrong_pid=True)
        run(directory, all_hits, all_hits.read_bytes(), success=False, symbol="absent")
        # A valid symbol outside the pre-authorized entry fails at commit.
        run(directory, all_hits, all_hits.read_bytes(), success=False, symbol="main")
        bad = directory / "invalid.o"
        bad.write_bytes(b"invalid")
        assert "agent error stage=1" in run(directory, bad, bad.read_bytes(), success=False).stderr
        print("dynamic attach Linux preflight passed")


if __name__ == "__main__":
    main()
