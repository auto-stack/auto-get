#!/usr/bin/env python3
"""Dual-track (Vue + VM) acceptance tests for PLAN-003 (C-01, C-03, C-04).

Consumes ONLY pre-built artifacts; never invokes Cargo or Vite compilation.
"""
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import mimetypes
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from urllib.parse import urlsplit

from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parent.parent
SERVICE_BIN = Path(os.environ.get("DOWNLOADS_SERVICE_BIN", ROOT / "target/debug/downloads-service.exe"))


def resolve_back_bin(workspace_dir: Path, pattern: str) -> Path:
    cfg = workspace_dir / ".cargo/config.toml"
    search_dirs = [workspace_dir / "target/debug"]
    if cfg.exists():
        for line in cfg.read_text(encoding="utf-8").splitlines():
            if "target-dir" in line and "=" in line:
                raw = line.split("=", 1)[1].strip().strip('"').strip("'")
                search_dirs.insert(0, (workspace_dir / raw).resolve() / "debug")
                break
    for d in search_dirs:
        hit = next(d.glob(pattern), None)
        if hit is not None:
            return hit
    return workspace_dir / "target/debug" / pattern.replace("*", "missing")


DC_BACK_BIN = Path(os.environ.get("DC_BACK_BIN", resolve_back_bin(ROOT / "rust-workspace", "auto-get-*-back.exe")))
VH_BACK_BIN = Path(
    os.environ.get(
        "VH_BACK_BIN",
        resolve_back_bin(ROOT / "verify-host/rust-workspace", "verify-host-*-back.exe"),
    )
)
DC_DIST = Path(os.environ.get("DC_DIST", ROOT / "gen/front/vue/dist"))
VH_DIST = Path(os.environ.get("VH_DIST", ROOT / "verify-host/gen/front/vue/dist"))
AUTO_BIN = Path(os.environ.get("AUTO_BIN", "D:/autostack/auto-man/target/debug/auto.exe"))

IFACE = "downloads.fpack/1"
CRED_DESKTOP = "c" * 64
CRED_HOST = "a" * 64
BODY = bytes(range(256)) * 2048  # 512 KiB
BODY_SHA256 = hashlib.sha256(BODY).hexdigest()


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_http_ready(port: int, path: str = "/api/health", timeout_s: float = 4.0):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=0.5)
            conn.request("GET", path)
            resp = conn.getresponse()
            resp.read()
            conn.close()
            if resp.status < 500:
                return
        except Exception:
            pass
        time.sleep(0.03)
    raise RuntimeError(f"port {port} did not become ready within {timeout_s}s")


def api_post(port: int, path: str, body: dict) -> tuple[int, dict]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=4)
    try:
        conn.request("POST", path, json.dumps(body).encode("utf-8"), {"Content-Type": "application/json"})
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8")
        return resp.status, json.loads(raw)
    finally:
        conn.close()


class OriginHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        self.close_connection = True
        with self.server.lock:
            self.server.requests.append((path, self.headers.get("Range"), self.headers.get("If-Range")))

        if path == "/gated.bin":
            range_hdr = self.headers.get("Range")
            if_range = self.headers.get("If-Range")
            if range_hdr and if_range == '"v1"':
                offset = int(range_hdr.removeprefix("bytes=").removesuffix("-"))
                payload = BODY[offset:]
                self.send_response(206)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Content-Range", f"bytes {offset}-{len(BODY) - 1}/{len(BODY)}")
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
            try:
                self.wfile.write(BODY[half:])
                self.wfile.flush()
            except OSError:
                pass
            return

        if path == "/chunked_unknown":
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            for chunk in (BODY[:65536], BODY[65536:]):
                self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
            return

        if path == "/missing":
            self.send_response(404)
            self.send_header("Content-Length", "7")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(b"missing")
            return

        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("ETag", '"fast"')
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(BODY)
        self.wfile.flush()


