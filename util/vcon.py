#!/usr/bin/env python3
"""Interact with a running NaOS guest shell over its VirtioConsole Unix socket.

This module serves both as a host CLI for interactive/AI debugging and as an
importable client library for automated Python tests.
"""

from __future__ import annotations

import argparse
import os
import re
import secrets
import select
import socket
import sys
import termios
import time
import tty
from dataclasses import dataclass
from pathlib import Path

from build_paths import BuildDirectoryError, build_paths, resolve_build_directory


class VconError(RuntimeError):
    """Raised when a VirtioConsole transport or protocol operation fails."""


class VconTimeoutError(VconError):
    """Raised when waiting for the VirtioConsole socket or shell times out."""


@dataclass(frozen=True)
class ExecResult:
    """Result of one command executed inside the NaOS guest shell."""

    command: str
    exit_code: int
    output: str
    elapsed_seconds: float
    klog_delta: str = ""


def _normalize_pty_newlines(text: str) -> str:
    return text.replace("\r\n", "\n").replace("\r", "\n")


def _extract_framed_output(buffer: str, begin_marker: str, end_prefix: str) -> tuple[str, int] | None:
    """Extract output and exit code between echo-immune BEGIN/END markers."""
    normalized = _normalize_pty_newlines(buffer)
    begin_index = normalized.find(begin_marker)
    if begin_index < 0:
        return None
    payload_start = begin_index + len(begin_marker)
    if payload_start < len(normalized) and normalized[payload_start] == "\n":
        payload_start += 1
    end_match = re.search(rf"{re.escape(end_prefix)}:(-?\d+)__", normalized[payload_start:])
    if end_match is None:
        return None
    payload = normalized[payload_start : payload_start + end_match.start()]
    if payload.endswith("\n"):
        payload = payload[:-1]
    return payload, int(end_match.group(1))


def _build_exec_payload(command: str, nonce: str) -> bytes:
    """Wrap *command* in echo-immune BEGIN/END markers.

    The marker tokens are assembled at runtime via shell quote concatenation
    with the ``echo`` builtin so the echoed input line never matches the
    rendered marker strings and framing itself requires no external process.
    """
    stripped = command.rstrip("\r\n")
    if "\n" not in stripped:
        line = (
            f"echo ''; echo '__NAOS_BEGIN_''{nonce}__'; "
            f"{stripped}; "
            f"__naos_rc=$?; "
            f"echo ''; echo '__NAOS_END_''{nonce}__:'\"$__naos_rc\"'__'\n"
        )
        return line.encode("utf-8")

    # Multiline scripts execute through a quoted heredoc into sh -s. The outer
    # shell reads (and the PTY echoes) the entire heredoc up to EOF before
    # starting sh -s, so no echoed lines can leak between BEGIN and END.
    eof_tag = f"__NAOS_EOF_{nonce}__"
    script = (
        f"sh -s <<'{eof_tag}'\n"
        f"echo ''; echo '__NAOS_BEGIN_''{nonce}__'\n"
        f"{stripped}\n"
        f"__naos_rc=$?\n"
        f"echo ''; echo '__NAOS_END_''{nonce}__:'\"$__naos_rc\"'__'\n"
        f"{eof_tag}\n"
    )
    return script.encode("utf-8")


