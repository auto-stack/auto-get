"""Run against a prepared service, pinned FFmpeg tools and synthetic HLS fixtures."""
from contextlib import closing
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from urllib.parse import urlsplit

SERVICE = Path(os.environ.get("HLS_SERVICE", "target/debug/downloads-service.exe")).resolve()
TOOLS = Path(os.environ.get("HLS_TOOLS", "target/debug/engine/hls")).resolve()
FIXTURE = Path(os.environ.get("HLS_FIXTURE", "target/hls-fixture")).resolve()
CRED = "a" * 64
OTHER = "b" * 64
OPS = ["submit", "get", "list", "sources", "pause", "resume", "cancel", "retry", "receipt"]
FFMPEG = TOOLS / ("ffmpeg.exe" if os.name == "nt" else "ffmpeg")


def wait_for(check, timeout=4):
    start = time.monotonic()
    while time.monotonic() < start + timeout:
        result = check()
        if result:
            return result
        time.sleep(0.02)
    raise AssertionError("condition timed out")


def post(port, endpoint, data, credential=CRED):
    body = json.dumps({"interface_version": "downloads.fpack/1", "cred": credential, **data})
    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=3)) as connection:
        connection.request("POST", endpoint, body, {"Content-Type": "application/json"})
        response = connection.getresponse()
        return response.status, json.loads(response.read())


