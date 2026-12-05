#!/usr/bin/env python3
"""PLAN-064 B-A30 / AC-A30 acceptance suite for auto-get.

Covers:
  1. Real ACE desktop cold boot + two consumers (auto-explorer & auto-get-center)
     sharing one downloads-service instance, task visibility in ACE store,
     receipt readability, and persistence across service + UI restart.
  2. Wrong principal / wrong credential / out-of-scope dir_scopes rejection
     at both service and ACE UI boundaries (zero tasks created).
  3. Existing hosting contract (test_hosting.py) preserved.
  4. Negative AUTO_UI_ENGINE=vm refusal on the ACE entry.
"""

from __future__ import annotations

import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
APP_ENTRY = REPO_ROOT / "src" / "front" / "app.at"
DEFAULT_TOOL = Path(
    r"D:\autostack\plan-artifacts\plan-064\auto-os\build\debug\auto-ui-tool.exe"
)
DEFAULT_AUTO = Path(
    r"D:\autostack\plan-artifacts\plan-064\auto-os\build\debug\auto.exe"
)
SERVICE_BIN = Path(
    os.environ.get(
        "DOWNLOADS_SERVICE_BIN",
        str(REPO_ROOT / "target" / "debug" / "downloads-service.exe"),
    )
)
IFACE = "downloads.fpack/1"
CRED_CENTER = "c" * 64
CRED_EXPLORER = "b" * 64
CRED_WRONG = "e" * 64
BODY = bytes(range(256)) * 256  # 64 KiB
BODY_SHA256 = hashlib.sha256(BODY).hexdigest()


def resolve_tool_bin() -> Path:
    env_bin = os.environ.get("AUTO_UI_ACE_BIN") or os.environ.get("AUTO_UI_TOOL_BIN")
    if env_bin:
        p = Path(env_bin)
        if not p.is_file():
            raise FileNotFoundError(f"AUTO_UI_TOOL_BIN not found: {p}")
        return p
    if DEFAULT_TOOL.is_file():
        return DEFAULT_TOOL
    raise FileNotFoundError(f"auto-ui-tool.exe not found at {DEFAULT_TOOL}")


def resolve_auto_bin() -> Path:
    env_bin = os.environ.get("AUTO_BIN")
    if env_bin:
        p = Path(env_bin)
        if not p.is_file():
            raise FileNotFoundError(f"AUTO_BIN not found: {p}")
        return p
    if DEFAULT_AUTO.is_file():
        return DEFAULT_AUTO
    raise FileNotFoundError(f"auto.exe not found at {DEFAULT_AUTO}")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_json(
    port: int, method: str, path: str, body: dict | None = None, timeout: float = 4.0
) -> tuple[int, str]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = {"Content-Type": "application/json"} if data else {}
        conn.request(method, path, data, headers)
        resp = conn.getresponse()
        return resp.status, resp.read().decode("utf-8")
    finally:
        conn.close()


def wait_health(port: int, timeout: float = 6.0) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            status, raw = http_json(port, "GET", "/api/health", timeout=1.0)
            if status == 200:
                return json.loads(raw)
            last = raw
        except Exception as exc:  # noqa: BLE001
            last = repr(exc)
        time.sleep(0.03)
    raise RuntimeError(f"downloads-service on {port} did not become healthy: {last}")


class _OriginHandler(BaseHTTPRequestHandler):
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


def package_states(ev: dict, instance: int = 0) -> dict:
    sessions = ev.get("sessions") or []
    if not sessions:
        raise AssertionError("evidence missing sessions")
    st = sessions[0].get("package_states") or []
    if instance >= len(st):
        raise AssertionError(f"missing package_states[{instance}] (len={len(st)})")
    return dict(st[instance])


def select_task_actions(ev: dict, instance: int = 0) -> list[dict]:
    sessions = ev.get("sessions") or []
    if not sessions:
        raise AssertionError("evidence missing sessions")
    rows = sessions[0].get("package_actions") or []
    if instance >= len(rows):
        raise AssertionError(f"missing package_actions[{instance}] (len={len(rows)})")
    return [row for row in rows[instance] if "SelectTask" in str(row.get("message", ""))]