class VconClient:
    """Stateful client for one VirtioConsole Unix socket session."""

    def __init__(
        self,
        socket_path: str | Path,
        serial_log: str | Path | None = None,
        connect_timeout: float = 30.0,
    ) -> None:
        self.socket_path = Path(socket_path)
        self.serial_log = Path(serial_log) if serial_log is not None else None
        self.connect_timeout = connect_timeout
        self._sock: socket.socket | None = None
        self._ready = False
        self._rx_buffer = bytearray()

    def __enter__(self) -> VconClient:
        self.connect(timeout=self.connect_timeout)
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()

    @property
    def is_connected(self) -> bool:
        return self._sock is not None

    def connect(self, timeout: float | None = None) -> None:
        """Connect to the QEMU VirtioConsole Unix socket, retrying until ready."""
        if self._sock is not None:
            return
        limit = self.connect_timeout if timeout is None else timeout
        deadline = time.monotonic() + limit
        last_error: OSError | None = None
        while True:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                sock.connect(str(self.socket_path))
                sock.setblocking(False)
                self._sock = sock
                self._ready = False
                self._rx_buffer.clear()
                return
            except OSError as error:
                sock.close()
                last_error = error
                if time.monotonic() >= deadline:
                    raise VconTimeoutError(
                        f"timed out connecting to {self.socket_path} after {limit:.1f}s: {last_error}"
                    ) from error
                time.sleep(0.05)

    def close(self) -> None:
        """Disconnect from the VirtioConsole socket (triggers guest SIGHUP via gettyd)."""
        if self._sock is not None:
            try:
                self._sock.close()
            finally:
                self._sock = None
                self._ready = False
                self._rx_buffer.clear()

    def _require_socket(self) -> socket.socket:
        if self._sock is None:
            raise VconError("VirtioConsole client is not connected")
        return self._sock

    def _send_all(self, data: bytes, deadline: float) -> None:
        sock = self._require_socket()
        view = memoryview(data)
        sent = 0
        while sent < len(view):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise VconTimeoutError("timed out writing to VirtioConsole socket")
            _, writable, _ = select.select([], [sock], [], min(remaining, 0.2))
            if not writable:
                continue
            try:
                chunk = sock.send(view[sent:])
            except BlockingIOError:
                continue
            except OSError as error:
                raise VconError(f"failed writing to {self.socket_path}: {error}") from error
            if chunk == 0:
                raise VconError(f"VirtioConsole socket closed while writing: {self.socket_path}")
            sent += chunk

    def _read_some(self, timeout: float) -> bytes:
        sock = self._require_socket()
        readable, _, _ = select.select([sock], [], [], max(timeout, 0.0))
        if not readable:
            return b""
        try:
            chunk = sock.recv(4096)
        except BlockingIOError:
            return b""
        except OSError as error:
            raise VconError(f"failed reading from {self.socket_path}: {error}") from error
        if chunk == b"":
            raise VconError(f"VirtioConsole socket closed by peer: {self.socket_path}")
        return chunk

    def _drain_pending(self, duration: float = 0.05) -> None:
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            chunk = self._read_some(min(0.01, max(0.0, deadline - time.monotonic())))
            if not chunk:
                break
        self._rx_buffer.clear()

    def _read_serial_offset(self) -> int | None:
        if self.serial_log is None or not self.serial_log.is_file():
            return None
        try:
            return self.serial_log.stat().st_size
        except OSError:
            return None

    def _read_serial_delta(self, offset: int | None) -> str:
        if offset is None or self.serial_log is None or not self.serial_log.is_file():
            return ""
        try:
            with self.serial_log.open("rb") as handle:
                handle.seek(offset)
                return handle.read().decode("utf-8", errors="replace")
        except OSError:
            return ""

    def wait_ready(self, timeout: float = 30.0) -> None:
        """Wait until gettyd has spawned /bin/sh on this port and it executes commands."""
        if self._sock is None:
            self.connect(timeout=timeout)
        if self._ready:
            return

        nonce = secrets.token_hex(6)
        marker = f"__NAOS_VCON_READY_{nonce}__"
        probe = f"echo ''; echo '__NAOS_VCON_READY_''{nonce}__'\n".encode("ascii")
        deadline = time.monotonic() + timeout
        next_probe_at = 0.0
        accumulated = ""

        while True:
            now = time.monotonic()
            if now >= deadline:
                snippet = accumulated[-400:].strip()
                raise VconTimeoutError(
                    f"timed out waiting for guest shell on {self.socket_path} after {timeout:.1f}s"
                    + (f" (last output: {snippet!r})" if snippet else "")
                )
            if now >= next_probe_at:
                self._send_all(probe, deadline)
                next_probe_at = now + 0.4
            wait_step = min(0.1, max(0.0, min(deadline, next_probe_at) - time.monotonic()))
            chunk = self._read_some(wait_step)
            if chunk:
                accumulated += _normalize_pty_newlines(chunk.decode("utf-8", errors="replace"))
                if marker in accumulated:
                    self._drain_pending(0.05)
                    self._ready = True
                    return

    def exec(self, command: str, timeout: float = 30.0, capture_klog: bool = False) -> ExecResult:
        """Execute *command* in the guest shell and return its output and exit code."""
        if not self._ready:
            self.wait_ready(timeout=timeout)

        nonce = secrets.token_hex(6)
        begin_marker = f"__NAOS_BEGIN_{nonce}__"
        end_prefix = f"__NAOS_END_{nonce}__"
        payload = _build_exec_payload(command, nonce)

        started = time.monotonic()
        deadline = started + timeout
        klog_offset = self._read_serial_offset() if capture_klog else None
        self._drain_pending(0.01)
        self._send_all(payload, deadline)

        accumulated = ""
        while True:
            extracted = _extract_framed_output(accumulated, begin_marker, end_prefix)
            if extracted is not None:
                output, exit_code = extracted
                klog_delta = self._read_serial_delta(klog_offset) if capture_klog else ""
                return ExecResult(
                    command=command,
                    exit_code=exit_code,
                    output=output,
                    elapsed_seconds=time.monotonic() - started,
                    klog_delta=klog_delta,
                )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                snippet = _normalize_pty_newlines(accumulated)[-600:].strip()
                raise VconTimeoutError(
                    f"command timed out after {timeout:.1f}s: {command!r}"
                    + (f"\n--- partial output ---\n{snippet}" if snippet else "")
                )
            chunk = self._read_some(min(0.1, remaining))
            if chunk:
                accumulated += chunk.decode("utf-8", errors="replace")