class Origin(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        srv = self.server
        if path == "/redirect.m3u8":
            self.send_response(302)
            self.send_header("Location", "http://169.254.169.254/manifest")
            self.end_headers()
            return
        extra = srv.responses.get(path)
        file = FIXTURE / path.lstrip("/")
        if extra is None and not file.is_file():
            self.send_error(404)
            return
        data = extra if extra is not None else file.read_bytes()
        payload = not path.endswith(".m3u8")
        etag = '"' + hashlib.sha256(data).hexdigest() + '"'
        if path in srv.weak_etags:
            etag = "W/" + etag
        validator = self.headers.get("If-None-Match")
        authority = self.headers.get("Host")
        with srv.lock:
            srv.requests.append((path, validator))
            if payload:
                srv.active += 1
                srv.biggest = max(srv.biggest, srv.active)
                srv.per_origin[authority] = srv.per_origin.get(authority, 0) + 1
                srv.peak_per_origin[authority] = max(srv.peak_per_origin.get(authority, 0), srv.per_origin[authority])
                if srv.active >= 2:
                    srv.overlap.set()
        try:
            gate = srv.gates.get(path)
            if gate is not None:
                gate.wait(3)
            elif payload:
                if srv.force_overlap:
                    srv.overlap.wait(0.8)
                time.sleep(0.045)
            if validator == etag:
                self.send_response(304)
                self.send_header("ETag", etag)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("ETag", etag)
            self.end_headers()
            self.wfile.write(data)
        except (ConnectionResetError, ConnectionAbortedError, BrokenPipeError):
            pass
        finally:
            if payload:
                with srv.lock:
                    srv.active -= 1
                    srv.per_origin[authority] -= 1


class HlsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for path in (SERVICE, FFMPEG, FIXTURE / "master.m3u8", FIXTURE / "ts/index.m3u8"):
            if not path.is_file():
                raise RuntimeError(f"missing prebuilt prerequisite: {path}")

    def setUp(self):
        self.started = time.monotonic()
        if getattr(self, "report_time", True):
            self.addCleanup(lambda: print(f"CASE {self._testMethodName} {time.monotonic()-self.started:.3f}s", flush=True))
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.out = self.root / "out"
        self.out.mkdir()
        self.policy = self.root / "policy.json"
        self.policy.write_text(json.dumps({"entries": [
            {"cred": credential, "principal": name, "source_app_id": name,
             "operations": OPS, "global_operations": OPS if name == "auto-get" else [],
             "dir_scopes": [str(self.out)]}
            for name, credential in [("auto-get", CRED), ("other", OTHER)]
        ]}), encoding="utf-8")
        self.origin = ThreadingHTTPServer(("127.0.0.1", 0), Origin)
        self.origin.responses = {}
        self.origin.weak_etags = set()
        self.origin.gates = {}
        self.origin.requests = []
        self.origin.active = self.origin.biggest = 0
        self.origin.per_origin = {}
        self.origin.peak_per_origin = {}
        self.origin.force_overlap = False
        self.origin.overlap = threading.Event()
        self.origin.lock = threading.Lock()
        self.origin_thread = threading.Thread(target=self.origin.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        self.origin_thread.start()
        self.origin_alive = True
        self.addCleanup(self.stop_origin)
        self.proc = None
        self.addCleanup(self.stop_service)

    def stop_origin(self):
        if self.origin_alive:
            for gate in self.origin.gates.values():
                gate.set()
            self.origin.shutdown()
            self.origin.server_close()
            self.origin_thread.join(timeout=1)
            self.origin_alive = False

    def start_service(self, *, fixture=True, tools=True, env=None, limits=()):
        command = [str(SERVICE), "--data-dir", str(self.root / "data"), "--policy", str(self.policy), *limits]
        command.extend(["--hls-tools-dir", str(TOOLS if tools else self.root / "missing-media-tools")])
        if fixture:
            command.append("--hls-fixture-loopback")
        self.proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
        line = self.proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING "), line)
        self.port = int(line.rsplit(":", 1)[1])

    def stop_service(self):
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.kill()
            self.proc.wait(timeout=3)
            self.proc.stdout.close()
            self.proc.stderr.close()
            self.proc = None

    def url(self, path):
        return f"http://127.0.0.1:{self.origin.server_port}{path}"

    def api(self, endpoint, **data):
        status, result = post(self.port, f"/api/{endpoint}", data)
        self.assertEqual(200, status, result)
        return result

    def preview(self, path):
        url = self.url(path)
        return url, self.api("hls/preview", url=url)["preview"]

    def submit(self, url, preview, selection=1, name="video.mp4"):
        return self.api("hls/confirm", url=url, revision=preview["revision"],
                        request_id=preview["request_id"], target=str(self.out / name), selection=selection)

    def task_state(self, task_id, target):
        def check():
            task = self.api("get", task_id=task_id)["task"]
            if task["state"] == target:
                return task
            self.assertNotIn(task["state"], ("completed", "failed", "canceled"), task)
            return None
        return wait_for(check)

    def verify_playable(self, path):
        subprocess.run([str(FFMPEG), "-v", "error", "-xerror", "-nostdin",
                        "-protocol_whitelist", "file", "-i", str(path),
                        "-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"],
                       check=True, timeout=2, capture_output=True)

    def test_selected_tracks_and_existing_target(self):
        self.start_service(limits=("--max-requests-global", "3", "--max-requests-origin", "2"))
        url, preview = self.preview("/master.m3u8?secret=sentinel")
        self.assertTrue(preview["choices"][0]["default"])
        self.assertEqual("en", preview["choices"][0]["audio_language"])
        self.assertTrue(all(path.endswith(".m3u8") for path, _ in self.origin.requests))
        task = self.submit(url, preview)["task"]
        self.assertNotIn("sentinel", task["source_ref"])
        self.assertFalse(self.submit(url, preview)["created"])
        status, _ = post(self.port, "/api/hls/get", {"task_id": task["task_id"]}, OTHER)
        self.assertEqual(403, status)
        self.task_state(task["task_id"], "completed")
        self.assertEqual(2, self.origin.biggest)
        result = self.out / "video.mp4"
        self.verify_playable(result)
        published = result.read_bytes()
        url, preview = self.preview("/master.m3u8")
        collision = self.submit(url, preview)["task"]
        self.assertEqual("destination_exists", self.task_state(collision["task_id"], "failed")["error_code"])
        self.assertEqual(published, result.read_bytes())

    def test_rejects_open_encrypted_and_forbidden_redirect(self):
        self.start_service()
        base = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n"
        self.origin.responses["/live.m3u8"] = base
        self.origin.responses["/encrypted.m3u8"] = base.replace(b"#EXTINF:", b'#EXT-X-KEY:METHOD=AES-128,URI="key"\n#EXTINF:') + b"#EXT-X-ENDLIST\n"
        self.origin.responses["/range.m3u8"] = base.replace(b"a.ts", b"#EXT-X-BYTERANGE:20@0\na.ts") + b"#EXT-X-ENDLIST\n"
        self.origin.responses["/oversize.m3u8"] = b"#EXTM3U\n" + bytes(1024 * 1024)
        self.origin.responses["/unsupported.m3u8"] = b'#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS="hvc1.1,ac-3"\nunwanted.m3u8\n'
        for path, expected in [
            ("/unsupported.m3u8", "hls_unsupported"),
            ("/oversize.m3u8", "hls_limit"),
            ("/live.m3u8", "hls_live"), ("/encrypted.m3u8", "hls_encrypted"),
            ("/range.m3u8", "hls_unsupported"), ("/redirect.m3u8", "hls_network_policy"),
        ]:
            status, value = post(self.port, "/api/hls/preview", {"url": self.url(path)})
            self.assertNotEqual(200, status)
            self.assertEqual(expected, value["error"])
        self.assertFalse(list(self.out.iterdir()))
        self.assertTrue(all(path.endswith(".m3u8") for path, _ in self.origin.requests))

    def test_parallelism_across_two_origins_obeys_both_budgets(self):
        self.start_service(limits=("--max-requests-global", "2", "--max-requests-origin", "1"))
        self.origin.force_overlap = True
        source = (FIXTURE / "ts/index.m3u8").read_text(encoding="utf-8")
        alternate = f"http://localhost:{self.origin.server_port}/ts/index1.ts"
        self.origin.responses["/ts/index.m3u8"] = source.replace("index1.ts", alternate).encode()
        url, preview = self.preview("/ts/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        self.task_state(task_id, "completed")
        self.assertEqual(2, self.origin.biggest)
        self.assertEqual({f"localhost:{self.origin.server_port}": 1,
                          f"127.0.0.1:{self.origin.server_port}": 1}, self.origin.peak_per_origin)

    def test_pause_restart_and_reuse_ts(self):
        self.start_service()
        stalled = "/ts/index2.ts"
        gate = threading.Event()
        self.origin.gates[stalled] = gate
        url, preview = self.preview("/ts/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        wait_for(lambda: self.api("hls/get", task_id=task_id)["progress"]["completed_parts"] >= 1)
        stopped = self.api("pause", task_id=task_id)["task"]
        self.assertEqual("paused", stopped["state"])
        self.stop_service()
        self.start_service()
        gate.set()
        with self.origin.lock:
            before = len(self.origin.requests)
        self.api("resume", task_id=task_id)
        self.task_state(task_id, "completed")
        requests = self.origin.requests[before:]
        self.assertTrue(any(validator for path, validator in requests if path.endswith(".ts")), requests)
        for path, validator in requests:
            if validator is not None:
                self.assertNotIn((path, None), requests)
        self.stop_origin()
        self.verify_playable(self.out / "video.mp4")

    def test_corrupt_checkpoint_refetches_only_affected_fragment(self):
        self.start_service()
        gate = threading.Event()
        self.origin.gates["/ts/index2.ts"] = gate
        url, preview = self.preview("/ts/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        wait_for(lambda: self.api("hls/get", task_id=task_id)["progress"]["completed_parts"] == 2)
        self.api("pause", task_id=task_id)
        corrupt = self.out / f".auto-get-{task_id}" / "part-0.ts"
        data = corrupt.read_bytes()
        corrupt.write_bytes(bytes([data[0] ^ 0xff]) + data[1:])
        gate.set()
        with self.origin.lock:
            before = len(self.origin.requests)
        self.api("resume", task_id=task_id)
        self.task_state(task_id, "completed")
        resumed = self.origin.requests[before:]
        self.assertIn(("/ts/index0.ts", None), resumed)
        self.assertNotIn(("/ts/index1.ts", None), resumed)
        self.verify_playable(self.out / "video.mp4")

    def test_weak_validator_forces_fresh_fragments(self):
        self.start_service()
        gate = threading.Event()
        weak = "/ts/index0.ts"
        self.origin.gates["/ts/index2.ts"] = gate
        self.origin.weak_etags.add(weak)
        url, preview = self.preview("/ts/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        wait_for(lambda: self.api("hls/get", task_id=task_id)["progress"]["completed_parts"] == 2)
        self.api("pause", task_id=task_id)
        gate.set()
        with self.origin.lock:
            before = len(self.origin.requests)
        self.api("resume", task_id=task_id)
        self.task_state(task_id, "completed")
        self.assertEqual([(weak, None)], [
            request for request in self.origin.requests[before:] if request[0] == weak
        ])
        self.assertIn(("/ts/index1.ts", None), self.origin.requests[before:])

    def test_new_init_map_requires_new_selection(self):
        self.start_service()
        gate = threading.Event()
        self.origin.gates["/fmp4/index2.m4s"] = gate
        url, preview = self.preview("/fmp4/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        wait_for(lambda: self.api("hls/get", task_id=task_id)["progress"]["completed_parts"] >= 1)
        self.api("pause", task_id=task_id)
        original = (FIXTURE / "fmp4/index.m3u8").read_bytes()
        self.origin.responses["/fmp4/index.m3u8"] = original.replace(b'URI="init.mp4"', b'URI="different-init.mp4"')
        self.api("resume", task_id=task_id)
        failed = self.task_state(task_id, "failed")
        self.assertEqual("hls_source_changed", failed["error_code"])
        self.assertEqual(0, failed["bytes_written"])
        self.assertFalse(list(self.out.iterdir()))

    def test_without_media_tools_plain_service_stays_available(self):
        self.start_service(tools=False)
        status, reply = post(self.port, "/api/hls/preview", {"url": self.url("/master.m3u8")})
        self.assertEqual(409, status)
        self.assertEqual("hls_engine_unavailable", reply["error"])
        self.assertEqual([], self.api("list")["tasks"])
        self.assertEqual([], self.origin.requests)

    def test_changed_remote_fragment_restarts_generation(self):
        self.start_service()
        gated = "/ts/index2.ts"
        changed = "/ts/index0.ts"
        gate = threading.Event()
        self.origin.gates[gated] = gate
        url, preview = self.preview("/ts/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        wait_for(lambda: self.api("hls/get", task_id=task_id)["progress"]["completed_parts"] == 2)
        self.api("pause", task_id=task_id)
        original = (FIXTURE / changed.lstrip("/")).read_bytes()
        # A legal MPEG-TS null packet changes the validator and bytes while
        # retaining the same media timeline and valid playback.
        self.origin.responses[changed] = original + bytes.fromhex("471fff10") + bytes([255] * 184)
        gate.set()
        with self.origin.lock:
            before = len(self.origin.requests)
        self.api("resume", task_id=task_id)
        self.task_state(task_id, "completed")
        resumed = self.origin.requests[before:]
        for path in (changed, "/ts/index1.ts"):
            self.assertIn((path, None), resumed)
            self.assertTrue(any(resource == path and etag for resource, etag in resumed), resumed)
        self.verify_playable(self.out / "video.mp4")

    def test_publish_crash_recovers_same_file(self):
        self.start_service(env={**os.environ, "DOWNLOADS_FAULT_POINT": "linked"})
        url, preview = self.preview("/fmp4/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        self.assertEqual(99, self.proc.wait(timeout=4))
        self.stop_service()
        result = self.out / "video.mp4"
        initial = result.read_bytes()
        self.stop_origin()
        self.start_service()
        self.task_state(task_id, "completed")
        self.assertEqual(result.read_bytes(), initial)
        self.assertEqual([result], list(self.out.iterdir()))
        self.verify_playable(result)

    def test_broken_fragment_never_publishes(self):
        self.start_service()
        url, preview = self.preview("/fmp4/index.m3u8")
        self.origin.responses["/fmp4/index1.m4s"] = bytes(1024)
        task_id = self.submit(url, preview)["task"]["task_id"]
        result = self.task_state(task_id, "failed")
        self.assertIn(result["error_code"], ("hls_mux", "hls_verify"))
        self.assertFalse((self.out / "video.mp4").exists())
        self.assertEqual("canceled", self.api("cancel", task_id=task_id)["task"]["state"])
        self.assertFalse(list(self.out.iterdir()))

    def test_fmp4_verified_offline(self):
        self.start_service()
        url, preview = self.preview("/fmp4/index.m3u8")
        task_id = self.submit(url, preview)["task"]["task_id"]
        self.task_state(task_id, "completed")
        self.assertEqual(4, self.api("hls/get", task_id=task_id)["progress"]["completed_parts"])
        self.stop_origin()
        self.verify_playable(self.out / "video.mp4")


if __name__ == "__main__":
    unittest.main()
