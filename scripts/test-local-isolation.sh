#!/bin/sh
set -eu

if [ "$(uname -s)" != "Darwin" ]; then
    echo "T1 isolation probe requires macOS sandbox-exec." >&2
    exit 2
fi

SANDBOX_EXEC="$(command -v sandbox-exec || true)"
if [ -z "$SANDBOX_EXEC" ]; then
    echo "T1 isolation probe requires the macOS sandbox-exec binary." >&2
    exit 2
fi

PYTHONDONTWRITEBYTECODE=1 python3 - "$SANDBOX_EXEC" <<'PY'
import socket
import subprocess
import sys
import threading

sandbox_exec = sys.argv[1]
listener = socket.socket()
listener.bind(("127.0.0.1", 0))
listener.listen(1)
listener.settimeout(5)
host, port = listener.getsockname()

denied_client = """
import errno, socket, sys
try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2)
except OSError as error:
    if error.errno in (errno.EPERM, errno.EACCES):
        print("DENIED")
        raise SystemExit(0)
    print(f"UNEXPECTED_ERROR:{error.errno}")
    raise SystemExit(11)
print("CONNECTION_ALLOWED")
raise SystemExit(10)
"""
deny_profile = "(version 1)(allow default)(deny network-outbound)"
denied = subprocess.run(
    [
        sandbox_exec,
        "-p",
        deny_profile,
        sys.executable,
        "-c",
        denied_client,
        host,
        str(port),
    ],
    capture_output=True,
    text=True,
    timeout=10,
)
if denied.returncode != 0 or denied.stdout.strip() != "DENIED":
    raise SystemExit(
        "FAIL: deny network-outbound did not reject loopback connect: "
        f"exit={denied.returncode}, stdout={denied.stdout.strip()!r}, "
        f"stderr={denied.stderr.strip()!r}"
    )
print("PASS: process policy denies an attempted loopback connection.")

server_errors = []


def serve_mock():
    try:
        connection, _ = listener.accept()
        with connection:
            connection.sendall(b"loopback-mock-ok")
    except OSError as error:
        server_errors.append(error)


server = threading.Thread(target=serve_mock, daemon=True)
server.start()
loopback_profile = (
    "(version 1)(allow default)(deny network-outbound)"
    f'(allow network-outbound (remote ip "localhost:{port}"))'
)
loopback_client = """
import socket, sys
with socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2) as connection:
    connection.settimeout(2)
    print(connection.recv(64).decode())
"""
try:
    allowed = subprocess.run(
        [
            sandbox_exec,
            "-p",
            loopback_profile,
            sys.executable,
            "-c",
            loopback_client,
            host,
            str(port),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    server.join(timeout=6)
    if (
        allowed.returncode != 0
        or allowed.stdout.strip() != "loopback-mock-ok"
        or server.is_alive()
        or server_errors
    ):
        raise SystemExit(
            "FAIL: loopback allow rule did not reach local mock: "
            f"exit={allowed.returncode}, stdout={allowed.stdout.strip()!r}, "
            f"stderr={allowed.stderr.strip()!r}, server_errors={server_errors!r}"
        )
finally:
    listener.close()

print("PASS: explicit localhost:<port> exception reaches the loopback mock.")
print("LIMIT: no non-loopback or public address was contacted; public egress is unverified.")
PY