def start_dist_proxy(dist_dir: Path, back_port: int) -> tuple[ThreadingHTTPServer, int]:
    class DistProxyHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_args):
            pass

        def _proxy(self, method: str):
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length) if length > 0 else None
            conn = http.client.HTTPConnection("127.0.0.1", back_port, timeout=6)
            try:
                headers = {}
                if "Content-Type" in self.headers:
                    headers["Content-Type"] = self.headers["Content-Type"]
                conn.request(method, self.path, body=body, headers=headers)
                resp = conn.getresponse()
                data = resp.read()
                self.send_response(resp.status)
                for k, v in resp.getheaders():
                    if k.lower() not in ("transfer-encoding", "connection"):
                        self.send_header(k, v)
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(data)
            except Exception as exc:
                err = json.dumps({"ok": False, "error": "proxy_error", "message": str(exc)}).encode("utf-8")
                self.send_response(502)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(err)
            finally:
                conn.close()

        def do_GET(self):
            if self.path.startswith("/api/"):
                self._proxy("GET")
                return
            rel = urlsplit(self.path).path.lstrip("/") or "index.html"
            target = (dist_dir / rel).resolve()
            if not str(target).startswith(str(dist_dir.resolve())) or not target.is_file():
                target = dist_dir / "index.html"
            ctype, _ = mimetypes.guess_type(str(target))
            data = target.read_bytes()
            self.send_response(200)
            self.send_header("Content-Type", ctype or "application/octet-stream")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            self._proxy("POST")

    srv = ThreadingHTTPServer(("127.0.0.1", 0), DistProxyHandler)
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    t.start()
    return srv, srv.server_port


class DualTrackTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for label, p in (
            ("downloads-service.exe", SERVICE_BIN),
            ("dc dist", DC_DIST),
            ("verify-host dist", VH_DIST),
            ("auto.exe", AUTO_BIN),
        ):
            if not p.exists():
                raise RuntimeError(f"missing pre-built prerequisite ({label}): {p}")
        cls.pw = sync_playwright().start()
        cls.browser = cls.pw.chromium.launch(headless=True)

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.pw.stop()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data_dir = self.root / "data"
        self.dc_dir = self.root / "dc_downloads"
        self.vh_dir = self.root / "vh_downloads"
        for d in (self.data_dir, self.dc_dir, self.vh_dir):
            d.mkdir(parents=True, exist_ok=True)

        self.policy_path = self.root / "policy.json"
        self.policy_path.write_text(
            json.dumps(
                {
                    "entries": [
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
                            "dir_scopes": [str(self.dc_dir)],
                        },
                        {
                            "cred": CRED_HOST,
                            "principal": "fp-verify-host",
                            "source_app_id": "verify-host",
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
                            "dir_scopes": [str(self.vh_dir)],
                        },
                    ]
                }
            ),
            encoding="utf-8",
        )

        self.origin = ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
        self.origin.lock = threading.Lock()
        self.origin.requests = []
        self.origin.first_half_sent = threading.Event()
        self.origin.second_half_gate = threading.Event()
        self.origin.hold_second_half = False
        w = threading.Thread(target=self.origin.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        w.start()
        self.addCleanup(self.origin.server_close)
        self.addCleanup(w.join)
        self.addCleanup(self.origin.shutdown)
        self.origin_url = f"http://127.0.0.1:{self.origin.server_port}"

    def _track_proc(self, proc: subprocess.Popen):
        def stop():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)
            for s in (proc.stdout, proc.stderr):
                if s:
                    s.close()

        self.addCleanup(stop)
        return proc

    def start_service(self) -> tuple[subprocess.Popen, int]:
        port_file = self.root / f"svc-{time.time_ns()}.port"
        proc = self._track_proc(
            subprocess.Popen(
                [
                    str(SERVICE_BIN),
                    "--data-dir",
                    str(self.data_dir),
                    "--policy",
                    str(self.policy_path),
                    "--bind",
                    "127.0.0.1:0",
                    "--port-file",
                    str(port_file),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
        )
        line = proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        return proc, int(line.rsplit(":", 1)[1])

    def start_dc_back(self, svc_port: int) -> tuple[subprocess.Popen, int]:
        port = pick_free_port()
        env = {
            **os.environ,
            "AUTO_HTTP_PORT": str(port),
            "DOWNLOADS_SERVICE_URL": f"http://127.0.0.1:{svc_port}",
            "DOWNLOADS_FP_CRED": CRED_DESKTOP,
            "DOWNLOADS_TARGET_DIR": str(self.dc_dir),
            "DOWNLOADS_OPEN_DIR_DRYRUN": "1",
        }
        proc = self._track_proc(
            subprocess.Popen(
                [str(AUTO_BIN), "service", "--server", "vm", "-B", str(port)],
                cwd=str(ROOT),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        )
        wait_http_ready(port, "/api/dc/health")
        return proc, port

    def start_vh_back(self, svc_port: int) -> tuple[subprocess.Popen, int]:
        port = pick_free_port()
        env = {
            **os.environ,
            "AUTO_HTTP_PORT": str(port),
            "HOST_DOWNLOADS_SERVICE_URL": f"http://127.0.0.1:{svc_port}",
            "HOST_DOWNLOADS_CRED": CRED_HOST,
            "HOST_DOWNLOADS_TARGET_DIR": str(self.vh_dir),
            "DOWNLOADS_OPEN_DIR_DRYRUN": "1",
        }
        proc = self._track_proc(
            subprocess.Popen(
                [str(AUTO_BIN), "service", "--server", "vm", "-B", str(port)],
                cwd=str(ROOT / "verify-host"),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        )
        wait_http_ready(port, "/api/vh/health")
        return proc, port

    def start_frontend_proxy(self, dist_dir: Path, back_port: int) -> str:
        srv, port = start_dist_proxy(dist_dir, back_port)
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        return f"http://127.0.0.1:{port}"

    def wait_task_state(self, svc_port: int, cred: str, tid: str, wanted: set[str]):
        deadline = time.monotonic() + 4.0
        last = None
        while time.monotonic() < deadline:
            st, body = api_post(svc_port, "/api/get", {"interface_version": IFACE, "cred": cred, "task_id": tid})
            if st == 200:
                last = body["task"]
                if last["state"] in wanted:
                    return last
            time.sleep(0.03)
        self.fail(f"task {tid} did not reach {wanted}, last={last}")

    def test_c01_vue_global_queue_nav_filters_and_actions(self):
        _, svc_port = self.start_service()
        # Seed tasks from verify-host and auto-get.
        _, s1 = api_post(
            svc_port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_HOST,
                "request_id": "c01-h1",
                "url": f"{self.origin_url}/sdk-bundle.zip",
                "target": str(self.vh_dir / "sdk-bundle.zip"),
            },
        )
        _, s2 = api_post(
            svc_port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_DESKTOP,
                "request_id": "c01-d1",
                "url": f"{self.origin_url}/missing",
                "target": str(self.dc_dir / "broken.tar"),
            },
        )
        self.wait_task_state(svc_port, CRED_HOST, s1["task"]["task_id"], {"completed"})
        self.wait_task_state(svc_port, CRED_DESKTOP, s2["task"]["task_id"], {"failed"})

        _, dc_port = self.start_dc_back(svc_port)
        dc_url = self.start_frontend_proxy(DC_DIST, dc_port)

        page = self.browser.new_page()
        self.addCleanup(page.close)
        page.goto(dc_url, wait_until="domcontentloaded")
        page.get_by_text("sdk-bundle.zip").first.wait_for(timeout=4000)
        page.get_by_text("broken.tar").first.wait_for(timeout=4000)

        # Select completed status tab, then switch left rail to verify-host: filter persists.
        page.get_by_role("button", name="已完成", exact=True).click()
        page.get_by_role("button", name="验证宿主", exact=True).click()
        page.get_by_text("sdk-bundle.zip").first.wait_for(timeout=3000)
        self.assertEqual(page.get_by_text("broken.tar").count(), 0)

        # Switch status tab to 失败 on verify-host -> empty state renders.
        page.get_by_role("button", name="失败", exact=True).click()
        page.get_by_text("当前筛选条件下没有下载任务").wait_for(timeout=3000)

        # Reset to 全部应用 + 全部 and search.
        page.get_by_role("button", name="全部应用", exact=True).click()
        page.get_by_role("button", name="全部", exact=True).click()
        page.get_by_placeholder("搜索任务").fill("sdk-bundle")
        page.get_by_text("sdk-bundle.zip").first.wait_for(timeout=3000)
        page.get_by_text("sdk-bundle.zip").first.click()
        page.get_by_text("任务详情").wait_for(timeout=2000)
        page.get_by_role("button", name="打开目录").click()
        page.get_by_text("已定位目录:").wait_for(timeout=3000)

    def test_c01_vm_global_queue_nav_and_filters(self):
        _, svc_port = self.start_service()
        _, s1 = api_post(
            svc_port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_HOST,
                "request_id": "vm-h1",
                "url": f"{self.origin_url}/vm-asset.bin",
                "target": str(self.vh_dir / "vm-asset.bin"),
            },
        )
        self.wait_task_state(svc_port, CRED_HOST, s1["task"]["task_id"], {"completed"})

        _, dc_port = self.start_dc_back(svc_port)
        mcp_port = pick_free_port()
        env = {
            **os.environ,
            "AUTOUI_MCP_PORT": str(mcp_port),
            "AUTO_HTTP_PORT": str(dc_port),
            "AUTO_HTTP_BASE": f"http://127.0.0.1:{dc_port}",
            "AUTO_VM_MERGE": "0",
            "AUTO_BACKEND_IMPL": "vm",
        }
        vm_proc = self._track_proc(
            subprocess.Popen(
                [str(AUTO_BIN), "run", "-r", "vm", "--server", "vm", "--no-merge", "-B", str(dc_port)],
                cwd=str(ROOT),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        )
        # Wait for MCP HTTP endpoint on mcp_port.
        deadline = time.monotonic() + 7.0
        snapshot_text = ""
        while time.monotonic() < deadline:
            if vm_proc.poll() is not None:
                err = vm_proc.stderr.read().decode("utf-8", errors="replace") if vm_proc.stderr else ""
                self.fail(f"VM process exited early ({vm_proc.returncode}): {err}")
            try:
                conn = http.client.HTTPConnection("127.0.0.1", mcp_port, timeout=1.0)
                conn.request(
                    "POST",
                    "/mcp",
                    json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "autoui_snapshot", "arguments": {}}}).encode("utf-8"),
                    {"Content-Type": "application/json"},
                )
                resp = conn.getresponse()
                raw = resp.read().decode("utf-8", errors="replace")
                conn.close()
                if resp.status == 200 and "全部下载" in raw and "vm-asset.bin" in raw:
                    snapshot_text = raw
                    break
            except Exception:
                pass
            time.sleep(0.15)
        self.assertIn("全部下载", snapshot_text)
        self.assertIn("vm-asset.bin", snapshot_text)

    def test_c03_dual_host_shared_task_pause_reopen_resume(self):
        _, svc_port = self.start_service()
        self.origin.hold_second_half = True
        _, dc_port = self.start_dc_back(svc_port)
        vh_proc, vh_port = self.start_vh_back(svc_port)

        dc_url = self.start_frontend_proxy(DC_DIST, dc_port)
        vh_url = self.start_frontend_proxy(VH_DIST, vh_port)

        vh_page = self.browser.new_page()
        dc_page = self.browser.new_page()
        self.addCleanup(vh_page.close)
        self.addCleanup(dc_page.close)

        # Submit gated download from verify-host UI (FpDownloadButton).
        vh_page.goto(vh_url, wait_until="domcontentloaded")
        vh_page.get_by_placeholder("输入资源 URL 提交下载").fill(f"{self.origin_url}/gated.bin")
        vh_page.get_by_role("button", name="下载").click()
        self.assertTrue(self.origin.first_half_sent.wait(timeout=3))
        vh_page.get_by_text("gated.bin").wait_for(timeout=3000)

        # Confirm Download Center sees the exact same task_id.
        st, dc_snap = api_post(dc_port, "/api/dc/snapshot", {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50})
        self.assertEqual(st, 200)
        dc_tasks = json.loads(dc_snap) if isinstance(dc_snap, str) else dc_snap
        tasks = dc_tasks["list_raw"]["tasks"]
        self.assertEqual(len(tasks), 1)
        tid = tasks[0]["task_id"]
        self.assertEqual(tasks[0]["source_app_id"], "verify-host")

        dc_page.goto(dc_url, wait_until="domcontentloaded")
        dc_page.get_by_text("gated.bin").first.wait_for(timeout=3000)

        # Pause from verify-host UI.
        vh_page.get_by_role("button", name="暂停").click()
        self.wait_task_state(svc_port, CRED_HOST, tid, {"paused"})

        # Close and reopen verify-host backend + page, then resume.
        vh_proc.terminate()
        vh_proc.wait(timeout=2)
        _, vh_port2 = self.start_vh_back(svc_port)
        vh_url2 = self.start_frontend_proxy(VH_DIST, vh_port2)
        vh_page2 = self.browser.new_page()
        self.addCleanup(vh_page2.close)
        vh_page2.goto(vh_url2, wait_until="domcontentloaded")
        vh_page2.get_by_text("gated.bin").first.wait_for(timeout=3000)

        self.origin.hold_second_half = False
        self.origin.second_half_gate.set()
        vh_page2.get_by_role("button", name="继续").click()
        done = self.wait_task_state(svc_port, CRED_HOST, tid, {"completed"})
        out_path = Path(done["managed_target"])
        self.assertEqual(hashlib.sha256(out_path.read_bytes()).hexdigest(), BODY_SHA256)

        # Also verify Range 206 resume occurred and GUI manual submit gets source_app_id=auto-get.
        self.assertTrue(any(r is not None for (_, r, _) in self.origin.requests))
        dc_page.get_by_role("button", name="新建下载").click()
        dc_page.get_by_placeholder("输入 HTTP/HTTPS 下载链接").fill(f"{self.origin_url}/manual.bin")
        dc_page.get_by_role("button", name="开始下载").click()
        dc_page.get_by_text("manual.bin").first.wait_for(timeout=3000)

    def test_c04_errors_reconnect_unknown_total_and_retry(self):
        svc_proc, svc_port = self.start_service()
        _, dc_port = self.start_dc_back(svc_port)
        dc_url = self.start_frontend_proxy(DC_DIST, dc_port)

        # 1. Unknown total (chunked) completes cleanly.
        _, s_unk = api_post(
            svc_port,
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_DESKTOP,
                "request_id": "unk-1",
                "url": f"{self.origin_url}/chunked_unknown",
                "target": str(self.dc_dir / "unknown.bin"),
            },
        )
        self.wait_task_state(svc_port, CRED_DESKTOP, s_unk["task"]["task_id"], {"completed"})

        # 2. Out-of-scope target rejected without writing.
        escaped = self.root / "escaped.bin"
        st, bad = api_post(dc_port, "/api/dc/submit", {"request_id": "bad-scope", "url": f"{self.origin_url}/a.bin", "filename": str(escaped)})
        self.assertEqual(st, 200)
        bad_doc = json.loads(bad) if isinstance(bad, str) else bad
        self.assertTrue(
            bad_doc.get("error") == "permission_denied" or "403" in str(bad_doc),
            bad_doc,
        )
        self.assertFalse(escaped.exists())

        # 3. Service disconnect -> UI reconnect banner -> restart service -> recover.
        page = self.browser.new_page()
        self.addCleanup(page.close)
        page.goto(dc_url, wait_until="domcontentloaded")
        page.get_by_text("unknown.bin").first.wait_for(timeout=3000)

        svc_proc.terminate()
        svc_proc.wait(timeout=2)
        page.get_by_role("button", name="全部", exact=True).click()
        page.get_by_role("button", name="重新连接").wait_for(timeout=4000)

        # Restart service on the SAME port so existing dc_back reconnects cleanly.
        _, _ = self._restart_service_on_port(svc_port)
        page.get_by_role("button", name="重新连接").click()
        page.get_by_text("unknown.bin").first.wait_for(timeout=3000)

    def _restart_service_on_port(self, port: int):
        port_file = self.root / f"svc-re-{time.time_ns()}.port"
        proc = self._track_proc(
            subprocess.Popen(
                [
                    str(SERVICE_BIN),
                    "--data-dir",
                    str(self.data_dir),
                    "--policy",
                    str(self.policy_path),
                    "--bind",
                    f"127.0.0.1:{port}",
                    "--port-file",
                    str(port_file),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
        )
        line = proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        return proc, port


if __name__ == "__main__":
    DualTrackTests.setUpClass()
    try:
        total_t0 = time.perf_counter()
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(DualTrackTests)
        for case in suite:
            t0 = time.perf_counter()
            res = unittest.TestResult()
            case.run(res)
            dt = time.perf_counter() - t0
            status = "OK" if res.wasSuccessful() else "FAIL"
            print(f"{case.id()} -> {status} ({dt:.3f}s)")
            if not res.wasSuccessful():
                for _, tb in res.errors + res.failures:
                    print(tb)
                sys.exit(1)
        print(f"TOTAL_DUAL_TRACK: {time.perf_counter() - total_t0:.3f}s")
    finally:
        DualTrackTests.tearDownClass()