def run_ace_autoget(
    daemon_url: str,
    cred: str,
    target_dir: Path,
    *,
    engine: str = "ace",
    hold_ms: int = 6000,
    min_frames: int = 3,
) -> tuple[subprocess.CompletedProcess[str], dict | None]:
    tool = resolve_tool_bin()
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        ev_path = Path(tf.name)
    try:
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("DOWNLOADS_", "AUTO_GET_"))
        }
        if daemon_url:
            env["AUTO_GET_DAEMON"] = daemon_url
        if cred:
            env["DOWNLOADS_FP_CRED"] = cred
        env["DOWNLOADS_TARGET_DIR"] = str(target_dir)
        env["DOWNLOADS_OPEN_DIR_DRYRUN"] = "1"
        env["AUTO_UI_ENGINE"] = engine
        env["AUTO_UI_HOLD_MS"] = str(hold_ms)
        env["AUTO_UI_MIN_FRAMES"] = str(min_frames)
        env["AUTO_UI_EVIDENCE_PATH"] = str(ev_path)

        with tempfile.TemporaryFile(mode="w+b") as out_f, tempfile.TemporaryFile(
            mode="w+b"
        ) as err_f:
            proc = subprocess.run(
                [str(tool), "--internal-vm-exec-ace", str(APP_ENTRY)],
                cwd=str(REPO_ROOT),
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=out_f,
                stderr=err_f,
                timeout=60,
            )
            out_f.seek(0)
            err_f.seek(0)
            stdout = out_f.read().decode("utf-8", errors="replace")
            stderr = err_f.read().decode("utf-8", errors="replace")
        ev = None
        if ev_path.is_file() and ev_path.stat().st_size > 0:
            ev = json.loads(ev_path.read_text(encoding="utf-8"))
        return subprocess.CompletedProcess(proc.args, proc.returncode, stdout, stderr), ev
    finally:
        ev_path.unlink(missing_ok=True)


