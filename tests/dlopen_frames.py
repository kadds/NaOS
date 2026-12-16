"""Compare simultaneous mappings of libnaos_symbols.so through QEMU HMP."""

from pathlib import Path
import re
import socket
import subprocess
import time


TAGS = {"4e414f5350455246": "perf", "4e414f5342504621": "bpf"}


def hmp(monitor: socket.socket, command: str = "") -> str:
    if command:
        monitor.sendall(command.encode("ascii") + b"\n")
    reply = bytearray()
    while b"(qemu)" not in reply:
        chunk = monitor.recv(8192)
        if not chunk:
            raise RuntimeError("QEMU closed the monitor")
        reply.extend(chunk)
    return reply.decode("ascii", errors="replace")


def snapshot(monitor: socket.socket) -> dict:
    hmp(monitor, "stop")
    try:
        registers = hmp(monitor, "info registers -a")
        samples = {}
        for cpu, block in re.findall(r"CPU#(\d+)\s*(.*?)(?=CPU#|\(qemu\))", registers, re.S):
            values = dict(re.findall(r"\b(CR3|R1[2-5])\s*=([0-9a-fA-F]+)", block))
            role = TAGS.get(values.get("R12", "").lower())
            if not role or "CPL=3" not in block:
                continue
            hmp(monitor, f"cpu {int(cpu)}")
            frames = []
            for register in ("R13", "R14", "R15"):
                address = int(values[register], 16)
                result = hmp(monitor, f"gva2gpa {address:#x}")
                match = re.search(r"gpa:\s*0x([0-9a-fA-F]+)", result)
                if not match:
                    raise RuntimeError(f"cannot translate {role} {register}: {result[-180:]}")
                frames.append(int(match[1], 16) >> 12)
            samples[role] = (int(values["CR3"], 16) >> 12, *frames)
        return samples
    finally:
        hmp(monitor, "cont")


def compare_frames(guest: Path, launcher: subprocess.Popen, timeout: int) -> None:
    deadline = time.monotonic() + timeout
    log = guest / "kernel_out.log"
    while time.monotonic() < deadline and launcher.poll() is None:
        if log.exists():
            serial = log.read_bytes()
            if all(f"dlopen smoke: {name} pages ready".encode() in serial for name in TAGS.values()):
                break
        time.sleep(0.04)
    else:
        raise RuntimeError("symbol commands did not reach both observation points")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as monitor:
        monitor.settimeout(3)
        monitor.connect(str(guest / "frames.sock"))
        hmp(monitor)
        # The guest scheduler may time-slice both commands on one vCPU.
        # Both handles stay open from "ready" through "done".
        samples = {}
        for _ in range(60):
            samples.update(snapshot(monitor))
            if b"pages done" in log.read_bytes():
                raise RuntimeError(f"observation interval ended before both samples: {samples}")
            if len(samples) == 2:
                break
            time.sleep(0.025)
        else:
            raise RuntimeError(f"could not sample both processes: {samples}")
    perf, bpf = samples["perf"], samples["bpf"]
    if any(0 in frames or len(set(frames)) != 4 for frames in samples.values()):
        raise RuntimeError(f"invalid page frames: {samples}")
    if perf[0] == bpf[0] or perf[1:3] != bpf[1:3] or perf[3] == bpf[3]:
        raise RuntimeError(f"unexpected page frames (CR3, RX, R, RW): {samples}")
    print(f"shared code and rodata, private data (CR3, RX, R, RW): {samples}")
