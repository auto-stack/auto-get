import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import random
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import zlib
from urllib.parse import urlsplit


if len(sys.argv) < 2:
    raise SystemExit(
        "Usage: python test_service.py <built downloads-service executable> [unittest options]"
    )
BINARY = Path(sys.argv.pop(1)).resolve()
BODY = bytes(range(256)) * 4096  # 1 MiB
BODY_V2 = bytes(reversed(range(256))) * 4096
CRED_A = "a" * 64
CRED_B = "b" * 64
CRED_DESKTOP = "c" * 64
CRED_DESKTOP_RO = "d" * 64
IFACE = "downloads.fpack/1"


class OriginHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        self.close_connection = True
        if self.headers.get("Range") == "bytes=0-0" and not self.headers.get("If-Range"):
            # Range probe of the segmented path; this origin honours ranges.
            self.serve_probe(path)
            return
        with self.server.lock:
            self.server.requests.append((path, self.headers.get("Range"), self.headers.get("If-Range")))
            self.server.active_count += 1
            if self.server.active_count > self.server.max_active:
                self.server.max_active = self.server.active_count
        try:
            self.handle_path(path)
        finally:
            with self.server.lock:
                self.server.active_count -= 1

    def serve_probe(self, path):
        gated = path == "/gated.bin"
        length = len(self.server.body) if gated else len(BODY)
        etag = self.server.etag if gated else '"fast"'
        with self.server.lock:
            self.server.probes.append(path)
        self.send_response(206)
        self.send_header("Content-Length", "1")
        self.send_header("Content-Range", f"bytes 0-0/{length}")
        self.send_header("ETag", etag)
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(b"\0")
        self.wfile.flush()

    def handle_path(self, path: str):
        if path.startswith("/slow/"):
            self.send_response(200)
            self.send_header("Content-Length", str(len(BODY)))
            self.send_header("ETag", '"slow"')
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(BODY[:16])
            self.wfile.flush()
            self.server.slow_started.release()
            self.server.slow_gate.wait(timeout=5)
            try:
                self.wfile.write(BODY[16:])
                self.wfile.flush()
            except OSError:
                pass
            return

        if path == "/gated.bin":
            range_hdr = self.headers.get("Range")
            if_range = self.headers.get("If-Range")
            if range_hdr and if_range == self.server.etag:
                offset = int(range_hdr.removeprefix("bytes=").removesuffix("-"))
                payload = self.server.body[offset:]
                self.send_response(206)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header(
                    "Content-Range",
                    f"bytes {offset}-{len(self.server.body) - 1}/{len(self.server.body)}",
                )
                self.send_header("ETag", self.server.etag)
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)
                self.wfile.flush()
                return

            payload = self.server.body
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("ETag", self.server.etag)
            self.send_header("Connection", "close")
            self.end_headers()
            half = len(payload) // 2
            self.wfile.write(payload[:half])
            self.wfile.flush()
            self.server.first_half_sent.set()
            if self.server.hold_second_half:
                self.server.second_half_gate.wait(timeout=5)
            try:
                self.wfile.write(payload[half:])
                self.wfile.flush()
            except OSError:
                pass
            return

        if path == "/weak.bin":
            self.send_response(200)
            self.send_header("Content-Length", str(len(BODY)))
            self.send_header("ETag", 'W/"weak-1"')
            self.send_header("Connection", "close")
            self.end_headers()
            half = len(BODY) // 2
            self.wfile.write(BODY[:half])
            self.wfile.flush()
            self.server.first_half_sent.set()
            if self.server.hold_second_half:
                self.server.second_half_gate.wait(timeout=5)
            try:
                self.wfile.write(BODY[half:])
                self.wfile.flush()
            except OSError:
                pass
            return

        if path == "/bad206.bin":
            range_hdr = self.headers.get("Range")
            if range_hdr:
                payload = BODY[9999:]
                self.send_response(206)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Content-Range", f"bytes 9999-{len(BODY) - 1}/{len(BODY)}")
                self.send_header("ETag", '"v1"')
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)
                self.wfile.flush()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(BODY)))
            self.send_header("ETag", '"v1"')
            self.send_header("Connection", "close")
            self.end_headers()
            half = len(BODY) // 2
            self.wfile.write(BODY[:half])
            self.wfile.flush()
            self.server.first_half_sent.set()
            if self.server.hold_second_half:
                self.server.second_half_gate.wait(timeout=5)
            return

        if path == "/bad416.bin":
            if self.headers.get("Range"):
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{len(BODY)}")
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(BODY)))
            self.send_header("ETag", '"v1"')
            self.send_header("Connection", "close")
            self.end_headers()
            half = len(BODY) // 2
            self.wfile.write(BODY[:half])
            self.wfile.flush()
            self.server.first_half_sent.set()
            if self.server.hold_second_half:
                self.server.second_half_gate.wait(timeout=5)
            return

        if path == "/missing":
            self.send_response(404)
            self.send_header("Content-Length", "7")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(b"missing")
            self.wfile.flush()
            return

        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("ETag", '"fast"')
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(BODY)
        self.wfile.flush()


class ServiceTestCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data_dir = self.root / "data"
        self.allowed_a = self.root / "allowed_a"
        self.allowed_b = self.root / "allowed_b"
        self.allowed_desktop = self.root / "allowed_desktop"
        self.outside = self.root / "outside"
        for d in (self.data_dir, self.allowed_a, self.allowed_b, self.allowed_desktop, self.outside):
            d.mkdir(parents=True, exist_ok=True)

        self.policy_path = self.root / "policy.json"
        self.policy_path.write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "cred": CRED_A,
                            "principal": "app-a",
                            "source_app_id": "explorer",
                            "operations": [
                                "submit",
                                "get",
                                "list",
                                "pause",
                                "resume",
                                "cancel",
                                "retry",
                                "receipt",
                            ],
                            "dir_scopes": [str(self.allowed_a)],
                        },
                        {
                            "cred": CRED_B,
                            "principal": "app-b",
                            "source_app_id": "reader",
                            "operations": ["submit", "get", "list", "receipt"],
                            "dir_scopes": [str(self.allowed_b)],
                        },
                        {
                            "cred": CRED_DESKTOP,
                            "principal": "desktop-center",
                            "source_app_id": "auto-get",
                            "operations": [
                                "submit",
                                "get",
                                "list",
                                "sources",
                                "pause",
                                "resume",
                                "cancel",
                                "retry",
                                "receipt",
                            ],
                            "global_operations": [
                                "list",
                                "sources",
                                "get",
                                "pause",
                                "resume",
                                "cancel",
                                "retry",
                                "receipt",
                            ],
                            "dir_scopes": [str(self.allowed_desktop)],
                        },
                        {
                            "cred": CRED_DESKTOP_RO,
                            "principal": "desktop-ro",
                            "source_app_id": "auto-get",
                            "operations": ["get", "list", "sources", "pause", "cancel"],
                            "global_operations": ["list", "sources", "get"],
                            "dir_scopes": [],
                        },
                    ]
                }
            ),
            encoding="utf-8",
        )

        self.origin = self.start_origin()
        self.origin_url = f"http://127.0.0.1:{self.origin.server_port}"
        self.daemons = []
        self.addCleanup(self.stop_all_daemons)

    def stop_all_daemons(self):
        for _proc, stop in reversed(self.daemons):
            stop()
        self.daemons.clear()


    def stop_daemon(self, proc):
        """Stop one daemon of this test so another can take its instance lock."""
        for index, (started, stop) in enumerate(self.daemons):
            if started is proc:
                stop()
                self.daemons.pop(index)
                return
        self.fail("daemon was not started by this test")

    def start_origin(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
        server.lock = threading.Lock()
        server.requests = []
        server.active_count = 0
        server.max_active = 0
        server.slow_started = threading.Semaphore(0)
        server.slow_gate = threading.Event()
        server.probes = []
        server.first_half_sent = threading.Event()
        server.second_half_gate = threading.Event()
        server.hold_second_half = True
        server.etag = '"v1"'
        server.body = BODY
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        return server

    def start_daemon(self, max_global=4, max_per_origin=2, extra_args=(), env=None):
        port_file = self.root / f"port-{time.time_ns()}.txt"
        proc = subprocess.Popen(
            [
                str(BINARY),
                "--data-dir",
                str(self.data_dir),
                "--policy",
                str(self.policy_path),
                "--bind",
                "127.0.0.1:0",
                "--max-global",
                str(max_global),
                "--max-per-origin",
                str(max_per_origin),
                *extra_args,
                "--port-file",
                str(port_file),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )

        def stop_proc():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)
            if proc.stdout:
                proc.stdout.close()
            if proc.stderr:
                proc.stderr.close()

        self.daemons.append((proc, stop_proc))
        line = proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        port = int(line.rsplit(":", 1)[1])
        return proc, port

    def api(self, port, path, body=None, method="POST"):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=4)
        try:
            headers = {}
            raw = None
            if body is not None:
                raw = json.dumps(body).encode("utf-8")
                headers["Content-Type"] = "application/json"
            conn.request(method, path, body=raw, headers=headers)
            resp = conn.getresponse()
            data = json.loads(resp.read().decode("utf-8"))
            return resp.status, data
        finally:
            conn.close()

    def wait_state(self, port, cred, task_id, wanted, timeout=4.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            status, data = self.api(
                port,
                "/api/get",
                {"interface_version": IFACE, "cred": cred, "task_id": task_id},
            )
            self.assertEqual(status, 200, data)
            if data["task"]["state"] in wanted:
                return data["task"]
            time.sleep(0.02)
        self.fail(f"task {task_id} did not reach {wanted}, last={data}")


class ServiceTests(ServiceTestCase):
    def test_health_version_gate_idempotency_and_policy_auth(self):
        _, port = self.start_daemon()
        st, health = self.api(port, "/api/health", method="GET")
        self.assertEqual(st, 200)
        # `capabilities` is additive: the v1 fields stay as they were.
        self.assertEqual(health["status"], "ok")
        self.assertEqual(health["interface"], IFACE)
        self.assertEqual(health["capabilities"]["checksum_algorithms"], ["crc32", "sha256"])

        # A plain POST health carries the same body.
        st, posted = self.api(port, "/api/health", {})
        self.assertEqual(posted, health)

        st, bad_ver = self.api(
            port,
            "/api/list",
            {"interface_version": "downloads.fpack/999", "cred": CRED_A},
        )
        self.assertEqual(st, 400)
        self.assertEqual(bad_ver["error"], "unsupported_version")

        target = str(self.allowed_a / "fast.bin")
        st, sub1 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "req-1",
                "url": f"{self.origin_url}/fast.bin",
                "target": target,
            },
        )
        self.assertEqual(st, 200)
        self.assertTrue(sub1["created"])
        tid = sub1["task"]["task_id"]

        st, sub_dup = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "req-1",
                "url": f"{self.origin_url}/fast.bin",
                "target": target,
            },
        )
        self.assertEqual(st, 200)
        self.assertFalse(sub_dup["created"])
        self.assertEqual(sub_dup["task"]["task_id"], tid)

        st, sub_conflict = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "req-1",
                "url": f"{self.origin_url}/other.bin",
                "target": target,
            },
        )
        self.assertEqual(st, 409)
        self.assertEqual(sub_conflict["error"], "conflict")

        # Cross-principal access denied
        st, cross = self.api(
            port,
            "/api/get",
            {"interface_version": IFACE, "cred": CRED_B, "task_id": tid},
        )
        self.assertEqual(st, 403)

        # Outside dir_scope denied
        st, bad_path = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "req-out",
                "url": f"{self.origin_url}/fast.bin",
                "target": str(self.outside / "evil.bin"),
            },
        )
        self.assertEqual(st, 403)

        done = self.wait_state(port, CRED_A, tid, {"completed"})
        self.assertEqual(done["bytes_written"], len(BODY))
        self.assertEqual(Path(target).read_bytes(), BODY)

    def test_concurrency_limits_and_stable_pagination(self):
        origin2 = self.start_origin()
        origin2_url = f"http://127.0.0.1:{origin2.server_port}"
        _, port = self.start_daemon(max_global=4, max_per_origin=2)

        task_ids = []
        for i in range(4):
            st, res = self.api(
                port,
                "/api/submit",
                {
                    "interface_version": IFACE,
                    "cred": CRED_A,
                    "request_id": f"o1-{i}",
                    "url": f"{self.origin_url}/slow/{i}",
                    "target": str(self.allowed_a / f"o1-{i}.bin"),
                },
            )
            self.assertEqual(st, 200)
            task_ids.append(res["task"]["task_id"])

        for i in range(2):
            st, res = self.api(
                port,
                "/api/submit",
                {
                    "interface_version": IFACE,
                    "cred": CRED_A,
                    "request_id": f"o2-{i}",
                    "url": f"{origin2_url}/slow/{i}",
                    "target": str(self.allowed_a / f"o2-{i}.bin"),
                },
            )
            self.assertEqual(st, 200)
            task_ids.append(res["task"]["task_id"])

        for _ in range(2):
            self.assertTrue(self.origin.slow_started.acquire(timeout=3))
            self.assertTrue(origin2.slow_started.acquire(timeout=3))
        time.sleep(0.08)

        with self.origin.lock:
            self.assertLessEqual(self.origin.max_active, 2)
        with origin2.lock:
            self.assertLessEqual(origin2.max_active, 2)

        # Stable pagination (page size 2 across 6 tasks)
        seen = []
        cursor = 0
        for _ in range(3):
            st, page = self.api(
                port,
                "/api/list",
                {"interface_version": IFACE, "cred": CRED_A, "cursor": cursor, "limit": 2},
            )
            self.assertEqual(st, 200)
            seen.extend(t["task_id"] for t in page["tasks"])
            cursor = page["next_cursor"]
        self.assertIsNone(cursor)
        self.assertEqual(seen, task_ids)

        self.origin.slow_gate.set()
        origin2.slow_gate.set()
        for tid in task_ids:
            self.wait_state(port, CRED_A, tid, {"completed"})

    def test_pause_and_resume_with_range_and_strong_etag(self):
        _, port = self.start_daemon()
        target = self.allowed_a / "gated.bin"
        st, sub = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "pause-1",
                "url": f"{self.origin_url}/gated.bin",
                "target": str(target),
            },
        )
        self.assertEqual(st, 200)
        tid = sub["task"]["task_id"]

        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        time.sleep(0.05)

        st, paused = self.api(
            port,
            "/api/pause",
            {"interface_version": IFACE, "cred": CRED_A, "task_id": tid},
        )
        self.assertEqual(st, 200)
        self.assertEqual(paused["task"]["state"], "paused")
        self.assertEqual(paused["task"]["etag"], '"v1"')
        self.assertGreater(paused["task"]["bytes_written"], 0)
        self.assertTrue(Path(paused["task"]["part_path"]).exists())

        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()
        st, resumed = self.api(
            port,
            "/api/resume",
            {"interface_version": IFACE, "cred": CRED_A, "task_id": tid},
        )
        self.assertEqual(st, 200)

        done = self.wait_state(port, CRED_A, tid, {"completed"})
        self.assertEqual(done["bytes_written"], len(BODY))
        self.assertEqual(target.read_bytes(), BODY)
        self.assertEqual(len(self.origin.requests), 2)
        # The first request of a new task is the range probe; 1 MiB stays single.
        self.assertEqual(self.origin.probes, ["/gated.bin"])
        self.assertTrue(self.origin.requests[1][1].startswith("bytes="))
        self.assertEqual(self.origin.requests[1][2], '"v1"')

    def test_etag_change_weak_etag_bad_206_and_416_handling(self):
        _, port = self.start_daemon()

        # 1. Strong ETag changed -> server returns 200, client restarts from 0 (no append!)
        t1_path = self.allowed_a / "etag_change.bin"
        _, s1 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "ec-1",
                "url": f"{self.origin_url}/gated.bin",
                "target": str(t1_path),
            },
        )
        tid1 = s1["task"]["task_id"]
        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        time.sleep(0.05)
        self.api(port, "/api/pause", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid1})
        self.origin.etag = '"v2"'
        self.origin.body = BODY_V2
        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()
        self.api(port, "/api/resume", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid1})
        self.wait_state(port, CRED_A, tid1, {"completed"})
        self.assertEqual(t1_path.read_bytes(), BODY_V2)

        # 2. Bad 206 Content-Range -> fails
        self.origin.first_half_sent.clear()
        self.origin.second_half_gate.clear()
        self.origin.hold_second_half = True
        _, s2 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "bad206",
                "url": f"{self.origin_url}/bad206.bin",
                "target": str(self.allowed_a / "bad206.bin"),
            },
        )
        tid2 = s2["task"]["task_id"]
        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        time.sleep(0.05)
        self.api(port, "/api/pause", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid2})
        self.api(port, "/api/resume", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid2})
        f2 = self.wait_state(port, CRED_A, tid2, {"failed"})
        self.assertEqual(f2["error_code"], "invalid_partial_response")

        # 3. 416 when incomplete -> fails
        self.origin.first_half_sent.clear()
        _, s3 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "bad416",
                "url": f"{self.origin_url}/bad416.bin",
                "target": str(self.allowed_a / "bad416.bin"),
            },
        )
        tid3 = s3["task"]["task_id"]
        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        time.sleep(0.05)
        self.api(port, "/api/pause", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid3})
        self.api(port, "/api/resume", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid3})
        f3 = self.wait_state(port, CRED_A, tid3, {"failed"})
        self.assertEqual(f3["error_code"], "range_not_satisfiable")

    def test_restart_recovery_and_late_cancel_after_commit(self):
        proc1, port1 = self.start_daemon()
        target_gated = self.allowed_a / "recover.bin"
        _, sub = self.api(
            port1,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "rec-1",
                "url": f"{self.origin_url}/gated.bin",
                "target": str(target_gated),
            },
        )
        tid = sub["task"]["task_id"]
        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        time.sleep(0.05)
        self.api(port1, "/api/pause", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid})
        self.api(port1, "/api/resume", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid})

        # Kill daemon mid-flight and restart on same data_dir
        proc1.kill()
        proc1.wait(timeout=3)
        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()

        _, port2 = self.start_daemon()
        done = self.wait_state(port2, CRED_A, tid, {"completed"})
        self.assertEqual(target_gated.read_bytes(), BODY)
        self.assertEqual(done["bytes_written"], len(BODY))

        # Late cancel after commit preserves completed
        st, after_cancel = self.api(
            port2,
            "/api/cancel",
            {"interface_version": IFACE, "cred": CRED_A, "task_id": tid},
        )
        self.assertEqual(st, 200)
        self.assertEqual(after_cancel["task"]["state"], "completed")

    def test_single_instance_lock_rejects_second_daemon(self):
        _, _port = self.start_daemon()
        second = subprocess.run(
            [
                str(BINARY),
                "--data-dir",
                str(self.data_dir),
                "--policy",
                str(self.policy_path),
            ],
            capture_output=True,
            text=True,
            timeout=4,
        )
        self.assertNotEqual(second.returncode, 0)
        self.assertIn("instance lock", second.stderr)

    def test_c02_global_auth_isolation_and_spoof_rejection(self):
        _, port = self.start_daemon()
        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()

        # App A submits a task; client attempts to spoof source_app_id and scope.
        st, sub_a = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "c02-a1",
                "url": f"{self.origin_url}/small.bin",
                "target": str(self.allowed_a / "a1.bin"),
                "source_app_id": "spoofed-app",
                "scope": "global",
            },
        )
        self.assertEqual(st, 200)
        tid_a = sub_a["task"]["task_id"]
        self.assertEqual(sub_a["task"]["source_app_id"], "explorer")
        self.assertEqual(sub_a["task"]["owner_principal"], "app-a")
        self.wait_state(port, CRED_A, tid_a, {"completed"})

        # App B cannot read/control/receipt App A's task or request global scope.
        for ep in ("/api/get", "/api/receipt"):
            st, body = self.api(
                port, ep, {"interface_version": IFACE, "cred": CRED_B, "task_id": tid_a}
            )
            self.assertEqual(st, 403, body)
            self.assertEqual(body["error"], "permission_denied")

        for ep in ("/api/list", "/api/sources"):
            st, body = self.api(
                port, ep, {"interface_version": IFACE, "cred": CRED_B, "scope": "global"}
            )
            self.assertEqual(st, 403, body)
            self.assertEqual(body["error"], "permission_denied")

        # Read-only global desktop principal can read globally but cannot pause/cancel A's task.
        st, ro_list = self.api(
            port,
            "/api/list",
            {"interface_version": IFACE, "cred": CRED_DESKTOP_RO, "scope": "global"},
        )
        self.assertEqual(st, 200)
        self.assertEqual([t["task_id"] for t in ro_list["tasks"]], [tid_a])
        for ep in ("/api/pause", "/api/cancel"):
            st, body = self.api(
                port, ep, {"interface_version": IFACE, "cred": CRED_DESKTOP_RO, "task_id": tid_a}
            )
            self.assertEqual(st, 403, body)
            self.assertEqual(body["error"], "permission_denied")

        # Desktop submit still enforces its own dir_scopes.
        st, out_scope = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_DESKTOP,
                "request_id": "c02-d-bad",
                "url": f"{self.origin_url}/small.bin",
                "target": str(self.allowed_a / "escaped.bin"),
            },
        )
        self.assertEqual(st, 403)
        self.assertEqual(out_scope["error"], "permission_denied")

    def test_c02_global_filtering_pagination_sources_and_control(self):
        _, port = self.start_daemon()
        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()

        # Submit 2 tasks from App A (explorer), 1 slow task from App B (reader), 1 from Desktop (auto-get).
        _, s1 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "f-1",
                "url": f"{self.origin_url}/AlphaGuide.bin",
                "target": str(self.allowed_a / "AlphaGuide.bin"),
            },
        )
        _, s2 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": "f-2",
                "url": f"{self.origin_url}/missing",
                "target": str(self.allowed_a / "missing_file"),
            },
        )
        self.wait_state(port, CRED_A, s1["task"]["task_id"], {"completed"})
        self.wait_state(port, CRED_A, s2["task"]["task_id"], {"failed"})

        _, s3 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_B,
                "request_id": "f-3",
                "url": f"{self.origin_url}/slow/reader_pack.bin",
                "target": str(self.allowed_b / "reader_pack.bin"),
            },
        )
        tid_b = s3["task"]["task_id"]
        self.assertTrue(self.origin.slow_started.acquire(timeout=3))

        _, s4 = self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_DESKTOP,
                "request_id": "f-4",
                "url": f"{self.origin_url}/desk_item.bin",
                "target": str(self.allowed_desktop / "desk_item.bin"),
            },
        )
        self.assertEqual(s4["task"]["source_app_id"], "auto-get")
        self.wait_state(port, CRED_DESKTOP, s4["task"]["task_id"], {"completed"})

        # Sources endpoint aggregates across all pages and states.
        st, src_res = self.api(
            port,
            "/api/sources",
            {"interface_version": IFACE, "cred": CRED_DESKTOP, "scope": "global"},
        )
        self.assertEqual(st, 200)
        by_app = {row["source_app_id"]: row for row in src_res["sources"]}
        self.assertEqual(by_app["explorer"]["total_count"], 2)
        self.assertEqual(by_app["explorer"]["completed_count"], 1)
        self.assertEqual(by_app["explorer"]["failed_count"], 1)
        self.assertEqual(by_app["reader"]["active_count"], 1)
        self.assertEqual(by_app["auto-get"]["completed_count"], 1)

        # Global paginated list with limit=2 across 4 tasks.
        seen_ids = []
        cursor = 0
        for _ in range(3):
            st, page = self.api(
                port,
                "/api/list",
                {
                    "interface_version": IFACE,
                    "cred": CRED_DESKTOP,
                    "scope": "global",
                    "cursor": cursor,
                    "limit": 2,
                },
            )
            self.assertEqual(st, 200)
            seen_ids.extend(t["task_id"] for t in page["tasks"])
            if page["next_cursor"] is None:
                break
            cursor = page["next_cursor"]
        self.assertEqual(len(seen_ids), 4)
        self.assertEqual(len(set(seen_ids)), 4)

        # Combined filter: source_app_id + states + case-insensitive query.
        st, filtered = self.api(
            port,
            "/api/list",
            {
                "interface_version": IFACE,
                "cred": CRED_DESKTOP,
                "scope": "global",
                "source_app_id": "explorer",
                "states": ["completed"],
                "query": "alphaguide",
            },
        )
        self.assertEqual(st, 200)
        self.assertEqual([t["task_id"] for t in filtered["tasks"]], [s1["task"]["task_id"]])

        # Desktop global control: pause and resume App B's active task, then read its receipt.
        st, paused = self.api(
            port,
            "/api/pause",
            {"interface_version": IFACE, "cred": CRED_DESKTOP, "task_id": tid_b},
        )
        self.assertEqual(st, 200)
        self.assertEqual(paused["task"]["state"], "paused")
        self.assertEqual(paused["task"]["owner_principal"], "app-b")
        self.assertEqual(paused["task"]["source_app_id"], "reader")

        st, rcp = self.api(
            port,
            "/api/receipt",
            {"interface_version": IFACE, "cred": CRED_DESKTOP, "task_id": tid_b},
        )
        self.assertEqual(st, 200)
        self.assertEqual(rcp["receipt"]["action"], "pause")

        self.origin.slow_gate.set()
        st, resumed = self.api(
            port,
            "/api/resume",
            {"interface_version": IFACE, "cred": CRED_DESKTOP, "task_id": tid_b},
        )
        self.assertEqual(st, 200)
        self.wait_state(port, CRED_DESKTOP, tid_b, {"completed"})