class AutoGetAceAcceptanceTests(unittest.TestCase):
    def _start_origin(self) -> tuple[ThreadingHTTPServer, str]:
        srv = ThreadingHTTPServer(("127.0.0.1", 0), _OriginHandler)
        t = threading.Thread(
            target=srv.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True
        )
        t.start()
        self.addCleanup(t.join)
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        port = srv.server_address[1]
        return srv, f"http://127.0.0.1:{port}/asset.bin"

    def _start_service(
        self, port: int, data_dir: Path, policy_path: Path
    ) -> subprocess.Popen:
        if not SERVICE_BIN.is_file():
            raise AssertionError(f"missing downloads-service.exe: {SERVICE_BIN}")
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("DOWNLOADS_", "AUTO_GET_"))
        }
        env.update(
            {
                "DOWNLOADS_HOSTED": "1",
                "DOWNLOADS_SERVICE_PORT": str(port),
                "DOWNLOADS_DATA_DIR": str(data_dir),
                "DOWNLOADS_POLICY": str(policy_path),
            }
        )
        proc = subprocess.Popen(
            [str(SERVICE_BIN)],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def _stop():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    proc.kill()

        self.addCleanup(_stop)
        wait_health(port)
        return proc

    def _wait_completed(self, port: int, cred: str, task_id: str) -> dict:
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline:
            st, raw = http_json(
                port,
                "POST",
                "/api/get",
                {"interface_version": IFACE, "cred": cred, "task_id": task_id},
            )
            if st == 200:
                task = json.loads(raw)["task"]
                if task["state"] == "completed":
                    return task
            time.sleep(0.03)
        raise AssertionError(f"task {task_id} did not complete within 6s")

    def test_01_ace_cold_boot_dual_consumers_and_restart_persistence(self) -> None:
        _, origin_url = self._start_origin()
        tmp = tempfile.TemporaryDirectory(prefix="autoget_a30_1_")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        data_dir = root / "data"
        dc_dir = root / "dc_downloads"
        exp_dir = root / "exp_downloads"
        data_dir.mkdir()
        dc_dir.mkdir()
        exp_dir.mkdir()
        policy_path = root / "policy.json"
        policy_path.write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "cred": CRED_CENTER,
                            "principal": "auto-get-center",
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
                            "dir_scopes": [str(dc_dir)],
                        },
                        {
                            "cred": CRED_EXPLORER,
                            "principal": "auto-explorer",
                            "source_app_id": "explorer",
                            "operations": ["submit", "get", "list", "receipt"],
                            "dir_scopes": [str(exp_dir)],
                        },
                    ]
                }
            ),
            encoding="utf-8",
        )
        svc_port = pick_free_port()
        svc = self._start_service(svc_port, data_dir, policy_path)
        daemon_url = f"http://127.0.0.1:{svc_port}"

        # Consumer 2 (auto-explorer) submits a task to the shared service.
        exp_target = exp_dir / "explorer-item.bin"
        st, raw = http_json(
            svc_port,
            "POST",
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_EXPLORER,
                "request_id": "a30-exp-1",
                "url": origin_url,
                "target": str(exp_target),
            },
        )
        self.assertEqual(st, 200, raw)
        tid_exp = json.loads(raw)["task"]["task_id"]
        self._wait_completed(svc_port, CRED_EXPLORER, tid_exp)

        # ACE cold boot: auto-get sees the shared service and explorer task.
        proc1, ev1 = run_ace_autoget(daemon_url, CRED_CENTER, dc_dir)
        self.assertEqual(
            proc1.returncode, 0, f"stdout={proc1.stdout}\nstderr={proc1.stderr}"
        )
        self.assertIsNotNone(ev1)
        st1 = package_states(ev1)
        self.assertTrue(
            st1.get("st_connected"),
            f"st1={st1}\nstdout={proc1.stdout}\nstderr={proc1.stderr}",
        )
        self.assertEqual(st1.get("st_error_msg"), "", st1)
        self.assertTrue(st1.get("st_has_selection"), st1)
        self.assertEqual(st1.get("st_selected_id"), tid_exp, st1)
        self.assertEqual(st1.get("st_sel_file_name"), "explorer-item.bin", st1)
        self.assertEqual(st1.get("st_sel_source_app_name"), "Explorer", st1)
        self.assertEqual(st1.get("st_sel_state"), "completed", st1)

        # Consumer 1 (auto-get-center) submits its own task to the same service.
        dc_target = dc_dir / "center-item.bin"
        st, raw = http_json(
            svc_port,
            "POST",
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_CENTER,
                "request_id": "a30-dc-1",
                "url": origin_url,
                "target": str(dc_target),
            },
        )
        self.assertEqual(st, 200, raw)
        tid_dc = json.loads(raw)["task"]["task_id"]
        self._wait_completed(svc_port, CRED_CENTER, tid_dc)

        self.assertEqual(hashlib.sha256(exp_target.read_bytes()).hexdigest(), BODY_SHA256)
        self.assertEqual(hashlib.sha256(dc_target.read_bytes()).hexdigest(), BODY_SHA256)

        for cred, tid in ((CRED_EXPLORER, tid_exp), (CRED_CENTER, tid_dc)):
            st, r_raw = http_json(
                svc_port,
                "POST",
                "/api/receipt",
                {"interface_version": IFACE, "cred": cred, "task_id": tid},
            )
            self.assertEqual(st, 200, r_raw)
            r_doc = json.loads(r_raw)
            self.assertTrue(r_doc.get("ok"), r_doc)

        # Restart downloads-service on the same data_dir and relaunch ACE auto-get.
        svc.terminate()
        svc.wait(timeout=5)
        self._start_service(svc_port, data_dir, policy_path)

        proc2, ev2 = run_ace_autoget(daemon_url, CRED_CENTER, dc_dir)
        self.assertEqual(
            proc2.returncode, 0, f"stdout={proc2.stdout}\nstderr={proc2.stderr}"
        )
        self.assertIsNotNone(ev2)
        st2 = package_states(ev2)
        self.assertTrue(st2.get("st_connected"), st2)
        self.assertEqual(st2.get("st_error_msg"), "", st2)
        self.assertTrue(st2.get("st_has_selection"), st2)
        self.assertIn(st2.get("st_selected_id"), (tid_exp, tid_dc), st2)
        self.assertIn(
            st2.get("st_sel_file_name"), ("explorer-item.bin", "center-item.bin"), st2
        )
        self.assertEqual(st2.get("st_sel_state"), "completed", st2)
        actions1 = select_task_actions(ev1)
        actions2 = select_task_actions(ev2)
        self.assertGreater(
            len(actions2),
            len(actions1),
            f"actions1={actions1} actions2={actions2}",
        )
        st_list, raw_list = http_json(
            svc_port,
            "POST",
            "/api/list",
            {"interface_version": IFACE, "cred": CRED_CENTER, "scope": "global"},
        )
        self.assertEqual(st_list, 200, raw_list)
        restarted_ids = {t["task_id"] for t in json.loads(raw_list)["tasks"]}
        self.assertIn(tid_exp, restarted_ids, raw_list)
        self.assertIn(tid_dc, restarted_ids, raw_list)
        for tid in (tid_exp, tid_dc):
            st, r_raw = http_json(
                svc_port,
                "POST",
                "/api/receipt",
                {"interface_version": IFACE, "cred": CRED_CENTER, "task_id": tid},
            )
            self.assertEqual(st, 200, r_raw)
            self.assertTrue(json.loads(r_raw).get("ok"), r_raw)

    def test_02_wrong_principal_and_credential_rejected(self) -> None:
        _, origin_url = self._start_origin()
        tmp = tempfile.TemporaryDirectory(prefix="autoget_a30_2_")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        data_dir = root / "data"
        dc_dir = root / "dc_downloads"
        exp_dir = root / "exp_downloads"
        data_dir.mkdir()
        dc_dir.mkdir()
        exp_dir.mkdir()
        policy_path = root / "policy.json"
        policy_path.write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "cred": CRED_CENTER,
                            "principal": "auto-get-center",
                            "source_app_id": "auto-get",
                            "operations": ["submit", "get", "list", "receipt"],
                            "global_operations": ["list", "get", "receipt"],
                            "dir_scopes": [str(dc_dir)],
                        },
                        {
                            "cred": CRED_EXPLORER,
                            "principal": "auto-explorer",
                            "source_app_id": "explorer",
                            "operations": ["submit", "get", "list"],
                            "dir_scopes": [str(exp_dir)],
                        },
                    ]
                }
            ),
            encoding="utf-8",
        )
        svc_port = pick_free_port()
        self._start_service(svc_port, data_dir, policy_path)
        daemon_url = f"http://127.0.0.1:{svc_port}"

        # Wrong credential cannot submit or list.
        st_sub, raw_sub = http_json(
            svc_port,
            "POST",
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_WRONG,
                "request_id": "a30-bad-1",
                "url": origin_url,
                "target": str(dc_dir / "bad.bin"),
            },
        )
        doc_sub = json.loads(raw_sub)
        self.assertTrue(st_sub >= 400 or not doc_sub.get("ok"), raw_sub)

        # Wrong dir_scope for auto-explorer principal is rejected.
        st_scope, raw_scope = http_json(
            svc_port,
            "POST",
            "/api/submit",
            {
                "interface_version": IFACE,
                "cred": CRED_EXPLORER,
                "request_id": "a30-bad-2",
                "url": origin_url,
                "target": str(dc_dir / "escape.bin"),
            },
        )
        doc_scope = json.loads(raw_scope)
        self.assertTrue(st_scope >= 400 or not doc_scope.get("ok"), raw_scope)

        # ACE UI with wrong credential fails gracefully and leaves zero tasks.
        proc, ev = run_ace_autoget(daemon_url, CRED_WRONG, dc_dir)
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}")
        self.assertIsNotNone(ev)
        st = package_states(ev)
        self.assertFalse(st.get("st_connected"), st)
        self.assertFalse(st.get("st_has_selection"), st)
        self.assertEqual(st.get("st_selected_id"), "", st)
        self.assertTrue(bool(st.get("st_error_msg")), st)
        self.assertNotIn(CRED_WRONG, st.get("st_error_msg", ""), st)

        st_list, raw_list = http_json(
            svc_port,
            "POST",
            "/api/list",
            {"interface_version": IFACE, "cred": CRED_CENTER, "scope": "global"},
        )
        self.assertEqual(st_list, 200, raw_list)
        self.assertEqual(json.loads(raw_list)["tasks"], [], raw_list)

    def test_03_hosting_contract_and_existing_modes_preserved(self) -> None:
        env = os.environ.copy()
        env["AUTO_BIN"] = str(resolve_auto_bin())
        env["DOWNLOADS_SERVICE_BIN"] = str(SERVICE_BIN)
        with tempfile.TemporaryFile(mode="w+b") as out_f, tempfile.TemporaryFile(
            mode="w+b"
        ) as err_f:
            proc = subprocess.run(
                ["python", "tests/test_hosting.py", "-v"],
                cwd=str(REPO_ROOT),
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=out_f,
                stderr=err_f,
                timeout=90,
            )
            out_f.seek(0)
            err_f.seek(0)
            stdout = out_f.read().decode("utf-8", errors="replace")
            stderr = err_f.read().decode("utf-8", errors="replace")
        self.assertEqual(proc.returncode, 0, f"stdout={stdout}\nstderr={stderr}")
        self.assertIn("failed=0", stdout)

    def test_04_vm_engine_negative_refusal(self) -> None:
        with tempfile.TemporaryDirectory(prefix="autoget_a30_vm_") as tmp:
            proc, _ = run_ace_autoget("", "", Path(tmp), engine="vm", hold_ms=1000, min_frames=1)
            self.assertNotEqual(proc.returncode, 0)


if __name__ == "__main__":
    unittest.main()
