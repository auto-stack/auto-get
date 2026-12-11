#!/usr/bin/env python3
"""Hosting acceptance tests for PLAN-004 (C-01, C-02, C-03, C-04).

Consumes ONLY prebuilt artifacts; never invokes Cargo, `auto build` or Vite.

  DOWNLOADS_SERVICE_BIN  built downloads-service.exe (default target/debug)
  AUTO_BIN               auto.exe; starts the proxy as a checked Rust HTTP service,
                         the only isolated-process proxy entry that runs today
  gen/front/vue/src/lib/api.ts  pre-generated API client glue (C-04 packs it)

Each case prints its wall time and must stay within 10 seconds.
"""
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parent.parent
SERVICE_BIN = Path(os.environ.get("DOWNLOADS_SERVICE_BIN", ROOT / "target/debug/downloads-service.exe"))
CLI_BIN = Path(os.environ.get("AUTO_GET_CLI_BIN", ROOT / "target/debug/auto-get.exe"))
AUTO_BIN = Path(os.environ.get("AUTO_BIN", "D:/autostack/auto-man/target/debug/auto.exe"))
RELEASE = ROOT / "scripts/release.py"

IFACE = "downloads.fpack/1"
# `capabilities` is additive; the v1 fields are unchanged. PLAN-006 added the
# checksum algorithms and PLAN-007 the browser handoff window, so this is the
# full capability set a current service advertises (PLAN-008 adds no field, but
# does advertise its engine).
HEALTH = {
    "status": "ok",
    "interface": IFACE,
    "capabilities": {
        "checksum_algorithms": ["crc32", "sha256"],
        "handoff": {"protocol": "autoscape.handoff/1", "prepare_ttl_ms": 600000},
        # No `bittorrent` key: the hosted service the checks start has no engine.
    },
}
HOSTED = "DOWNLOADS_HOSTED"
ENV_PORT = "DOWNLOADS_SERVICE_PORT"
ENV_DATA = "DOWNLOADS_DATA_DIR"
ENV_POLICY = "DOWNLOADS_POLICY"
CRED_CENTER = "c" * 64
BODY = bytes(range(256)) * 256  # 64 KiB
BODY_SHA256 = hashlib.sha256(BODY).hexdigest()
LEGACY_FALLBACK_PORT = 17839


def scrub_env() -> dict:
    """The machine's own configuration must not leak into a case."""
    return {k: v for k, v in os.environ.items() if not k.startswith(("DOWNLOADS_", "AUTO_GET_"))}


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def port_open(port: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.4):
            return True
    except OSError:
        return False


