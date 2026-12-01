#!/usr/bin/env python3
"""PLAN-008 V-05: the real Windows download-center entry for BitTorrent.

Uses the actual VM front door (`auto.exe service --server vm`) and the built
Vue bundle, so the proxy layer (`dc_torrent_import` / `dc_torrent_manifest` /
`dc_torrent_select`) is exercised as the desktop does, not imitated.

  python test_bittorrent_desktop.py [engine] [auto.exe]
"""
import base64
import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bt_fixture as bt  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
SERVICE = Path(os.environ.get("DOWNLOADS_SERVICE_BIN", ROOT / "target/debug/downloads-service.exe"))
ENGINE = Path(
    os.environ.get(
        "AUTO_GET_BT_ENGINE",
        "D:/autostack/plan-artifacts/plan-008/t01/engine/aria2-1.37.0-win-64bit-build1/aria2c.exe",
    )
)
AUTO_BIN = Path(os.environ.get("AUTO_BIN", "D:/autostack/auto-man/target/debug/auto.exe"))
IFACE = "downloads.fpack/1"
CRED = "a" * 64


def pick_free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_http_ready(port, path, timeout=60.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
            connection.request("GET", path)
            if connection.getresponse().status < 500:
                connection.close()
                return
            connection.close()
        except OSError:
            pass
        time.sleep(0.05)
    raise RuntimeError(f"{path} never answered on {port}")


def unwrap(raw):
    """The VM front door may double-encode: peel JSON string layers until an
    object comes out. A plain string reply stays a string."""
    value = json.loads(raw)
    while isinstance(value, str):
        try:
            value = json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def post_json(port, path, body):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    try:
        connection.request(
            "POST", path, json.dumps(body), {"Content-Type": "application/json"}
        )
        response = connection.getresponse()
        return response.status, unwrap(response.read())
    finally:
        connection.close()


def get_json(port, path):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    try:
        connection.request("GET", path)
        response = connection.getresponse()
        return response.status, unwrap(response.read())
    finally:
        connection.close()


def sha256_of(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


class DesktopBtTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for label, path in (("downloads-service", SERVICE), ("engine", ENGINE), ("auto.exe", AUTO_BIN)):
            if not path.exists():
                raise RuntimeError(f"missing prerequisite ({label}): {path}")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data_dir = self.root / "data"
        self.out = self.root / "downloads"
        for directory in (self.data_dir, self.out):
            directory.mkdir(parents=True, exist_ok=True)

        self.policy_path = self.root / "policy.json"
        self.policy_path.write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "cred": CRED,
                            "principal": "desktop-center",
                            "source_app_id": "auto-get",
                            "operations": [
                                "submit",
                                "get",
                                "list",
                                "pause",
                                "resume",
                                "cancel",
                                "retry",
                                "receipt",
                                "sources",
                            ],
                            "global_operations": [
                                "submit",
                                "get",
                                "list",
                                "pause",
                                "resume",
                                "cancel",
                                "retry",
                                "receipt",
                                "sources",
                            ],
                            "dir_scopes": [str(self.out)],
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )

        self.torrent = bt.TorrentFixture(
            self.root,
            "desktop-multi",
            [
                ("part one/movie.bin", bt.deterministic_bytes("m1", 90 * 1024)),
                ("part one/notes.txt", bt.deterministic_bytes("n2", 5 * 1024)),
            ],
            single=False,
        )
        swarm = self.root / "swarm"
        swarm.mkdir()
        self.tracker, self.seeders, self.torrents = bt.start_swarm(ENGINE, [self.torrent], swarm)
        self.addCleanup(self._stop_swarm)
        self.procs = []
        self.addCleanup(self._stop_all)

    def _stop_swarm(self):
        for seeder in self.seeders:
            seeder.stop()
        self.tracker.close()

    def _stop_all(self):
        for proc in reversed(self.procs):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
        self.procs.clear()

    def start_stack(self):
        port_file = self.root / "svc-port.txt"
        service = subprocess.Popen(
            [
                str(SERVICE),
                "--data-dir",
                str(self.data_dir),
                "--policy",
                str(self.policy_path),
                "--bind",
                "127.0.0.1:0",
                "--bt-engine",
                str(ENGINE),
                "--bt-stop-timeout",
                "20",
                "--port-file",
                str(port_file),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.procs.append(service)
        line = service.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        service_port = int(line.rsplit(":", 1)[1])

        proxy_port = pick_free_port()
        env = {
            **os.environ,
            "AUTO_HTTP_PORT": str(proxy_port),
            "DOWNLOADS_SERVICE_URL": f"http://127.0.0.1:{service_port}",
            "DOWNLOADS_FP_CRED": CRED,
            "DOWNLOADS_TARGET_DIR": str(self.out),
            "DOWNLOADS_OPEN_DIR_DRYRUN": "1",
        }
        proxy_log = open(self.root / "proxy.log", "wb")
        self.addCleanup(proxy_log.close)
        proxy = subprocess.Popen(
            [str(AUTO_BIN), "service", "--server", "vm", "-B", str(proxy_port)],
            cwd=str(ROOT),
            env=env,
            stdout=proxy_log,
            stderr=subprocess.STDOUT,
        )
        self.procs.append(proxy)
        wait_http_ready(proxy_port, "/api/dc/health")
        return proxy_port

    def wait_task(self, port, task_id, wanted, timeout=120.0):
        """Poll the center's own snapshot: the VM front door serves one request
        at a time, so a per-task route would block behind the queue it reports."""
        deadline = time.monotonic() + timeout
        task = None
        while time.monotonic() < deadline:
            status, body = post_json(
                port,
                "/api/dc/snapshot",
                {"source_app_id": "all", "status_tab": "all", "query": "", "cursor": 0, "limit": 50},
            )
            self.assertEqual(status, 200, body)
            listing = body["list_raw"]
            if isinstance(listing, str):
                listing = unwrap(listing)
            for item in listing.get("tasks", []):
                if item["task_id"] == task_id:
                    task = item
                    break
            if task is not None and task["state"] in wanted:
                return task
            time.sleep(0.2)
        self.fail(f"task {task_id} never reached {wanted}: {task}")

    def test_v05_desktop_imports_selects_and_locates_a_torrent(self):
        proxy = self.start_stack()

        # Health advertises the engine so the center can show the entry.
        status, health = get_json(proxy, "/api/dc/health")
        self.assertEqual(status, 200, health)
        self.assertTrue(health["capabilities"]["bittorrent"]["protocol"].startswith("autoget.torrent/"))

        # Importing by path: the proxy reads the file and sends its bytes.
        st, imported = post_json(
            proxy,
            "/api/dc/torrent_import",
            {
                "request_id": "desk-1",
                "kind": "torrent",
                "payload": str(self.torrents[self.torrent.name]),
                "target_dir": str(self.out),
            },
        )
        self.assertEqual(st, 200, imported)
        task = imported["task"]
        self.assertEqual(task["state"], "awaiting_selection")
        task_id = task["task_id"]
        self.assertEqual(task["torrent_info_hash"], self.torrent.info_hash)
        self.assertEqual(list(self.out.iterdir()), [])

        # The manifest the selection panel shows.
        st, view = post_json(proxy, "/api/dc/torrent_manifest", {"task_id": task_id})
        self.assertEqual(st, 200, view)
        manifest = view["manifest"]
        self.assertEqual(manifest["name"], self.torrent.name)
        self.assertEqual(
            [(f["index"], f["path"], f["length"]) for f in manifest["files"]],
            [(1, "part one/movie.bin", 90 * 1024), (2, "part one/notes.txt", 5 * 1024)],
        )

        # A partial selection, confirmed through the same door.
        st, picked = post_json(
            proxy, "/api/dc/torrent_select", {"task_id": task_id, "files_csv": "1"}
        )
        self.assertEqual(st, 200, picked)
        self.assertEqual(picked["task"]["state"], "queued")
        self.assertEqual(picked["task"]["torrent_selected"], [1])

        done = self.wait_task(proxy, task_id, {"completed", "failed"})
        self.assertEqual((done["state"], done["error_code"]), ("completed", None), done)
        published = self.out / self.torrent.name / "part one/movie.bin"
        self.assertTrue(published.is_file(), list(self.out.rglob("*")))
        self.assertEqual(
            sha256_of(published), self.torrent.expected([1])["part one/movie.bin"]["sha256"]
        )
        self.assertFalse((self.out / self.torrent.name / "part one/notes.txt").exists())

        # The completed task is locatable through the existing open-dir entry.
        # A multi-file task's target is the directory it published into, so the
        # entry selects the directory that holds the chosen file.
        st, located = post_json(proxy, "/api/dc/open_dir", {"task_id": task_id})
        self.assertEqual(st, 200, located)
        self.assertTrue(located.get("dry_run"), located)
        # The service reports its canonicalised target. On Windows that is a
        # verbatim path (`\\?\C:\...`), the same location as the plain spelling
        # this test built; compare resolved locations, not spellings.
        raw_path = str(located["path"])
        if raw_path.startswith("\\\\?\\"):
            raw_path = raw_path[4:]
        reported = Path(raw_path)
        self.assertEqual(reported.resolve(), (self.out / self.torrent.name).resolve())
        self.assertEqual(published.parent.parent.resolve(), reported.resolve())

    def test_v05_desktop_magnet_needs_metadata_then_selects(self):
        proxy = self.start_stack()
        magnet = (
            f"magnet:?xt=urn:btih:{self.torrent.info_hash}"
            f"&dn={self.torrent.name}&tr={self.tracker.announce}"
        )
        st, imported = post_json(
            proxy,
            "/api/dc/torrent_import",
            {
                "request_id": "desk-magnet",
                "kind": "magnet",
                "payload": magnet,
                "target_dir": str(self.out),
            },
        )
        self.assertEqual(st, 200, imported)
        task_id = imported["task"]["task_id"]
        parked = self.wait_task(proxy, task_id, {"awaiting_selection", "failed"}, timeout=120)
        self.assertEqual(parked["state"], "awaiting_selection", parked)
        st, view = post_json(proxy, "/api/dc/torrent_manifest", {"task_id": task_id})
        self.assertEqual(st, 200, view)
        self.assertEqual(view["manifest"]["info_hash"], self.torrent.info_hash)
        self.assertEqual(list(self.out.iterdir()), [])

        st, picked = post_json(
            proxy, "/api/dc/torrent_select", {"task_id": task_id, "files_csv": "1,2"}
        )
        self.assertEqual(st, 200, picked)
        done = self.wait_task(proxy, task_id, {"completed", "failed"})
        self.assertEqual((done["state"], done["error_code"]), ("completed", None), done)
        for relative, expected in self.torrent.expected().items():
            published = self.out / self.torrent.name / relative
            self.assertTrue(published.is_file(), relative)
            self.assertEqual(sha256_of(published), expected["sha256"], relative)

    def test_v05_center_refuses_a_missing_torrent_path(self):
        proxy = self.start_stack()
        st, body = post_json(
            proxy,
            "/api/dc/torrent_import",
            {
                "request_id": "desk-missing",
                "kind": "torrent",
                "payload": str(self.root / "nope.torrent"),
                "target_dir": str(self.out),
            },
        )
        self.assertEqual((st, body["error"]), (200, "invalid_request"), body)
        self.assertEqual(list(self.out.iterdir()), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