# ---- PLAN-006: parallel ranges, per-segment resume, checksums, publish proof
#
# `SEG_THRESHOLD` lowers the production 16 MiB threshold so a 2 MiB resource
# splits into four 512 KiB segments; the production defaults are asserted by
# `segments::tests::production_defaults_match_the_service_limits`.

KIB = 1024
SEG_THRESHOLD = 64 * 1024
SEG = 512 * 1024
BIG = random.Random(20261130).randbytes(2 * 1024 * 1024)
BIG_ALT = random.Random(20261131).randbytes(2 * 1024 * 1024)
SMALL = random.Random(20261132).randbytes(32 * 1024)
MID = random.Random(20261133).randbytes(256 * 1024)
THRESH = ("--segment-threshold", str(SEG_THRESHOLD))
CHECKSUMS = {
    "crc32": lambda data: f"{zlib.crc32(data) & 0xFFFFFFFF:08x}",
    "sha256": lambda data: hashlib.sha256(data).hexdigest(),
}


def crc32_of(data):
    return f"{zlib.crc32(data) & 0xFFFFFFFF:08x}"


def sha256_of(data):
    return hashlib.sha256(data).hexdigest()


class DropConnection(Exception):
    pass


class RangeOriginHandler(BaseHTTPRequestHandler):
    """A byte-range origin with switchable protocol faults per resource."""

    protocol_version = "HTTP/1.1"
    CHUNK = 32 * 1024

    def log_message(self, *_args):
        pass

    def do_GET(self):
        srv = self.server
        path = urlsplit(self.path).path
        rng = self.headers.get("Range")
        if_range = self.headers.get("If-Range")
        probe = rng == "bytes=0-0"
        self.close_connection = True
        with srv.lock:
            mode = srv.modes.get(path, "ranges")
            body, etag = srv.files[path]
            if mode == "change_after_probe" and not probe:
                body, etag = srv.alt_files[path]
            record = {
                "path": path,
                "range": rng,
                "if_range": if_range,
                "probe": probe,
                "status": None,
                "bytes": 0,
                "at": time.monotonic(),
                "seg": "probe" if probe else None,
            }
            srv.log.append(record)
            if not probe:
                srv.seg_active += 1
                srv.seg_max_active = max(srv.seg_max_active, srv.seg_active)
        try:
            if seg_mode := srv.seg_modes.get(seg_hint := (int(rng.split("=")[1].split("-")[0]) // SEG if rng and rng != "bytes=0-0" else -1)):
                mode = seg_mode
            status, payload, headers, seg = self.plan(rng, if_range, probe, mode, body, etag)
            record["status"] = status
            record["seg"] = seg if seg is not None else record["seg"]
            hook = self.hook_for(path, seg) if status == 206 and not probe else None
            if srv.seg_delay and status == 206 and not probe:
                time.sleep(srv.seg_delay)
            if srv.barrier is not None and status == 206 and not probe:
                try:
                    srv.barrier.wait()
                except threading.BrokenBarrierError:
                    status, payload, headers = 500, b"barrier", {"Content-Length": "7"}
                    record["status"] = status
            limit = None
            if mode == "truncated_200" and rng is None:
                limit = len(payload) // 2
            if mode == "short_206" and status == 206 and not probe:
                limit = len(payload) // 2
            self.write_response(status, headers, payload, record, hook, limit)
            if status == 206 and not probe and record["bytes"] == len(payload):
                with srv.lock:
                    srv.done_segs.add((path, seg))
        except OSError:
            record["dropped"] = True
        finally:
            if not probe:
                with srv.lock:
                    srv.seg_active -= 1

    def plan(self, rng, if_range, probe, mode, body, etag):
        total = len(body)
        full = {"Content-Length": str(total), "ETag": etag}
        if rng is None:
            return 200, body, full, None
        match = re.fullmatch(r"bytes=(\d+)-(\d*)", rng)
        if not match:
            return 416, b"", {"Content-Length": "0", "Content-Range": f"bytes */{total}"}, None
        start = int(match.group(1))
        end = int(match.group(2)) if match.group(2) else total - 1
        # Weak validators and a failed If-Range are answered with the full file.
        if mode == "weak":
            return 200, body, {"Content-Length": str(total), "ETag": f"W/{etag}"}, None
        if if_range is not None and if_range != etag:
            return 200, body, full, None
        if mode == "ignore_range":
            return 200, body, full, None
        if start >= total or (mode == "always_416" and not probe):
            return 416, b"", {"Content-Length": "0", "Content-Range": f"bytes */{total}"}, None
        end = min(end, total - 1)
        cr_start, cr_total = start, total
        if not probe:
            if mode == "bad206_start":
                cr_start = start + 4096
            if mode == "bad206_total":
                cr_total = total + 4096
        payload = body[start : end + 1]
        headers = {
            "Content-Length": str(len(payload)),
            "Content-Range": f"bytes {cr_start}-{end}/{cr_total}",
            "ETag": etag,
        }
        if mode == "no_etag_206" and not probe:
            headers.pop("ETag")
        return 206, payload, headers, start // SEG

    def hook_for(self, path, seg):
        srv = self.server
        stall = srv.stall.get(path)
        if stall and stall["seg"] == seg and not stall.get("fired"):
            stall["fired"] = True

            def hook(sent):
                if sent >= stall["after"]:
                    # Let the other segments finish so exactly one is partial.
                    deadline = time.monotonic() + 5
                    while not stall.get("solo") and len([d for d in srv.done_segs if d[0] == path]) < 3:
                        if time.monotonic() > deadline:
                            break
                        time.sleep(0.01)
                    stall["reached"].set()
                    stall["gate"].wait(timeout=stall.get("timeout", 8))

            return hook
        drop = srv.drop.get(path)
        if drop and drop["seg"] == seg and drop["remaining"] > 0:
            drop["remaining"] -= 1
            return lambda sent: (_ for _ in ()).throw(DropConnection()) if sent >= drop["after"] else None
        return None

    def write_response(self, status, headers, payload, record, hook, limit):
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, value)
        self.send_header("Connection", "close")
        self.end_headers()
        sent = 0
        # A limited body stops at the cut-off while the headers still declare
        # the full length.
        sendable = payload if limit is None else payload[:limit]
        try:
            for index in range(0, len(sendable), self.CHUNK):
                if hook:
                    hook(sent)
                chunk = sendable[index : index + self.CHUNK]
                self.wfile.write(chunk)
                self.wfile.flush()
                sent += len(chunk)
                record["bytes"] = sent
            if limit is not None:
                raise DropConnection
        except (OSError, DropConnection):
            record["dropped"] = True



class CookieOriginHandler(BaseHTTPRequestHandler):
    """Serves the file only to a request that carries the member cookie."""

    protocol_version = "HTTP/1.1"
    body = b"member-only-bytes-0123456789"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        with self.server.lock:
            self.server.seen.append({k.lower(): v for k, v in self.headers.items()})
        allowed = self.headers.get("Cookie") == "session=ticket-1"
        payload = self.body if allowed else b""
        self.send_response(200 if allowed else 403)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        if payload:
            self.wfile.write(payload)
        self.wfile.flush()


class RequestHeaderTests(ServiceTestCase):
    def start_cookie_origin(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), CookieOriginHandler)
        server.lock = threading.Lock()
        server.seen = []
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        return server

    def submit(self, port, request_id, headers):
        return self.api(
            port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_A,
                "request_id": request_id,
                "url": f"{self.origin_url}/member.bin",
                "target": str(self.allowed_a / "member.bin"),
                "headers": headers,
            },
        )

    def test_request_headers_reach_the_origin(self):
        origin = self.start_cookie_origin()
        self.origin_url = f"http://127.0.0.1:{origin.server_port}"
        _, port = self.start_daemon()
        st, submitted = self.submit(
            port,
            "req-cookie",
            {"Cookie": "session=ticket-1", "Referer": "http://127.0.0.1/page", "User-Agent": "AutoScape-test"},
        )
        self.assertEqual(st, 200, submitted)
        task = self.wait_state(port, CRED_A, submitted["task"]["task_id"], {"completed"})
        self.assertEqual(task["state"], "completed")
        with open(self.allowed_a / "member.bin", "rb") as handle:
            self.assertEqual(handle.read(), CookieOriginHandler.body)
        self.assertTrue(origin.seen, "the service fetched the file itself")
        for request in origin.seen:
            self.assertEqual(request.get("cookie"), "session=ticket-1")
            self.assertEqual(request.get("referer"), "http://127.0.0.1/page")
            self.assertEqual(request.get("user-agent"), "AutoScape-test")

    def test_request_without_the_cookie_fails_by_name(self):
        origin = self.start_cookie_origin()
        self.origin_url = f"http://127.0.0.1:{origin.server_port}"
        _, port = self.start_daemon()
        st, submitted = self.submit(port, "req-anon", {})
        self.assertEqual(st, 200, submitted)
        task = self.wait_state(port, CRED_A, submitted["task"]["task_id"], {"failed"})
        self.assertEqual(task["state"], "failed")
        self.assertFalse((self.allowed_a / "member.bin").exists())
        self.assertTrue(all("cookie" not in request for request in origin.seen))

    def test_headers_outside_the_allowlist_are_refused(self):
        _, port = self.start_daemon()
        for name in ("Host", "Range", "X-Forwarded-For"):
            st, refused = self.submit(port, f"req-{name}", {name: "elsewhere"})
            self.assertEqual(st, 400, refused)
            self.assertEqual(refused["error"], "invalid_request")
            self.assertIn(name.lower(), refused["message"])
        st, bad_val = self.submit(port, "req-bad-val", {"Cookie": "a=1\r\nX-Injected: 1"})
        self.assertEqual(st, 400, bad_val)
        self.assertEqual(bad_val["error"], "invalid_request")
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_A}
        )
        self.assertEqual(listing["tasks"], [])