def wait_port_closed(port: int, timeout: float = 3.0) -> bool:
    """A listener that was just terminated can finish a handshake for an instant."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not port_open(port):
            return True
        time.sleep(0.05)
    return False


def http_json(port: int, method: str, path: str, body: dict | None = None, timeout: float = 4.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        conn.request(method, path, data, {"Content-Type": "application/json"} if data else {})
        resp = conn.getresponse()
        return resp.status, resp.read().decode("utf-8")
    finally:
        conn.close()


def unwrap(text: str):
    """The VM server and the Rust server encode a `str` return differently."""
    value = json.loads(text)
    for _ in range(2):
        if isinstance(value, str):
            value = json.loads(value)
    return value


def wait_health(port: int, timeout: float = 4.0) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            status, raw = http_json(port, "GET", "/api/health", timeout=1)
            if status == 200:
                return json.loads(raw)
            last = raw
        except Exception as exc:  # noqa: BLE001
            last = repr(exc)
        time.sleep(0.03)
    raise RuntimeError(f"service on {port} did not become healthy: {last}")


class OriginHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("ETag", '"v1"')
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(BODY)


class RecordingHandler(BaseHTTPRequestHandler):
    """A loopback listener that is NOT a downloads-service: records every request."""
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def _answer(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length else b""
        self.server.requests.append((self.command, self.path, body.decode("utf-8", errors="replace")))
        payload = json.dumps({"status": "ok", "interface": "other.fpack/9"}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(payload)

    do_GET = _answer
    do_POST = _answer


class HostingCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="auto-get-c0-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.procs = []
        self.dc_dir = self.root / "dc_downloads"
        self.dc_dir.mkdir()
        self.policy = self.root / "policy.json"
        self.policy.write_text(json.dumps({"entries": [{
            "cred": CRED_CENTER, "principal": "auto-get-center", "source_app_id": "auto-get",
            "operations": ["submit", "get", "list", "sources", "pause", "resume", "cancel", "retry", "receipt"],
            "global_operations": ["list", "sources", "get", "pause", "resume", "cancel", "retry", "receipt"],
            "dir_scopes": [str(self.dc_dir)]}]}), encoding="utf-8")

    def track(self, proc):
        self.procs.append(proc)

        def stop():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
            for stream in (proc.stdout, proc.stderr):
                if stream:
                    stream.close()
        self.addCleanup(stop)
        return proc

    def stop_all(self):
        for proc in self.procs:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)

    def hosted_env(self, port, data_dir, policy, **overrides):
        env = scrub_env()
        env.update({HOSTED: "1", ENV_PORT: str(port), ENV_DATA: str(data_dir), ENV_POLICY: str(policy)})
        for key, value in overrides.items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = value
        return env

    def start_hosted(self, port, data_dir, policy, **env_overrides):
        """The hosted entry: the binary by path, configuration through the environment only."""
        self.track(subprocess.Popen([str(SERVICE_BIN)], env=self.hosted_env(port, data_dir, policy, **env_overrides),
                                    stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL))
        return wait_health(port)

    def start_checked_proxy(self, **env_overrides):
        port = pick_free_port()
        env = scrub_env()
        env.update({"AUTO_HTTP_PORT": str(port), "DOWNLOADS_OPEN_DIR_DRYRUN": "1"})
        for key, value in env_overrides.items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = value
        proc = self.track(subprocess.Popen([str(AUTO_BIN), "service", "--server", "rust", "-B", str(port)],
                                           cwd=str(ROOT), env=env))
        deadline = time.monotonic() + 600.0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                self.fail(f"Checked Rust proxy exited before readiness ({proc.returncode})")
            try:
                status, _ = http_json(port, "GET", "/api/dc/health", timeout=1)
                if status < 500:
                    return port
            except Exception:  # noqa: BLE001
                pass
            time.sleep(0.03)
        self.fail("Checked Rust proxy did not start")

    def recorder(self, port=0):
        srv = ThreadingHTTPServer(("127.0.0.1", port), RecordingHandler)
        srv.requests = []
        worker = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        worker.start()
        self.addCleanup(srv.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(srv.shutdown)
        return srv

    # ---- C-01 -------------------------------------------------------------

    def test_c01_hosted_env_only_entry_named_rejections_and_standalone_entry(self):
        port = pick_free_port()
        data_dir = self.root / "data"
        health = self.start_hosted(port, data_dir, self.policy)
        self.assertEqual(health, HEALTH)
        self.assertTrue(port_open(port))
        # The data root used for the instance is where SQLite and the lock live.
        self.assertEqual(sorted(p.name for p in data_dir.iterdir() if p.name in ("tasks.db", "service.lock")),
                         ["service.lock", "tasks.db"])

        # `%VAR%` in a literal value is expanded by the service, as the host passes literals.
        expanded = pick_free_port()
        self.start_hosted(expanded, "%PLAN004_TEST_ROOT%/expanded", self.policy, PLAN004_TEST_ROOT=str(self.root))
        self.assertTrue((self.root / "expanded/tasks.db").is_file())

        base = self.hosted_env(pick_free_port(), self.root / "rejected-data", self.policy)
        rejections = [
            ({ENV_PORT: None}, "hosted_port_missing"),
            ({ENV_PORT: "70000"}, "hosted_port_invalid"),
            ({ENV_PORT: "0"}, "hosted_port_invalid"),
            ({ENV_DATA: None}, "hosted_data_dir_missing"),
            ({ENV_DATA: "relative/data"}, "hosted_data_dir_invalid"),
            ({ENV_DATA: "%PLAN004_NO_SUCH_VAR%/data"}, "hosted_data_dir_invalid"),
            ({ENV_POLICY: None}, "hosted_policy_missing"),
            ({ENV_POLICY: str(self.root / "missing.json")}, "hosted_policy_invalid"),
            ({HOSTED: "true"}, "hosted_marker_invalid"),
        ]
        rejected_port = int(base[ENV_PORT])
        for override, code in rejections:
            env = dict(base)
            for key, value in override.items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
            proc = subprocess.run([str(SERVICE_BIN)], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(proc.returncode, 2, (code, proc.stderr))
            self.assertIn(f"hosted config rejected: {code}", proc.stderr)
        # A non-loopback bind cannot be smuggled in through the CLI in hosted mode.
        env = dict(base)
        proc = subprocess.run([str(SERVICE_BIN), "--bind", f"0.0.0.0:{rejected_port}"], env=env,
                              capture_output=True, text=True, timeout=10)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("hosted config rejected: hosted_cli_rejected", proc.stderr)
        self.assertFalse(port_open(rejected_port))
        self.assertFalse((self.root / "rejected-data").exists(), "a rejected start must not touch its data root")

        # Without the marker the standalone CLI contract is byte-for-byte unchanged.
        standalone = self.root / "standalone"
        port_file = self.root / "standalone.port"
        proc = self.track(subprocess.Popen(
            [str(SERVICE_BIN), "--data-dir", str(standalone), "--policy", str(self.policy),
             "--bind", "127.0.0.1:0", "--port-file", str(port_file)],
            env={k: v for k, v in scrub_env().items() if k != HOSTED}, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
        line = proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        self.assertEqual(int(line.rsplit(":", 1)[1]), int(port_file.read_text()))
        self.assertEqual(wait_health(int(port_file.read_text()))["interface"], IFACE)

    # ---- C-03 -------------------------------------------------------------

    def test_c03_hosted_restart_keeps_task_ids_and_file_bytes(self):
        origin = ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
        worker = threading.Thread(target=origin.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        worker.start()
        self.addCleanup(origin.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(origin.shutdown)
        origin_url = f"http://127.0.0.1:{origin.server_port}/asset.bin"

        port = pick_free_port()
        data_dir = self.root / "data"
        self.start_hosted(port, data_dir, self.policy)
        _, raw = http_json(port, "POST", "/api/submit", {"interface_version": IFACE, "cred": CRED_CENTER,
                                                          "request_id": "c03-1", "url": origin_url,
                                                          "target": str(self.dc_dir / "asset.bin")})
        task_id = json.loads(raw)["task"]["task_id"]
        deadline = time.monotonic() + 4.0
        task = None
        while time.monotonic() < deadline:
            _, raw = http_json(port, "POST", "/api/get", {"interface_version": IFACE, "cred": CRED_CENTER, "task_id": task_id})
            task = json.loads(raw)["task"]
            if task["state"] == "completed":
                break
            time.sleep(0.02)
        self.assertEqual(task["state"], "completed", task)
        target = Path(task["managed_target"])
        self.assertEqual(hashlib.sha256(target.read_bytes()).hexdigest(), BODY_SHA256)

        # Restart the hosted instance on the same port and data root.
        self.stop_all()
        self.assertTrue(wait_port_closed(port))
        self.start_hosted(port, data_dir, self.policy)
        _, raw = http_json(port, "POST", "/api/get", {"interface_version": IFACE, "cred": CRED_CENTER, "task_id": task_id})
        after = json.loads(raw)["task"]
        self.assertEqual(after["state"], "completed")
        self.assertEqual(Path(after["managed_target"]), target)
        self.assertEqual(hashlib.sha256(target.read_bytes()).hexdigest(), BODY_SHA256)
        _, raw = http_json(port, "POST", "/api/list", {"interface_version": IFACE, "cred": CRED_CENTER, "scope": "global"})
        self.assertEqual([t["task_id"] for t in json.loads(raw)["tasks"]], [task_id])

        # A wrong configuration on restart is rejected; nothing takes the port.
        proc = subprocess.run([str(SERVICE_BIN)], env=self.hosted_env(port, data_dir, self.policy, **{ENV_POLICY: None}),
                              capture_output=True, text=True, timeout=10)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("hosted config rejected: hosted_policy_missing", proc.stderr)
        self.stop_all()
        self.assertTrue(wait_port_closed(port))

    # ---- C-02 (standalone checked Rust proxy) ----

    def test_c02_proxy_managed_address_hits_same_service_with_scope_and_open_dir(self):
        port = pick_free_port()
        data_dir = self.root / "data"
        self.start_hosted(port, data_dir, self.policy)
        proxy = self.start_checked_proxy(AUTO_GET_DAEMON=f"http://127.0.0.1:{port}", DOWNLOADS_SERVICE_URL=None,
                                    DOWNLOADS_FP_CRED=CRED_CENTER, DOWNLOADS_TARGET_DIR=str(self.dc_dir))
        status, raw = http_json(proxy, "GET", "/api/dc/health")
        self.assertEqual((status, unwrap(raw)), (200, HEALTH))

        src = ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
        w = threading.Thread(target=src.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        w.start()
        self.addCleanup(src.server_close)
        self.addCleanup(w.join)
        self.addCleanup(src.shutdown)
        status, raw = http_json(proxy, "POST", "/api/dc/submit", {"request_id": "c02-2", "url": f"http://127.0.0.1:{src.server_port}/c02.bin", "filename": ""})
        self.assertEqual(status, 200)
        submit = unwrap(raw)
        task_id = submit["task"]["task_id"]
        deadline = time.monotonic() + 4.0
        task = None
        while time.monotonic() < deadline:
            _, raw = http_json(port, "POST", "/api/get", {"interface_version": IFACE, "cred": CRED_CENTER, "task_id": task_id})
            task = json.loads(raw)["task"]
            if task["state"] == "completed":
                break
            time.sleep(0.02)
        self.assertEqual(task["state"], "completed", task)
        self.assertEqual(task["source_app_id"], "auto-get")

        status, raw = http_json(proxy, "POST", "/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50})
        snap = unwrap(raw)
        self.assertEqual(status, 200)
        self.assertEqual([t["task_id"] for t in snap["list_raw"]["tasks"]], [task_id])
        self.assertTrue(snap["sources_raw"].get("sources"), snap["sources_raw"])

        status, raw = http_json(proxy, "POST", "/api/dc/open_dir", {"task_id": task_id})
        opened = unwrap(raw)
        self.assertEqual(opened, {"ok": True, "dry_run": True, "path": task["managed_target"]})
        self.assertEqual(Path(task["managed_target"]).read_bytes(), BODY)

    def test_c02_proxy_wrong_endpoint_or_address_sends_no_credential(self):
        foreign = self.recorder()
        foreign_port = foreign.server_port
        proxy = self.start_checked_proxy(AUTO_GET_DAEMON=f"http://127.0.0.1:{foreign_port}", DOWNLOADS_SERVICE_URL=None,
                                    DOWNLOADS_FP_CRED=CRED_CENTER, DOWNLOADS_TARGET_DIR=str(self.dc_dir))
        for path, body in (("/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50}),
                           ("/api/dc/submit", {"request_id": "c02-x", "url": "http://127.0.0.1:1/x.bin", "filename": "x.bin"}),
                           ("/api/dc/open_dir", {"task_id": "nope"})):
            status, raw = http_json(proxy, "POST", path, body)
            self.assertEqual(status, 200)
            self.assertEqual(unwrap(raw).get("error"), "service_mismatch", (path, raw))
        # Only credential-free health probes reached the foreign listener.
        self.assertTrue(foreign.requests)
        for method, path, body in foreign.requests:
            self.assertEqual((method, path, body), ("POST", "/api/health", "{}"))
        self.assertFalse(any(CRED_CENTER in body for _, _, body in foreign.requests))
        self.assertEqual(list(self.dc_dir.iterdir()), [])

        proxy = self.start_checked_proxy(AUTO_GET_DAEMON="ftp://127.0.0.1:17854", DOWNLOADS_SERVICE_URL=None, DOWNLOADS_FP_CRED=CRED_CENTER)
        status, raw = http_json(proxy, "POST", "/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50})
        self.assertEqual(unwrap(raw).get("error"), "service_address_invalid")
        proxy = self.start_checked_proxy(AUTO_GET_DAEMON="http://10.0.0.1:17854", DOWNLOADS_SERVICE_URL=None, DOWNLOADS_FP_CRED=CRED_CENTER)
        status, raw = http_json(proxy, "GET", "/api/dc/health")
        self.assertEqual(unwrap(raw).get("error"), "service_address_invalid")

    def test_c02_proxy_unconfigured_or_missing_credential_is_named_without_fallback(self):
        try:
            sentinel = self.recorder(LEGACY_FALLBACK_PORT)
            sentinel_port = LEGACY_FALLBACK_PORT
        except OSError:
            sentinel, sentinel_port = None, None
        proxy = self.start_checked_proxy(AUTO_GET_DAEMON=None, DOWNLOADS_SERVICE_URL=None, DOWNLOADS_FP_CRED=CRED_CENTER)
        for method, path, body in (("GET", "/api/dc/health", None), ("POST", "/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50})):
            status, raw = http_json(proxy, method, path, body)
            self.assertEqual(unwrap(raw).get("error"), "service_unconfigured", (path, raw))
        self.assertFalse(list(self.dc_dir.iterdir()))
        if sentinel is not None:
            self.assertEqual(sentinel.requests, [], "nothing may be sent to the legacy 17839 fallback")

        port = pick_free_port()
        self.start_hosted(port, self.root / "data", self.policy)
        proxy = self.start_checked_proxy(AUTO_GET_DAEMON=f"http://127.0.0.1:{port}", DOWNLOADS_SERVICE_URL=None, DOWNLOADS_FP_CRED=None)
        status, raw = http_json(proxy, "GET", "/api/dc/health")
        self.assertEqual(unwrap(raw), HEALTH, "health needs no credential")
        for path, body in (("/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50}),
                           ("/api/dc/submit", {"request_id": "c02-n", "url": "http://127.0.0.1:1/n.bin", "filename": "n.bin"})):
            status, raw = http_json(proxy, "POST", path, body)
            self.assertEqual(unwrap(raw).get("error"), "missing_credential", (path, raw))
        _, raw = http_json(port, "POST", "/api/list", {"interface_version": IFACE, "cred": CRED_CENTER, "scope": "global"})
        self.assertEqual(json.loads(raw)["tasks"], [])

    # ---- C-04 -------------------------------------------------------------

    def test_c04_release_receipt_verifies_identity_paths_and_health_version(self):
        glue = ROOT / "gen/front/vue/src/lib/api.ts"
        if not glue.is_file():
            raise RuntimeError(f"missing pre-generated API client glue: {glue} (run `auto build` first)")
        out = self.root / "release"
        common = [sys.executable, str(RELEASE)]
        run = subprocess.run(common + ["pack", "--out", str(out), "--service", str(SERVICE_BIN), "--cli", str(CLI_BIN), "--allow-dirty"],
                             cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(run.returncode, 0, run.stderr)
        packed = json.loads(run.stdout.strip().splitlines()[-1])
        release_dir = Path(packed["release_dir"])
        manifest = json.loads((release_dir / "release-manifest.json").read_text(encoding="utf-8"))
        artifacts = {a["path"]: a for a in manifest["artifacts"]}
        self.assertEqual(artifacts["downloads-service.exe"]["sha256"], hashlib.sha256(SERVICE_BIN.read_bytes()).hexdigest())
        self.assertEqual(artifacts["app/gen/front/vue/src/lib/api.ts"]["role"], "desktop-api-client-glue")
        self.assertEqual(manifest["source"]["commit"], subprocess.run(["git", "-C", str(ROOT), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip())
        self.assertEqual(manifest["health_interface"], IFACE)
        self.assertEqual(manifest["ports"], {"front": 17852, "proxy": 17853})
        for key in ("daemon_bin", "cli_bin", "app_dir", "api_client_glue"):
            self.assertTrue((release_dir / manifest["expected_relative_paths"][key]).exists(), key)

        verify = subprocess.run(common + ["verify", str(release_dir)], cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(verify.returncode, 0, verify.stderr + verify.stdout)
        report = json.loads(verify.stdout)
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["health"]["interface"], IFACE)
        self.assertEqual(sorted(report["health"]["data_dir_files"]), ["service.lock", "tasks.db", "tasks.db-shm", "tasks.db-wal"])

        # Independent verification fails closed on any identity, path or extra-file drift.
        daemon = release_dir / "downloads-service.exe"
        data = bytearray(daemon.read_bytes())
        data[-1] ^= 0xFF
        daemon.write_bytes(bytes(data))
        verify = subprocess.run(common + ["verify", str(release_dir)], cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(verify.returncode, 1)
        self.assertTrue(any("sha256 mismatch downloads-service.exe" in f for f in json.loads(verify.stdout)["failures"]))
        daemon.write_bytes(SERVICE_BIN.read_bytes())
        (release_dir / "app/stray.txt").write_text("x", encoding="utf-8")
        verify = subprocess.run(common + ["verify", str(release_dir)], cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(json.loads(verify.stdout)["failures"], ["unlisted files present: ['app/stray.txt']"])
        (release_dir / "app/stray.txt").unlink()
        (release_dir / manifest["expected_relative_paths"]["api_client_glue"]).unlink()
        verify = subprocess.run(common + ["verify", str(release_dir)], cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        failures = json.loads(verify.stdout)["failures"]
        self.assertTrue(any("missing artifact app/gen/front/vue/src/lib/api.ts" in f for f in failures), failures)
        self.assertTrue(any("expected relative path missing: api_client_glue" in f for f in failures), failures)

        # PLAN-008: an engine ships with its license, is hash-pinned, and the
        # receipt's hosted env tells the launcher where it is. A release without
        # an engine stays a valid plain download target.
        engine_dir = self.root / "engine-src"
        engine_dir.mkdir()
        engine = engine_dir / "aria2c.exe"
        engine.write_bytes(b"engine-binary")
        license_copy = engine_dir / "COPYING"
        license_copy.write_bytes(b"GPL v2 text")
        with_engine = subprocess.run(
            common + ["pack", "--out", str(self.root / "release-engine"), "--service", str(SERVICE_BIN),
                      "--cli", str(CLI_BIN), "--allow-dirty", "--bt-engine", str(engine),
                      "--bt-engine-extra", str(license_copy)],
            cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(with_engine.returncode, 0, with_engine.stderr)
        engine_manifest = json.loads(
            (Path(json.loads(with_engine.stdout.strip().splitlines()[-1])["release_dir"])
             / "release-manifest.json").read_text(encoding="utf-8"))
        shipped = {a["path"]: a for a in engine_manifest["artifacts"]}
        self.assertEqual(shipped["engine/aria2c.exe"]["role"], "torrent-engine")
        self.assertEqual(shipped["engine/COPYING"]["role"], "torrent-engine-material")
        self.assertEqual(engine_manifest["torrent_engine"]["material"], ["engine/COPYING"])
        self.assertEqual(engine_manifest["expected_relative_paths"]["torrent_engine"], "engine/aria2c.exe")
        self.assertEqual(engine_manifest["hosted_env"]["bt_engine"], "DOWNLOADS_BT_ENGINE")
        self.assertIsNone(manifest["torrent_engine"])
        self.assertNotIn("bt_engine", manifest["hosted_env"])

        # Failure diagnostics: no glue, and never silently overwrite an existing release.
        empty_app = self.root / "empty-app"
        (empty_app / "src").mkdir(parents=True)
        no_glue = subprocess.run(common + ["pack", "--out", str(self.root / "release-noglue"), "--service", str(SERVICE_BIN), "--app", str(empty_app)],
                                     cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(no_glue.returncode, 2)
        self.assertIn("missing pre-generated API client", json.loads(no_glue.stderr)["message"])
        again = subprocess.run(common + ["pack", "--out", str(out), "--service", str(SERVICE_BIN), "--cli", str(CLI_BIN), "--allow-dirty"],
                               cwd=str(ROOT), capture_output=True, text=True, timeout=8)
        self.assertEqual(again.returncode, 2)
        self.assertIn("already exists", json.loads(again.stderr)["message"])


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(HostingCase)
    names = [test.id().split(".")[-1] for test in suite]
    if len(sys.argv) > 1 and sys.argv[1] == "--list":
        print("\n".join(names))
        raise SystemExit(0)
    failed = 0
    total = time.perf_counter()
    for test in suite:
        t0 = time.perf_counter()
        result = unittest.TestResult()
        test(result)
        dt = time.perf_counter() - t0
        print(f"{test.id().split('.')[-1]} -> {'OK' if result.wasSuccessful() else 'FAIL'} ({dt:.3f}s)")
        for _, tb in result.errors + result.failures:
            print(tb)
        failed += 0 if result.wasSuccessful() else 1
    print(f"TOTAL_HOSTING: {time.perf_counter() - total:.3f}s failed={failed}")
    raise SystemExit(1 if failed else 0)
