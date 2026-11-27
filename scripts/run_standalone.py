#!/usr/bin/env python3
"""Standalone launcher for downloads-service with isolated data-dir, policy, and health check."""
import argparse
import http.client
import json
from pathlib import Path
import subprocess
import sys
import time


def wait_health(host: str, port: int, timeout_s: float = 5.0) -> dict:
    deadline = time.monotonic() + timeout_s
    last_err = ""
    while time.monotonic() < deadline:
        try:
            conn = http.client.HTTPConnection(host, port, timeout=1.0)
            conn.request("GET", "/api/health")
            resp = conn.getresponse()
            body = resp.read().decode("utf-8", errors="replace")
            conn.close()
            if resp.status == 200:
                doc = json.loads(body)
                if doc.get("status") == "ok" and doc.get("interface") == "downloads.fpack/1":
                    return doc
                last_err = f"unexpected health payload: {body}"
        except Exception as exc:
            last_err = str(exc)
        time.sleep(0.05)
    raise RuntimeError(f"downloads-service health check failed: {last_err}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Start standalone downloads-service")
    parser.add_argument("--binary", required=True, help="Path to built downloads-service.exe")
    parser.add_argument("--data-dir", required=True, help="Isolated SQLite/lock directory")
    parser.add_argument("--policy", required=True, help="Path to policy JSON")
    parser.add_argument("--bind", default="127.0.0.1:0", help="Bind address (default 127.0.0.1:0)")
    parser.add_argument("--port-file", required=True, help="File to write bound port")
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.exists():
        print(f"error: downloads-service binary not found: {binary}", file=sys.stderr)
        return 2

    cmd = [
        str(binary),
        "--data-dir",
        str(Path(args.data_dir).resolve()),
        "--policy",
        str(Path(args.policy).resolve()),
        "--bind",
        args.bind,
        "--port-file",
        str(Path(args.port_file).resolve()),
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    line = proc.stdout.readline().strip() if proc.stdout else ""
    if not line.startswith("LISTENING "):
        err = proc.stderr.read() if proc.stderr else ""
        proc.kill()
        print(f"error: failed to bind downloads-service: {line} {err}", file=sys.stderr)
        return 1

    addr = line.split(" ", 1)[1]
    host, port_str = addr.rsplit(":", 1)
    port = int(port_str)
    health = wait_health(host, port)
    print(json.dumps({"ok": True, "pid": proc.pid, "url": f"http://{addr}", "health": health}))
    sys.stdout.flush()
    return proc.wait()


if __name__ == "__main__":
    raise SystemExit(main())