class SegmentedTests(ServiceTestCase):
    def start_origin(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), RangeOriginHandler)
        server.lock = threading.Lock()
        server.files = {
            "/big.bin": (BIG, '"big-v1"'),
            "/alt.bin": (BIG_ALT, '"alt-v1"'),
            "/mid.bin": (MID, '"mid-v1"'),
            "/small.bin": (SMALL, '"small-v1"'),
        }
        server.alt_files = {"/big.bin": (BIG_ALT, '"big-v2"')}
        server.log = []
        server.modes = {}
        server.stall = {}
        server.drop = {}
        server.barrier = None
        server.seg_modes = {}
        server.seg_delay = 0
        server.seg_active = 0
        server.seg_max_active = 0
        server.done_segs = set()
        server.handle_error = lambda *_args: None
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        return server

    def segmented_daemon(self, *extra):
        return self.start_daemon(extra_args=(*THRESH, *extra))

    def submit(self, port, req, name, checksum=None, request_id=None):
        body = {
            "interface_version": IFACE,
            "cred": CRED_A,
            "request_id": request_id or req,
            "url": f"{self.origin_url}{name}",
            "target": str(self.allowed_a / f"{req}.bin"),
        }
        if checksum is not None:
            body["checksum"] = checksum
        return self.api(port, "/api/submit", body)

    def requests(self, name, probe=None):
        rows = [r for r in self.origin.log if r["path"] == name]
        if probe is not None:
            rows = [r for r in rows if r["probe"] == probe]
        return rows

    def segment_requests(self, name):
        return [r for r in self.requests(name, probe=False) if r["range"]]

    def assert_completed(self, port, body, req, data, checksum=None):
        target = self.allowed_a / f"{req}.bin"
        done = self.wait_state(port, CRED_A, body["task"]["task_id"], {"completed"})
        self.assertEqual(done["bytes_written"], len(data))
        self.assertEqual(target.read_bytes(), data)
        self.assertEqual(done.get("checksum"), checksum)
        self.assertEqual(list(self.allowed_a.glob(".auto-get-*")), [], "staging left behind")
        return done

    def wait_segments(self, task_id, equal, at_least=None, timeout=4.0):
        """Wait until the durable segment checkpoints reach the given bytes."""
        at_least = at_least or {}
        deadline = time.monotonic() + timeout
        while True:
            persisted = dict(self.rows(f"SELECT idx, persisted FROM segments WHERE task_id = '{task_id}'"))
            if all(persisted.get(idx) == want for idx, want in equal.items()) and all(
                persisted.get(idx, 0) >= want for idx, want in at_least.items()
            ):
                return persisted
            if time.monotonic() > deadline:
                self.fail(f"segments of {task_id} did not reach {equal}/{at_least}: {persisted}")
            time.sleep(0.02)

    def rows(self, query):
        conn = sqlite3.connect(self.data_dir.joinpath("tasks.db").as_uri() + "?mode=ro", uri=True)
        try:
            return conn.execute(query).fetchall()
        finally:
            conn.close()

    def test_v01_parallel_ranges_stay_one_task_and_byte_identical(self):
        _, port = self.segmented_daemon()
        # The origin releases all four segment requests together: a serial
        # client breaks the barrier and the task can never complete.
        self.origin.barrier = threading.Barrier(4, timeout=5)
        st, sub = self.submit(port, "v01", "/big.bin")
        self.assertEqual(st, 200, sub)
        tid = sub["task"]["task_id"]
        self.assert_completed(port, sub, "v01", BIG)

        st, listing = self.api(port, "/api/list", {"interface_version": IFACE, "cred": CRED_A})
        self.assertEqual(st, 200)
        self.assertEqual([t["task_id"] for t in listing["tasks"]], [tid])

        self.assertEqual([r["path"] for r in self.requests("/big.bin", probe=True)], ["/big.bin"])
        served = self.segment_requests("/big.bin")
        bounds = sorted(int(r["range"].split("-")[0].removeprefix("bytes=")) for r in served)
        self.assertEqual(bounds, [0, SEG, 2 * SEG, 3 * SEG])
        for record in served:
            self.assertEqual(record["status"], 206)
            self.assertEqual(record["if_range"], '"big-v1"')
            self.assertEqual(record["bytes"], SEG)
        self.assertEqual(self.origin.seg_max_active, 4)
        self.assertEqual(sub["task"]["task_id"], tid)

    def finish_pair(self, port, tasks, names, prefix):
        for (st, sub), index in zip(tasks, range(len(tasks))):
            self.assertEqual(st, 200, sub)
            self.wait_state(port, CRED_A, sub["task"]["task_id"], {"completed"})
        for index, name in enumerate(names):
            req = f"{prefix}-{index}"
            self.assertEqual((self.allowed_a / f"{req}.bin").read_bytes(), self.origin.files[name][0])
        self.assertEqual([p.name for p in self.allowed_a.glob(".auto-get-*")], [])

    def test_v01_request_budget_caps_in_flight_segment_requests(self):
        names = ("/big.bin", "/alt.bin")
        _, port = self.segmented_daemon("--max-requests-global", "3", "--max-requests-origin", "8")
        self.origin.seg_delay = 0.25
        tasks = [self.submit(port, f"cap-{i}", name) for i, name in enumerate(names)]
        self.finish_pair(port, tasks, names, "cap")
        # Eight segments of two tasks contended for three global data requests.
        self.assertEqual(self.origin.seg_max_active, 3)
        self.assertEqual(sum(len(self.segment_requests(name)) for name in names), 8)

        # The per-origin cap bounds the same contention when the global cap is loose.
        self.stop_daemon(self.daemons[0][0])
        self.origin.log.clear()
        self.origin.seg_max_active = 0
        _, port = self.segmented_daemon("--max-requests-global", "16", "--max-requests-origin", "5")
        tasks = [self.submit(port, f"cap2-{i}", name) for i, name in enumerate(names)]
        self.finish_pair(port, tasks, names, "cap2")
        self.assertEqual(self.origin.seg_max_active, 5)
        self.assertEqual(sum(len(self.segment_requests(name)) for name in names), 8)

    def test_v02_pause_and_resume_each_segment_from_its_own_offset(self):
        _, port = self.segmented_daemon()
        self.origin.stall["/big.bin"] = {
            "seg": 1,
            "after": 320 * KIB,
            "reached": threading.Event(),
            "gate": threading.Event(),
        }
        st, sub = self.submit(port, "v02a", "/big.bin")
        self.assertEqual(st, 200, sub)
        tid = sub["task"]["task_id"]
        stall = self.origin.stall["/big.bin"]
        self.assertTrue(stall["reached"].wait(timeout=4))
        self.wait_segments(tid, {0: SEG, 2: SEG, 3: SEG}, at_least={1: 256 * KIB})

        st, paused = self.api(port, "/api/pause", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid})
        self.assertEqual(st, 200)
        self.assertEqual(paused["task"]["state"], "paused")
        self.assertEqual(paused["task"]["etag"], '"big-v1"')
        # Segment 1 had 256..320 KiB on the wire; only synced bytes are kept.
        partial = paused["task"]["bytes_written"] - 3 * SEG
        self.assertTrue(256 * KIB <= partial <= 320 * KIB, paused["task"]["bytes_written"])
        self.assertTrue(Path(paused["task"]["part_path"]).is_dir())
        persisted = [row[0] for row in self.rows(f"SELECT persisted FROM segments WHERE task_id = '{tid}' ORDER BY idx")]
        self.assertEqual(persisted, [SEG, partial, SEG, SEG])

        stall["gate"].set()
        before = len(self.origin.log)
        st, _ = self.api(port, "/api/resume", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid})
        self.assertEqual(st, 200)
        self.assert_completed(port, sub, "v02a", BIG)

        after = [r for r in self.origin.log[before:] if not r["probe"]]
        # The identity re-proof, then only segment 1 from its persisted offset.
        self.assertEqual([r["range"] for r in after], [f"bytes={SEG + partial}-{2 * SEG - 1}"])
        self.assertEqual(after[0]["if_range"], '"big-v1"')

    def test_v02_network_interruption_retries_only_the_broken_segment(self):
        _, port = self.segmented_daemon()
        self.origin.drop["/big.bin"] = {"seg": 2, "after": 320 * KIB, "remaining": 1}
        st, sub = self.submit(port, "v02b", "/big.bin")
        self.assertEqual(st, 200, sub)
        self.assert_completed(port, sub, "v02b", BIG)
        served = self.segment_requests("/big.bin")
        self.assertEqual(sorted((r["seg"], r["range"]) for r in served), [
            (0, f"bytes=0-{SEG - 1}"),
            (1, f"bytes={SEG}-{2 * SEG - 1}"),
            (2, f"bytes={2 * SEG}-{3 * SEG - 1}"),
            (2, f"bytes={2 * SEG + 320 * KIB}-{3 * SEG - 1}"),
            (3, f"bytes={3 * SEG}-{4 * SEG - 1}"),
        ])
        self.assertEqual(sum(1 for r in served if r.get("dropped")), 1)

    def test_v02_restart_reuses_completed_segments_and_trusts_only_checkpoints(self):
        proc, port = self.segmented_daemon()
        self.origin.stall["/big.bin"] = {
            "seg": 1,
            "after": 320 * KIB,
            "reached": threading.Event(),
            "gate": threading.Event(),
        }
        st, sub = self.submit(port, "v02c", "/big.bin")
        self.assertEqual(st, 200, sub)
        tid = sub["task"]["task_id"]
        stall = self.origin.stall["/big.bin"]
        self.assertTrue(stall["reached"].wait(timeout=4))
        self.wait_segments(tid, {0: SEG, 2: SEG, 3: SEG}, at_least={1: 256 * KIB})
        proc.kill()
        proc.wait(timeout=3)

        root = self.allowed_a / f".auto-get-{tid}"
        # Up to 320 KiB were sent; bytes still in flight when the process died are lost.
        on_disk = (root / "seg-1").stat().st_size
        persisted = [row[0] for row in self.rows(f"SELECT persisted FROM segments WHERE task_id = '{tid}' ORDER BY idx")]
        # The checkpoint is the last 256 KiB boundary crossing, recorded at chunk granularity.
        self.assertEqual(persisted[0], SEG)
        self.assertEqual(persisted[2:], [SEG, SEG])
        self.assertTrue(256 * KIB <= persisted[1] <= on_disk <= 320 * KIB, (persisted, on_disk))
        # An uncommitted tail on a finished segment and a lost file on another.
        (root / "seg-0").write_bytes((root / "seg-0").read_bytes() + b"\0" * 4096)
        (root / "seg-2").write_bytes(b"\0" * 1000)

        stall["gate"].set()
        self.origin.stall.clear()
        before = len(self.origin.log)
        _, port2 = self.segmented_daemon()
        self.assert_completed(port2, sub, "v02c", BIG)
        after = self.origin.log[before:]
        # The remote identity is re-proved with If-Range before any byte is reused.
        self.assertEqual([(r["range"], r["if_range"]) for r in after if r["probe"]], [("bytes=0-0", '"big-v1"')])
        served = sorted((r["seg"], r["range"]) for r in after if not r["probe"])
        self.assertEqual(served, [
            (1, f"bytes={SEG + persisted[1]}-{2 * SEG - 1}"),
            (2, f"bytes={2 * SEG}-{3 * SEG - 1}"),
        ])
        self.assertTrue(all(
            r["if_range"] == '"big-v1"' for r in after if not r["probe"]
        ))

    def test_v03_remote_mismatches_fall_back_to_one_connection_same_task(self):
        _, port = self.segmented_daemon()
        cases = [
            ("ignore_range", "/big.bin", BIG, True),
            ("bad206_start", "/big.bin", BIG, False),
            ("bad206_total", "/big.bin", BIG, False),
            ("always_416", "/big.bin", BIG, False),
            ("change_after_probe", "/big.bin", BIG_ALT, False),
            ("weak", "/big.bin", BIG, True),
        ]
        for index, (mode, name, expected, probed_as_plain) in enumerate(cases):
            with self.subTest(mode=mode):
                self.origin.modes[name] = mode
                before = len(self.origin.log)
                st, sub = self.submit(port, f"v03-{index}", name, request_id=f"v03-{mode}")
                self.assertEqual(st, 200, sub)
                tid = sub["task"]["task_id"]
                done = self.assert_completed(port, sub, f"v03-{index}", expected)
                log = self.origin.log[before:]
                probes = [r for r in log if r["probe"]]
                ranges = [r for r in log if not r["probe"] and r["range"]]
                plains = [r for r in log if not r["probe"] and r["range"] is None]
                # One probe starts the task; the fallback goes straight to one connection.
                self.assertEqual(len(probes), 1)
                fallbacks = self.rows(
                    f"SELECT COUNT(*) FROM receipts WHERE task_id = '{tid}' AND action = 'fallback'"
                )[0][0]
                if probed_as_plain:
                    self.assertEqual(ranges, [])
                    self.assertEqual(fallbacks, 0)
                else:
                    # The four segments start together; each one that answered
                    # badly was cut off, never appended past its range.
                    self.assertTrue(1 <= len(ranges) <= 4, ranges)
                    self.assertEqual(fallbacks, 1)
                    for record in ranges:
                        self.assertEqual(record["if_range"], '"big-v1"')
                        self.assertEqual(record.get("dropped", False), record["status"] != 416)
                        self.assertLess(record["bytes"], SEG, "a voided range ran to completion")
                self.assertEqual(len(plains), 1)
                self.assertEqual(plains[0]["status"], 200)
                self.assertGreater(done["version"], sub["task"]["version"])
                self.assertEqual(done["transfer_gen"], 0 if probed_as_plain else 1)
                self.origin.modes.clear()

    def test_v03b_fallback_stops_segments_already_streaming(self):
        _, port = self.segmented_daemon()
        # Segment 0 is held in the middle of a valid 206 body; segment 1 is
        # answered by a plain 200, which voids the whole generation.
        self.origin.stall["/big.bin"] = {
            "seg": 0, "after": 64 * KIB, "reached": threading.Event(),
            "gate": threading.Event(), "timeout": 8, "solo": True,
        }
        self.origin.seg_modes = {1: "ignore_range"}
        st, sub = self.submit(port, "v03b", "/big.bin")
        self.assertEqual(st, 200, sub)
        self.assert_completed(port, sub, "v03b", BIG)
        log = self.origin.log
        verdict = next(r for r in log if not r["probe"] and r["status"] == 200)
        plain = [r for r in log if not r["probe"] and r["range"] is None]
        self.assertEqual(len(plain), 1)
        self.assertLess(plain[0]["at"] - verdict["at"], 1.5, "fallback waited for the streaming segment")
        streamed = next(r for r in log if r.get("seg") == 0 and not r["probe"])
        # The origin was still holding segment 0 at 64 KiB when the fallback ran.
        self.assertLessEqual(streamed["bytes"], 96 * KIB)

    def test_v04_optional_checksum_gates_publication(self):
        _, port = self.segmented_daemon()
        good = [("crc32", crc32_of(BIG)), ("sha256", sha256_of(BIG))]
        for index, (algorithm, value) in enumerate(good):
            # Values are case-insensitive and normalized to lowercase.
            st, sub = self.submit(port, f"v04-ok-{index}", "/big.bin", {"algorithm": algorithm, "value": value.upper()})
            self.assertEqual(st, 200, sub)
            self.assert_completed(port, sub, f"v04-ok-{index}", BIG, {"algorithm": algorithm, "value": value})
        # The single connection path applies the same expectation.
        st, sub = self.submit(port, "v04-ok-single", "/small.bin", {"algorithm": "sha256", "value": sha256_of(SMALL)})
        self.assert_completed(port, sub, "v04-ok-single", SMALL, {"algorithm": "sha256", "value": sha256_of(SMALL)})

        wrong = [("/big.bin", "crc32", "0" * 8), ("/small.bin", "sha256", "0" * 64)]
        for name, algorithm, value in wrong:
            st, sub = self.submit(port, f"v04-bad-{algorithm}", name, {"algorithm": algorithm, "value": value})
            tid = sub["task"]["task_id"]
            failed = self.wait_state(port, CRED_A, tid, {"failed"})
            self.assertEqual(failed["error_code"], "checksum_mismatch")
            self.assertFalse((self.allowed_a / f"v04-bad-{algorithm}.bin").exists())
            self.assertEqual(list(self.allowed_a.glob(".auto-get-*")), [])
            # Retrying redoes the data instead of reusing an untrusted stage.
            before = len(self.origin.log)
            st, _ = self.api(port, "/api/retry", {"interface_version": IFACE, "cred": CRED_A, "task_id": tid})
            self.assertEqual(st, 200)
            again = self.wait_state(port, CRED_A, tid, {"failed"})
            self.assertEqual(again["error_code"], "checksum_mismatch")
            self.assertGreaterEqual(len(self.origin.log) - before, 2)
        # The same expectation follows a fallback to one connection.
        self.origin.modes["/big.bin"] = "ignore_range"
        st, sub = self.submit(port, "v04-bad-fallback", "/big.bin", {"algorithm": "crc32", "value": "0" * 8})
        failed = self.wait_state(port, CRED_A, sub["task"]["task_id"], {"failed"})
        self.assertEqual(failed["error_code"], "checksum_mismatch")

        # Malformed expectations are input errors and create no task.
        self.origin.modes.clear()
        for bad in (
            {"algorithm": "md5", "value": "0" * 32},
            {"algorithm": "crc32", "value": "0" * 7},
            {"algorithm": "crc32", "value": "z" * 8},
            {"algorithm": "sha256", "value": "0" * 64 + " "},
            {"algorithm": "sha256", "value": 5},
            "sha256:00",
            {"value": "0" * 8},
            ["crc32", "0" * 8],
            {"algorithm": " crc32 ", "value": "0" * 8},
        ):
            st, rejected = self.submit(port, f"v04-bad-shape-{abs(hash(str(bad))) % 1000}", "/small.bin", bad)
            self.assertEqual(st, 400, bad)
            self.assertEqual(rejected["error"], "invalid_request")

        # One idempotency key, one expectation.
        st, first = self.submit(port, "v04-key", "/small.bin", {"algorithm": "crc32", "value": crc32_of(SMALL)})
        self.assertEqual(st, 200)
        self.assertTrue(first["created"])
        st, same = self.submit(port, "v04-key", "/small.bin", {"algorithm": "crc32", "value": crc32_of(SMALL).upper()})
        self.assertEqual(st, 200)
        self.assertFalse(same["created"])
        for other in ({"algorithm": "sha256", "value": sha256_of(SMALL)}, None):
            st, conflict = self.submit(port, "v04-key", "/small.bin", other)
            self.assertEqual(st, 409, other)
            self.assertEqual(conflict["error"], "conflict")

        # Without an expectation the structure and length are still checked.
        # One connection: the body ends before its Content-Length.
        self.origin.modes["/small.bin"] = "truncated_200"
        st, sub = self.submit(port, "v04-truncated", "/small.bin")
        failed = self.wait_state(port, CRED_A, sub["task"]["task_id"], {"failed"})
        # A body shorter than its Content-Length is cut off by the HTTP layer.
        self.assertEqual(failed["error_code"], "transport")
        self.assertFalse((self.allowed_a / "v04-truncated.bin").exists())
        self.assertEqual([p.name for p in self.allowed_a.glob(".auto-get-*")], [])
        # Segments: every 206 ends early; the bounded retries run out and nothing publishes.
        self.origin.modes.clear()
        self.origin.modes["/mid.bin"] = "short_206"
        st, sub = self.submit(port, "v04-short", "/mid.bin")
        failed = self.wait_state(port, CRED_A, sub["task"]["task_id"], {"failed"}, timeout=6)
        self.assertEqual(failed["error_code"], "transport")
        self.assertFalse((self.allowed_a / "v04-short.bin").exists())
        served = self.segment_requests("/mid.bin")
        # Every segment is cut off on each attempt; one exhausting its retries
        # stops the others, so there are at most four attempts per segment.
        starts = {int(r["range"].split("-")[0].removeprefix("bytes=")) for r in served}
        self.assertEqual({s for s in starts if s % (64 * KIB) == 0}, {0, 64 * KIB, 128 * KIB, 192 * KIB})
        self.assertTrue(4 <= len(served) <= 16)
        self.assertTrue(all(r.get("dropped") for r in served))

    def test_v05_interrupted_publish_is_settled_by_evidence(self):

        def faulted_daemon(window):
            env = {**os.environ, "DOWNLOADS_FAULT_POINT": window}
            proc, port = self.start_daemon(extra_args=THRESH, env=env)
            self.daemons.pop()

            def stop_if_alive():
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=3)

            self.addCleanup(stop_if_alive)
            return proc, port

        # Window: link made and stage removed, completion record not written.
        proc, port = faulted_daemon("stage_removed")
        st, sub = self.submit(port, "v05-w1", "/small.bin")
        self.assertEqual(st, 200, sub)
        tid = sub["task"]["task_id"]
        self.assertEqual(proc.wait(timeout=5), 99)
        proc.stdout.close()
        proc.stderr.close()
        target = self.allowed_a / "v05-w1.bin"
        self.assertEqual(target.read_bytes(), SMALL)
        _, port = self.segmented_daemon()
        done = self.wait_state(port, CRED_A, tid, {"completed"})
        self.assertEqual(done["bytes_written"], len(SMALL))
        self.assertEqual(target.read_bytes(), SMALL)
        self.assertEqual(
            self.rows(f"SELECT action FROM receipts WHERE task_id = '{tid}' ORDER BY seq DESC LIMIT 1"),
            [("recover_published",)],
        )
        self.stop_daemon(self.daemons[-1][0])

        # Window: intent recorded, link not made -> the stage is linked again.
        proc, port = faulted_daemon("intent_recorded")
        st, sub = self.submit(port, "v05-w2", "/small.bin")
        tid = sub["task"]["task_id"]
        self.assertEqual(proc.wait(timeout=5), 99)
        proc.stdout.close()
        proc.stderr.close()
        target = self.allowed_a / "v05-w2.bin"
        self.assertFalse(target.exists())
        self.assertEqual(len(list(self.allowed_a.glob(".auto-get-*.part"))), 1)
        _, port = self.segmented_daemon()
        self.wait_state(port, CRED_A, tid, {"completed"})
        self.assertEqual(target.read_bytes(), SMALL)
        self.assertEqual([p.name for p in self.allowed_a.glob(".auto-get-*")], [])
        self.stop_daemon(self.daemons[-1][0])

        # Window with a same-length foreign file at the target: never ours.
        foreign = bytes(reversed(SMALL))
        proc, port = faulted_daemon("intent_recorded")
        st, sub = self.submit(port, "v05-w3", "/small.bin")
        tid = sub["task"]["task_id"]
        self.assertEqual(proc.wait(timeout=5), 99)
        proc.stdout.close()
        proc.stderr.close()
        target = self.allowed_a / "v05-w3.bin"
        target.write_bytes(foreign)
        _, port = self.segmented_daemon()
        failed = self.wait_state(port, CRED_A, tid, {"failed"})
        self.assertEqual(failed["error_code"], "destination_exists")
        self.assertEqual(target.read_bytes(), foreign)
        self.assertEqual([p.name for p in self.allowed_a.glob(".auto-get-*")], [])
        self.stop_daemon(self.daemons[-1][0])

        # A task that never published is not completed by a same-length file.
        proc, port = self.segmented_daemon()
        self.origin.stall["/big.bin"] = {
            "seg": 3,
            "after": 320 * KIB,
            "reached": threading.Event(),
            "gate": threading.Event(),
        }
        st, sub = self.submit(port, "v05-foreign", "/big.bin")
        tid = sub["task"]["task_id"]
        self.assertTrue(self.origin.stall["/big.bin"]["reached"].wait(timeout=4))
        self.wait_segments(sub["task"]["task_id"], {0: SEG, 1: SEG, 2: SEG}, at_least={3: 256 * KIB})
        proc.kill()
        proc.wait(timeout=3)
        target = self.allowed_a / "v05-foreign.bin"
        target.write_bytes(b"\0" * len(BIG))
        self.origin.stall.clear()
        _, port = self.segmented_daemon()
        failed = self.wait_state(port, CRED_A, tid, {"failed"}, timeout=6)
        self.assertEqual(failed["error_code"], "destination_exists")
        self.assertEqual(target.read_bytes(), b"\0" * len(BIG))
        self.assertEqual([p.name for p in self.allowed_a.glob(".auto-get-*")], [])

        # Two request ids, one destination: the second never overwrites.
        st, first = self.submit(port, "v05-clash-1", "/small.bin")
        target = self.allowed_a / "v05-clash-1.bin"
        st, second = self.api(port, "/api/submit", {
            "interface_version": IFACE, "cred": CRED_A, "request_id": "v05-clash-2",
            "url": f"{self.origin_url}/alt.bin", "target": str(target),
        })
        self.assertEqual(st, 200, second)
        # The clash arrives while its own staging still exists; it must not touch the target.
        clash = self.wait_state(port, CRED_A, second["task"]["task_id"], {"failed"})
        self.assertEqual(clash["error_code"], "destination_exists")
        self.assert_completed(port, first, "v05-clash-1", SMALL)
        self.assertEqual(target.read_bytes(), SMALL)

        # A late cancel never turns a published file back into a cancellation.
        st, late = self.api(port, "/api/cancel", {
            "interface_version": IFACE, "cred": CRED_A, "task_id": first["task"]["task_id"],
        })
        self.assertEqual(st, 200)
        self.assertEqual(late["task"]["state"], "completed")
        self.assertEqual(target.read_bytes(), SMALL)

