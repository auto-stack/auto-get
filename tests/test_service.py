import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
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
IFACE = "downloads.fpack/1"


class OriginHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        self.close_connection = True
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

        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("ETag", '"fast"')
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(BODY)
        self.wfile.flush()


class ServiceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data_dir = self.root / "data"
        self.allowed_a = self.root / "allowed_a"
        self.allowed_b = self.root / "allowed_b"
        self.outside = self.root / "outside"
        for d in (self.data_dir, self.allowed_a, self.allowed_b, self.outside):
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
                    ]
                }
            ),
            encoding="utf-8",
        )

        self.origin = self.start_origin()
        self.origin_url = f"http://127.0.0.1:{self.origin.server_port}"

    def start_origin(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
        server.lock = threading.Lock()
        server.requests = []
        server.active_count = 0
        server.max_active = 0
        server.slow_started = threading.Semaphore(0)
        server.slow_gate = threading.Event()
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

    def start_daemon(self, max_global=4, max_per_origin=2):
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
                "--port-file",
                str(port_file),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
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

        self.addCleanup(stop_proc)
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

    def test_health_version_gate_idempotency_and_policy_auth(self):
        _, port = self.start_daemon()
        st, health = self.api(port, "/api/health", method="GET")
        self.assertEqual(st, 200)
        self.assertEqual(health, {"status": "ok", "interface": IFACE})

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


if __name__ == "__main__":
    unittest.main()