def attach_interactive(socket_path: Path, timeout: float = 30.0) -> int:
    """Attach the local terminal directly to the guest VirtioConsole socket."""
    with VconClient(socket_path, connect_timeout=timeout) as client:
        sock = client._require_socket()
        stdin_fd = sys.stdin.fileno()
        is_tty = os.isatty(stdin_fd)
        saved_attrs = termios.tcgetattr(stdin_fd) if is_tty else None
        print(f"Connected to {socket_path} (press Ctrl-] to detach)", file=sys.stderr)
        try:
            if is_tty:
                tty.setraw(stdin_fd)
            while True:
                readable, _, _ = select.select([sock, stdin_fd], [], [], 0.2)
                if sock in readable:
                    data = sock.recv(4096)
                    if not data:
                        return 0
                    os.write(sys.stdout.fileno(), data)
                if stdin_fd in readable:
                    data = os.read(stdin_fd, 4096)
                    if not data:
                        return 0
                    # Ctrl-] (0x1d) detaches cleanly like telnet.
                    if b"\x1d" in data:
                        return 0
                    sock.sendall(data)
        finally:
            if saved_attrs is not None:
                termios.tcsetattr(stdin_fd, termios.TCSADRAIN, saved_attrs)
            print("\nDetached.", file=sys.stderr)


def _resolve_socket_and_log(args: argparse.Namespace) -> tuple[Path, Path | None]:
    if args.socket is not None:
        socket_path = args.socket.expanduser().resolve()
        serial_log = (
            build_paths(resolve_build_directory(args.build_dir)).serial_log
            if args.build_dir is not None
            else None
        )
        return socket_path, serial_log
    paths = build_paths(resolve_build_directory(args.build_dir))
    return paths.vcon_socket, paths.serial_log


def parse_arguments(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Execute commands or attach to a running NaOS guest over VirtioConsole."
    )
    parser.add_argument("--build-dir", help="CMake build directory owning vcon.sock and kernel_out.log")
    parser.add_argument("--socket", type=Path, help="explicit VirtioConsole Unix socket path")
    parser.add_argument(
        "--timeout",
        type=float,
        default=30.0,
        help="connect/readiness/command timeout in seconds (default: 30)",
    )

    subparsers = parser.add_subparsers(dest="action", required=True)
    subparsers.add_parser("wait-ready", help="wait until the guest shell responds on vcon")

    exec_parser = subparsers.add_parser("exec", help="run one command in the guest shell")
    exec_parser.add_argument(
        "--klog",
        action="store_true",
        help="print new kernel_out.log lines emitted during this command to stderr",
    )
    exec_parser.add_argument(
        "--stdin",
        action="store_true",
        help="read the command or shell script from standard input",
    )
    exec_parser.add_argument("command", nargs=argparse.REMAINDER, help="command string to execute")

    subparsers.add_parser("attach", help="interactively attach the local terminal to vcon")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_arguments(argv)
    try:
        socket_path, serial_log = _resolve_socket_and_log(args)
        if args.action == "wait-ready":
            with VconClient(socket_path, serial_log=serial_log, connect_timeout=args.timeout) as client:
                client.wait_ready(timeout=args.timeout)
            return 0

        if args.action == "attach":
            return attach_interactive(socket_path, timeout=args.timeout)

        if args.action == "exec":
            if args.stdin:
                command = sys.stdin.read()
            else:
                parts = list(args.command)
                if parts and parts[0] == "--":
                    parts = parts[1:]
                command = " ".join(parts)
            if not command.strip():
                print("vcon: empty command", file=sys.stderr)
                return 2
            with VconClient(socket_path, serial_log=serial_log, connect_timeout=args.timeout) as client:
                result = client.exec(command, timeout=args.timeout, capture_klog=args.klog)
            if result.output:
                sys.stdout.write(result.output)
                if not result.output.endswith("\n"):
                    sys.stdout.write("\n")
                sys.stdout.flush()
            if args.klog and result.klog_delta:
                sys.stderr.write("--- kernel_out.log delta ---\n")
                sys.stderr.write(result.klog_delta)
                if not result.klog_delta.endswith("\n"):
                    sys.stderr.write("\n")
                sys.stderr.flush()
            return result.exit_code
    except (BuildDirectoryError, VconError, OSError) as error:
        print(f"vcon: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