CRED_SCAPE = "e" * 64
CRED_SCAPE_PEER = "f" * 64
CRLF = chr(13) + chr(10)
HANDOFF_OPS = ["handoff_prepare", "handoff_confirm", "handoff_get", "handoff_abandon"]


class HandoffTests(ServiceTestCase):
    """PLAN-007 V-02/V-03 on the service side: a browser handoff intent is
    invisible and transfers nothing until confirmed, then yields exactly one
    task owned by the confirming principal, across replays and restarts."""

    def setUp(self):
        super().setUp()
        policy = json.loads(self.policy_path.read_text(encoding="utf-8"))
        for entry in policy["entries"]:
            if entry["cred"] == CRED_A:
                entry["operations"] += HANDOFF_OPS
            # The center holds every handoff operation globally; intents still stay private.
            if entry["cred"] == CRED_DESKTOP:
                entry["operations"] += HANDOFF_OPS
                entry["global_operations"] = entry["global_operations"] + HANDOFF_OPS
        policy["entries"] += [
            {
                "cred": CRED_SCAPE,
                "principal": "auto-scape",
                "source_app_id": "autoscape",
                # `submit` too, so a plain task can take a handoff key first.
                "operations": HANDOFF_OPS + ["submit", "get", "list", "receipt"],
                "dir_scopes": [str(self.allowed_a)],
            },
            {
                # A second browser principal: own handoffs only.
                "cred": CRED_SCAPE_PEER,
                "principal": "auto-scape-peer",
                "source_app_id": "autoscape",
                "operations": HANDOFF_OPS,
                "dir_scopes": [str(self.allowed_b)],
            },
        ]
        self.policy_path.write_text(json.dumps(policy), encoding="utf-8")

    def handoff(self, port, op, cred=CRED_SCAPE, **fields):
        return self.api(port, f"/api/handoff/{op}", {"interface_version": IFACE, "cred": cred, **fields})

    def prepare(self, port, handoff_id, name="handoff.bin", url=None, cred=CRED_SCAPE):
        return self.handoff(
            port,
            "prepare",
            cred=cred,
            handoff_id=handoff_id,
            url=url or f"{self.origin_url}/fast.bin",
            target=str(self.allowed_a / name),
            known_size=len(BODY),
        )

    def test_handoff_health_capability_is_additive(self):
        _, port = self.start_daemon()
        _, health = self.api(port, "/api/health", method="GET")
        self.assertEqual(health["capabilities"]["checksum_algorithms"], ["crc32", "sha256"])
        self.assertEqual(
            health["capabilities"]["handoff"],
            {"protocol": "autoscape.handoff/1", "prepare_ttl_ms": 600_000},
        )

    def test_handoff_prepare_is_invisible_and_confirm_creates_one_task(self):
        # V-02: prepare early, confirm concurrently; zero transfer before the
        # confirm and exactly one task after it.
        _, port = self.start_daemon()
        st, prep = self.prepare(port, "h-1")
        self.assertEqual(st, 200, prep)
        self.assertTrue(prep["created"])
        view = prep["handoff"]
        self.assertEqual(view["protocol"], "autoscape.handoff/1")
        self.assertEqual(view["state"], "prepared")
        self.assertIsNone(view["task_id"])
        self.assertNotIn("task", view)
        self.assertEqual(view["known_size"], len(BODY))
        self.assertGreater(view["expires_at_ms"], int(time.time() * 1000) + 500_000)

        time.sleep(0.3)
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE}
        )
        self.assertEqual(listing["tasks"], [])
        st, sources = self.api(
            port, "/api/sources", {"interface_version": IFACE, "cred": CRED_DESKTOP, "scope": "global"}
        )
        self.assertEqual(sources["sources"], [])
        with self.origin.lock:
            self.assertEqual(self.origin.requests, [])

        st, replay = self.prepare(port, "h-1")
        self.assertEqual(st, 200, replay)
        self.assertFalse(replay["created"])
        self.assertEqual(replay["handoff"]["state"], "prepared")

        results = []
        threads = [
            threading.Thread(
                target=lambda r=results: r.append(self.handoff(port, "confirm", handoff_id="h-1"))
            )
            for _ in range(6)
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=5)
        self.assertEqual(len(results), 6)
        for st, body in results:
            self.assertEqual(st, 200, body)
            self.assertEqual(body["handoff"]["state"], "confirmed")
        task_ids = {body["handoff"]["task_id"] for _, body in results}
        self.assertEqual(len(task_ids), 1, results)
        self.assertEqual(sum(1 for _, body in results if body["created"]), 1)
        task_id = task_ids.pop()

        task = self.wait_state(port, CRED_SCAPE, task_id, {"completed"})
        self.assertEqual(task["source_app_id"], "autoscape")
        self.assertEqual(task["request_id"], "handoff:h-1")
        self.assertEqual((self.allowed_a / "handoff.bin").read_bytes(), BODY)
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE}
        )
        self.assertEqual([t["task_id"] for t in listing["tasks"]], [task_id])
        st, receipt = self.api(
            port,
            "/api/receipt",
            {"interface_version": IFACE, "cred": CRED_SCAPE, "task_id": task_id},
        )
        self.assertEqual(st, 200, receipt)
        self.assertEqual(receipt["receipt"]["task_id"], task_id)

        # The global window shows the same task under the AutoScape source.
        st, global_listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_DESKTOP, "scope": "global"}
        )
        self.assertEqual([t["task_id"] for t in global_listing["tasks"]], [task_id])

        # A second explicit click is a second intent, even for the same URL.
        st, second = self.prepare(port, "h-2", name="handoff-2.bin")
        self.assertEqual(st, 200, second)
        st, second = self.handoff(port, "confirm", handoff_id="h-2")
        self.assertNotEqual(second["handoff"]["task_id"], task_id)
        self.wait_state(port, CRED_SCAPE, second["handoff"]["task_id"], {"completed"})

    def test_handoff_named_rejections(self):
        # V-02: same key with different parameters, other principals, unknown
        # ids, and intents that were abandoned are each refused by name.
        _, port = self.start_daemon()
        st, _ = self.prepare(port, "h-1")
        self.assertEqual(st, 200)
        st, body = self.prepare(port, "h-1", url=f"{self.origin_url}/other.bin")
        self.assertEqual((st, body["error"]), (409, "handoff_conflict"))
        st, body = self.prepare(port, "h-outside", name="../outside/escape.bin")
        self.assertEqual(st, 403)
        st, body = self.prepare(port, "")
        self.assertEqual(st, 400)
        st, body = self.prepare(port, "padded ")
        self.assertEqual(st, 400)
        st, body = self.prepare(port, "h-bad", url="ftp://example.invalid/x.bin")
        self.assertEqual(st, 400)

        # A caller without the handoff operations is refused before any lookup.
        st, body = self.prepare(port, "h-b", cred=CRED_B)
        self.assertEqual((st, body["error"]), (403, "permission_denied"))
        st, body = self.handoff(port, "confirm", cred=CRED_B, handoff_id="h-1")
        self.assertEqual((st, body["error"]), (403, "permission_denied"))

        # Another browser principal, and the center despite its global handoff
        # operations, cannot see the intent: global rights never reach an intent.
        for cred in (CRED_SCAPE_PEER, CRED_DESKTOP):
            for op in ("get", "confirm", "abandon"):
                st, body = self.handoff(port, op, cred=cred, handoff_id="h-1")
                self.assertEqual((st, body["error"]), (404, "handoff_not_found"), (op, body))
        # The center can prepare its own intent under the same id: a separate record.
        st, own = self.handoff(
            port, "prepare", cred=CRED_DESKTOP, handoff_id="h-1",
            url=f"{self.origin_url}/fast.bin", target=str(self.allowed_desktop / "center.bin"),
        )
        self.assertEqual(st, 200, own)
        self.assertTrue(own["created"])
        for op in ("get", "confirm", "abandon"):
            st, body = self.handoff(port, op, handoff_id="never-prepared")
            self.assertEqual((st, body["error"]), (404, "handoff_not_found"))

        st, body = self.handoff(port, "abandon", handoff_id="h-1")
        self.assertEqual(st, 200, body)
        self.assertEqual(
            (body["handoff"]["state"], body["handoff"]["abandon_reason"]), ("abandoned", "caller")
        )
        st, body = self.handoff(port, "confirm", handoff_id="h-1")
        self.assertEqual((st, body["error"]), (409, "handoff_abandoned"))
        st, body = self.handoff(port, "abandon", handoff_id="h-1")
        self.assertEqual(st, 200, body)
        st, body = self.handoff(port, "get", handoff_id="h-1")
        self.assertEqual(body["handoff"]["state"], "abandoned")

        # Once confirmed the intent ends through its task, not through abandon.
        self.prepare(port, "h-2")
        st, body = self.handoff(port, "confirm", handoff_id="h-2")
        self.assertEqual(st, 200, body)
        st, body = self.handoff(port, "abandon", handoff_id="h-2")
        self.assertEqual((st, body["error"]), (409, "handoff_confirmed"))

    def test_handoff_expired_intent_refuses_late_confirm(self):
        _, port = self.start_daemon(extra_args=("--handoff-ttl-ms", "400"))
        _, health = self.api(port, "/api/health", method="GET")
        # The advertised window is the one in force.
        self.assertEqual(health["capabilities"]["handoff"]["prepare_ttl_ms"], 400)
        st, ontime = self.prepare(port, "h-ontime")
        self.assertEqual(st, 200, ontime)
        self.assertLess(
            ontime["handoff"]["expires_at_ms"] - int(time.time() * 1000), 400
        )
        st, body = self.handoff(port, "confirm", handoff_id="h-ontime")
        self.assertEqual(st, 200, body)
        self.prepare(port, "h-late")
        time.sleep(0.6)
        st, body = self.handoff(port, "confirm", handoff_id="h-late")
        self.assertEqual((st, body["error"]), (409, "handoff_expired"))
        st, body = self.handoff(port, "get", handoff_id="h-late")
        self.assertEqual(
            (body["handoff"]["state"], body["handoff"]["abandon_reason"]), ("abandoned", "expired")
        )
        self.assertIsNone(body["handoff"]["expires_at_ms"])
        # A replayed prepare after expiry reports the closure instead of reopening.
        st, body = self.prepare(port, "h-late")
        self.assertEqual(st, 200, body)
        self.assertFalse(body["created"])
        self.assertEqual(body["handoff"]["state"], "abandoned")
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE}
        )
        self.assertEqual([t["request_id"] for t in listing["tasks"]], ["handoff:h-ontime"])

    def fire_and_forget(self, port, path, body):
        """Send a request and close without reading: the reply is lost.

        The host cannot know whether the service acted on it, which is the
        state the caller must recover from."""
        payload = json.dumps(body).encode("utf-8")
        request = (
            f"POST {path} HTTP/1.1{CRLF}Host: 127.0.0.1{CRLF}Content-Type: application/json{CRLF}"
            f"Content-Length: {len(payload)}{CRLF}Connection: close{CRLF}{CRLF}"
        ).encode("ascii") + payload
        with socket.create_connection(("127.0.0.1", port), timeout=4) as sock:
            sock.sendall(request)
            # Give the service time to act before the socket goes away unread.
            time.sleep(0.2)

    def test_handoff_survives_restart_and_lost_responses(self):
        # V-03: the prepare reply is lost and the service restarts before the
        # host can ask; the confirm reply is lost and the service restarts
        # again. At every stop the service knows the single owner and the
        # origin never sees a second task.
        proc, port = self.start_daemon()
        self.fire_and_forget(
            port,
            "/api/handoff/prepare",
            {
                "interface_version": IFACE,
                "cred": CRED_SCAPE,
                "handoff_id": "h-restart",
                "url": f"{self.origin_url}/fast.bin",
                "target": str(self.allowed_a / "handoff.bin"),
            },
        )
        self.stop_daemon(proc)
        proc, port = self.start_daemon()
        # Whether the first prepare landed is unknown; the same request is safe either way.
        st, body = self.prepare(port, "h-restart")
        self.assertEqual(st, 200, body)
        self.assertIn(body["created"], (True, False))
        self.assertEqual(body["handoff"]["state"], "prepared")
        st, body = self.handoff(port, "get", handoff_id="h-restart")
        self.assertEqual(st, 200, body)
        self.assertEqual(body["handoff"]["state"], "prepared")
        with self.origin.lock:
            self.assertEqual(self.origin.requests, [])

        # The client fires the confirm and keeps no reply.
        self.fire_and_forget(
            port,
            "/api/handoff/confirm",
            {"interface_version": IFACE, "cred": CRED_SCAPE, "handoff_id": "h-restart"},
        )
        time.sleep(0.05)
        self.stop_daemon(proc)
        proc, port = self.start_daemon()
        st, body = self.handoff(port, "get", handoff_id="h-restart")
        self.assertEqual(st, 200, body)
        # Whether the fired confirm landed is unknown; a replay settles it to one task.
        self.assertIn(body["handoff"]["state"], ("prepared", "confirmed"))
        st, replay = self.handoff(port, "confirm", handoff_id="h-restart")
        self.assertEqual(st, 200, replay)
        task_id = replay["handoff"]["task_id"]
        if body["handoff"]["state"] == "confirmed":
            self.assertEqual(body["handoff"]["task_id"], task_id)
            self.assertFalse(replay["created"])
        else:
            self.assertTrue(replay["created"])
        st, again = self.handoff(port, "confirm", handoff_id="h-restart")
        self.assertEqual((again["created"], again["handoff"]["task_id"]), (False, task_id))

        task = self.wait_state(port, CRED_SCAPE, task_id, {"completed"})
        self.assertEqual((self.allowed_a / "handoff.bin").read_bytes(), BODY)
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE}
        )
        self.assertEqual([t["task_id"] for t in listing["tasks"]], [task_id])

        # A lost confirm reply needs no restart: get answers, confirm replays.
        self.prepare(port, "h-lost")
        self.handoff(port, "confirm", handoff_id="h-lost")
        st, body = self.handoff(port, "get", handoff_id="h-lost")
        self.assertEqual(body["handoff"]["state"], "confirmed")
        st, replay = self.handoff(port, "confirm", handoff_id="h-lost")
        self.assertFalse(replay["created"])
        self.assertEqual(replay["handoff"]["task_id"], body["handoff"]["task_id"])

    def test_handoff_confirm_refuses_a_taken_task_key_by_name(self):
        # A plain submit may already use the key `handoff:<id>`: confirm must
        # refuse by name, keep the intent unconfirmed and never create a task.
        _, port = self.start_daemon()
        key = "h-taken"
        st, _ = self.prepare(port, key, name="taken.bin")
        self.assertEqual(st, 200)
        target = str(self.allowed_a / "plain.bin")
        st, plain = self.api(
            port,
            "/api/submit",
            {"interface_version": IFACE, "cred": CRED_SCAPE, "request_id": f"handoff:{key}",
             "url": f"{self.origin_url}/fast.bin", "target": target},
        )
        self.assertEqual(st, 200, plain)
        plain_id = plain["task"]["task_id"]
        for _ in range(2):
            st, body = self.handoff(port, "confirm", handoff_id=key)
            self.assertEqual((st, body["error"]), (409, "handoff_key_taken"), body)
        st, view = self.handoff(port, "get", handoff_id=key)
        self.assertEqual(view["handoff"]["state"], "prepared")
        self.assertIsNone(view["handoff"]["task_id"])
        st, listing = self.api(port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE})
        self.assertEqual([t["task_id"] for t in listing["tasks"]], [plain_id])
        # The intent is still closable.
        st, body = self.handoff(port, "abandon", handoff_id=key)
        self.assertEqual(st, 200, body)

    def test_handoff_confirm_honours_a_narrowed_scope(self):
        # dir_scopes are read on every request: a target that was allowed at
        # prepare but is outside the scopes at confirm is refused, and nothing
        # is created.
        _, port = self.start_daemon()
        st, _ = self.prepare(port, "h-scope", name="scope.bin")
        self.assertEqual(st, 200)
        policy = json.loads(self.policy_path.read_text(encoding="utf-8"))
        narrowed = self.root / "narrowed"
        narrowed.mkdir()
        for entry in policy["entries"]:
            if entry["cred"] == CRED_SCAPE:
                entry["dir_scopes"] = [str(narrowed)]
        self.policy_path.write_text(json.dumps(policy), encoding="utf-8")
        st, body = self.handoff(port, "confirm", handoff_id="h-scope")
        self.assertEqual((st, body["error"]), (403, "permission_denied"), body)
        st, view = self.handoff(port, "get", handoff_id="h-scope")
        self.assertEqual(view["handoff"]["state"], "prepared")
        st, listing = self.api(port, "/api/list", {"interface_version": IFACE, "cred": CRED_SCAPE})
        self.assertEqual(listing["tasks"], [])


if __name__ == "__main__":
    unittest.main()
