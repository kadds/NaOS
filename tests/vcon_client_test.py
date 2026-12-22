#!/usr/bin/env python3
"""Unit tests for util/vcon.py against a real PTY-backed /bin/sh over Unix socket."""

from __future__ import annotations

import os
import pty
import select
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "util"))

from vcon import VconClient, VconTimeoutError  # noqa: E402


class _FakePtyServer:
    """Mimics QEMU VirtioConsole + gettyd (Unix socket <-> PTY <-> /bin/sh)."""

    def __init__(self, socket_path: Path) -> None:
        self.socket_path = socket_path
        self._stop = threading.Event()
        self._server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._server.bind(str(socket_path))
        self._server.listen(2)
        self._server.settimeout(0.1)
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self) -> _FakePtyServer:
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self._stop.set()
        self._thread.join(timeout=2.0)
        self._server.close()
        self.socket_path.unlink(missing_ok=True)

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._server.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self._handle_client(conn)

    def _handle_client(self, conn: socket.socket) -> None:
        master_fd, slave_fd = pty.openpty()
        proc = subprocess.Popen(
            ["/bin/sh"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            close_fds=True,
            preexec_fn=os.setsid,
        )
        os.close(slave_fd)
        conn.setblocking(False)
        try:
            while not self._stop.is_set() and proc.poll() is None:
                readable, _, _ = select.select([conn, master_fd], [], [], 0.05)
                if conn in readable:
                    try:
                        data = conn.recv(4096)
                    except OSError:
                        break
                    if not data:
                        break
                    os.write(master_fd, data)
                if master_fd in readable:
                    try:
                        data = os.read(master_fd, 4096)
                    except OSError:
                        break
                    if not data:
                        break
                    conn.sendall(data)
        finally:
            conn.close()
            os.close(master_fd)
            proc.terminate()
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="vcon-test-") as tmp:
        tmp_path = Path(tmp)
        sock_path = tmp_path / "vcon.sock"
        klog_path = tmp_path / "kernel_out.log"
        klog_path.write_text("boot line 1\n", encoding="utf-8")

        with _FakePtyServer(sock_path):
            with VconClient(sock_path, serial_log=klog_path, connect_timeout=5.0) as client:
                client.wait_ready(timeout=5.0)

                # Single-line command with echo enabled on PTY.
                res = client.exec("echo hello-vcon", timeout=5.0)
                assert res.exit_code == 0, res
                assert res.output == "hello-vcon\n", repr(res.output)

                # Output without trailing newline is preserved accurately.
                res = client.exec("printf 'no-nl'", timeout=5.0)
                assert res.exit_code == 0, res
                assert res.output == "no-nl", repr(res.output)

                # Non-zero exit code propagation.
                res = client.exec("echo failing; false", timeout=5.0)
                assert res.exit_code == 1, res
                assert res.output == "failing\n", repr(res.output)

                # Stateful session persists cwd across calls.
                res = client.exec("cd / && pwd", timeout=5.0)
                assert res.exit_code == 0 and res.output == "/\n", res

                # Multiline heredoc script without echo leakage.
                res = client.exec("x=21\ny=21\necho $((x + y))", timeout=5.0)
                assert res.exit_code == 0, res
                assert res.output == "42\n", repr(res.output)

                # Kernel log delta capture during command execution.
                res = client.exec(
                    f"echo 'kernel event during exec' >> '{klog_path}' && echo ok",
                    timeout=5.0,
                    capture_klog=True,
                )
                assert res.exit_code == 0 and res.output == "ok\n", res
                assert res.klog_delta == "kernel event during exec\n", repr(res.klog_delta)

                # Timeout behavior.
                try:
                    client.exec("sleep 5", timeout=0.3)
                except VconTimeoutError:
                    pass
                else:
                    raise AssertionError("expected VconTimeoutError for slow command")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
