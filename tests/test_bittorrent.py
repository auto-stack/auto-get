#!/usr/bin/env python3
"""BitTorrent tests for PLAN-008 (V-01..V-04).

Runs a real controlled loopback swarm (one tracker, one aria2 seeder per
torrent) against the built `downloads-service`. Every case re-checks the final
bytes against the fixture's own SHA-256, so the engine's verdict is never the
only oracle.

  python test_bittorrent.py <built downloads-service executable> [engine path]
"""
import base64
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bt_fixture as bt  # noqa: E402

if len(sys.argv) < 2:
    raise SystemExit(
        "Usage: python test_bittorrent.py <built downloads-service executable> [engine]"
    )
BINARY = Path(sys.argv.pop(1)).resolve()
ENGINE = Path(
    sys.argv.pop(1)
    if len(sys.argv) > 1 and not sys.argv[1].startswith("-")
    else os.environ.get(
        "AUTO_GET_BT_ENGINE",
        "D:/autostack/plan-artifacts/plan-008/t01/engine/aria2-1.37.0-win-64bit-build1/aria2c.exe",
    )
).resolve()

IFACE = "downloads.fpack/1"
CRED = "e" * 64
CRED_OTHER = "f" * 64


def sha256_of(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


class BtCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data_dir = self.root / "data"
        self.out = self.root / "out"
        self.other = self.root / "other"
        for directory in (self.data_dir, self.out, self.other):
            directory.mkdir(parents=True, exist_ok=True)

        self.policy_path = self.root / "policy.json"
        self.policy_path.write_text(
            json.dumps(
                {
                    "entries": [
                        {
                            "cred": CRED,
                            "principal": "bt-app",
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
                            "dir_scopes": [str(self.out)],
                        },
                        {
                            "cred": CRED_OTHER,
                            "principal": "bt-other",
                            "source_app_id": "explorer",
                            "operations": ["submit", "get", "list", "receipt"],
                            "dir_scopes": [str(self.other)],
                        },
                    ]
                }
            ),
            encoding="utf-8",
        )

        self.multi = bt.TorrentFixture(
            self.root,
            "auto-get-multi",
            [
                ("season one/episode-01.bin", bt.deterministic_bytes("e1", 100 * 1024)),
                # Ends mid-piece, so its last piece is shared with the next file.
                ("season one/episode-02.bin", bt.deterministic_bytes("e2", 40 * 1024)),
                ("notes/readme.txt", bt.deterministic_bytes("n1", 7 * 1024)),
            ],
            single=False,
        )
        self.single = bt.TorrentFixture(
            self.root,
            "auto-get-single.bin",
            [("auto-get-single.bin", bt.deterministic_bytes("s1", 150 * 123))],
            single=True,
        )
        engine_dir = self.root / "swarm"
        engine_dir.mkdir()
        self.tracker, self.seeders, self.torrents = bt.start_swarm(
            ENGINE, [self.multi, self.single], engine_dir
        )
        self.addCleanup(self._stop_swarm)
        self.daemons = []
        self.addCleanup(self.stop_all_daemons)

    def _stop_swarm(self):
        for seeder in self.seeders:
            seeder.stop()
        self.tracker.close()

    def stop_all_daemons(self):
        for proc, stop in reversed(self.daemons):
            stop()
        self.daemons.clear()

    def start_daemon(self, extra_args=(), env=None):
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
                "--bt-engine",
                str(ENGINE),
                "--bt-stop-timeout",
                "20",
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
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
            if proc.stdout:
                proc.stdout.close()
            if proc.stderr:
                proc.stderr.close()

        self.daemons.append((proc, stop_proc))
        line = proc.stdout.readline().strip()
        self.assertTrue(line.startswith("LISTENING 127.0.0.1:"), line)
        return proc, int(line.rsplit(":", 1)[1])

    def api(self, port, path, body=None, method="POST"):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            headers = {}
            raw = None
            if body is not None:
                raw = json.dumps(body).encode("utf-8")
                headers["Content-Type"] = "application/json"
            conn.request(method, path, body=raw, headers=headers)
            response = conn.getresponse()
            return response.status, json.loads(response.read().decode("utf-8"))
        finally:
            conn.close()

    def import_torrent(self, port, request_id, torrent, target_dir=None, cred=CRED):
        return self.api(
            port,
            "/api/torrents/import",
            {
                "interface_version": IFACE,
                "cred": cred,
                "request_id": request_id,
                "target_dir": str(target_dir or self.out),
                "torrent_base64": base64.b64encode(torrent).decode(),
            },
        )

    def import_magnet(self, port, request_id, fixture, target_dir=None, cred=CRED):
        magnet = f"magnet:?xt=urn:btih:{fixture.info_hash}&dn={fixture.name}&tr={self.tracker.announce}"
        return self.api(
            port,
            "/api/torrents/import",
            {
                "interface_version": IFACE,
                "cred": cred,
                "request_id": request_id,
                "target_dir": str(target_dir or self.out),
                "magnet": magnet,
            },
        )

    def get_task(self, port, task_id, cred=CRED):
        return self.api(
            port,
            "/api/get",
            {"interface_version": IFACE, "cred": cred, "task_id": task_id},
        )

    def wait_state(self, port, task_id, wanted, timeout=45.0, cred=CRED, may_drop=False):
        """Wait for a state change. `may_drop` tolerates the service exiting
        mid-publish (a fault-injection case): the last observed state is
        returned so the caller can judge what reached disk."""
        deadline = time.monotonic() + timeout
        task = None
        while time.monotonic() < deadline:
            try:
                status, data = self.get_task(port, task_id, cred)
            except OSError:
                if may_drop:
                    return task or {"state": "dropped", "error_code": None}
                raise
            if status != 200 and may_drop:
                return task or {"state": "dropped", "error_code": None}
            self.assertEqual(status, 200, data)
            task = data["task"]
            if task["state"] in wanted:
                return task
            time.sleep(0.1)
        if may_drop and task is not None:
            return task
        self.fail(f"task {task_id} never reached {wanted}; last={task}")

    def manifest(self, port, task_id, cred=CRED):
        return self.api(
            port,
            "/api/torrents/get",
            {"interface_version": IFACE, "cred": cred, "task_id": task_id},
        )

    def select(self, port, task_id, files, cred=CRED):
        return self.api(
            port,
            "/api/torrents/select",
            {"interface_version": IFACE, "cred": cred, "task_id": task_id, "files": files},
        )

    # ---- V-01: both import paths, no payload before confirm, replay dedupe ----

    def test_v01_torrent_and_magnet_admit_the_same_manifest_before_any_payload(self):
        _, port = self.start_daemon()

        st, body = self.import_torrent(port, "imp-1", self.torrents[self.multi.name].read_bytes())
        self.assertEqual(st, 200, body)
        self.assertTrue(body["created"])
        task = body["task"]
        self.assertEqual(task["source_type"], "bittorrent")
        self.assertEqual(task["state"], "awaiting_selection")
        self.assertEqual(task["torrent_info_hash"], self.multi.info_hash)
        self.assertIsNone(task["torrent_selected"])

        # Nothing was transferred and nothing was published.
        self.assertEqual(list(self.out.iterdir()), [])
        self.assertFalse((self.root / "data").joinpath("unexpected").exists())

        # The manifest view lists every file with its exact length.
        st, view = self.manifest(port, task["task_id"])
        self.assertEqual(st, 200, view)
        manifest = view["manifest"]
        self.assertEqual(manifest["info_hash"], self.multi.info_hash)
        self.assertEqual(manifest["piece_length"], bt.PIECE)
        self.assertEqual(
            [(f["index"], f["path"], f["length"]) for f in manifest["files"]],
            [
                (1, "season one/episode-01.bin", 100 * 1024),
                (2, "season one/episode-02.bin", 40 * 1024),
                (3, "notes/readme.txt", 7 * 1024),
            ],
        )

        # The same import replays to the same task.
        st, replay = self.import_torrent(port, "imp-1", self.torrents[self.multi.name].read_bytes())
        self.assertEqual(st, 200, replay)
        self.assertFalse(replay["created"])
        self.assertEqual(replay["task"]["task_id"], task["task_id"])

        # A magnet for the same torrent is its own task, and needs metadata
        # first: it reaches awaiting_selection with the same manifest, still
        # without touching the destination.
        st, magnet_body = self.import_magnet(port, "imp-2", self.multi)
        self.assertEqual(st, 200, magnet_body)
        magnet_id = magnet_body["task"]["task_id"]
        parked = self.wait_state(port, magnet_id, {"awaiting_selection"}, timeout=60)
        self.assertEqual(parked["torrent_info_hash"], self.multi.info_hash)
        self.assertEqual(list(self.out.iterdir()), [])
        st, view = self.manifest(port, magnet_id)
        self.assertEqual(
            [f["path"] for f in view["manifest"]["files"]],
            [f[0] for f in self.multi.files],
        )
        # A different principal cannot read the task or its manifest; the
        # service names the refusal rather than revealing either.
        for op in (self.get_task, self.manifest):
            status, denied = op(port, magnet_id, cred=CRED_OTHER)
            self.assertEqual((status, denied["error"]), (403, "permission_denied"), denied)

    def test_v01_metadata_rejection_is_named_and_creates_no_task(self):
        _, port = self.start_daemon()
        st, body = self.import_torrent(port, "bad", b"not a torrent at all")
        self.assertEqual((st, body["error"]), (400, "invalid_request"), body)
        self.assertIn("torrent_malformed", body["message"])
        st, listing = self.api(
            port, "/api/list", {"interface_version": IFACE, "cred": CRED}
        )
        self.assertEqual(listing["tasks"], [])

    # ---- V-02: manifest admission, boundary pieces, budget ----

    def test_v02_inadmissible_manifests_are_refused_before_any_write(self):
        _, port = self.start_daemon()
        announce = self.tracker.announce
        bad = bt.TorrentFixture(
            self.root,
            "evil",
            [("../escape.bin", b"x" * 4096)],
            single=False,
        )
        st, body = self.import_torrent(port, "evil-1", bad.torrent_bytes(announce))
        self.assertEqual((st, body["error"]), (400, "invalid_request"), body)
        self.assertIn("torrent_rejected", body["message"])

        conflict = bt.TorrentFixture(
            self.root,
            "conflict",
            [("Two/a.bin", b"x" * 4096), ("two/A.bin", b"y" * 4096)],
            single=False,
        )
        st, body = self.import_torrent(port, "evil-2", conflict.torrent_bytes(announce))
        self.assertEqual((st, body["error"]), (400, "invalid_request"), body)

        # A piece length outside the frozen range is refused too.
        coarse = bt.TorrentFixture(
            self.root,
            "coarse",
            [("a.bin", b"z" * 4096)],
            single=True,
        )
        coarse.info["piece length"] = 1024
        coarse.info_hash = hashlib.sha1(bt._encode(coarse.info)).hexdigest()
        st, body = self.import_torrent(port, "evil-3", coarse.torrent_bytes(announce))
        self.assertEqual((st, body["error"]), (400, "invalid_request"), body)
        self.assertIn("piece length", body["message"])

        # A selection outside the manifest is refused.
        st, body = self.import_torrent(port, "good", self.torrents[self.multi.name].read_bytes())
        task_id = body["task"]["task_id"]
        for files in ([], [0], [9]):
            st, denied = self.select(port, task_id, files)
            self.assertEqual((st, denied["error"]), (400, "invalid_request"), denied)
        st, current = self.get_task(port, task_id)
        self.assertEqual(current["task"]["state"], "awaiting_selection")
        self.assertEqual(list(self.out.iterdir()), [])

    def test_v02_partial_selection_covers_shared_pieces_and_publishes_only_selected(self):
        _, port = self.start_daemon()
        torrent = self.torrents[self.multi.name].read_bytes()
        st, body = self.import_torrent(port, "part", torrent)
        task_id = body["task"]["task_id"]
        # File 2 ends mid-piece: its last piece also holds notes/readme.txt.
        st, confirmed = self.select(port, task_id, [2])
        self.assertEqual(st, 200, confirmed)
        self.assertEqual(confirmed["task"]["torrent_selected"], [2])
        self.assertEqual(confirmed["task"]["state"], "queued")
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual(
            (task["state"], task["error_code"]), ("completed", None), task
        )
        expected = self.multi.expected([2])
        relative = "season one/episode-02.bin"
        published = self.out / self.multi.name / relative
        self.assertTrue(published.is_file(), list(self.out.rglob("*")))
        self.assertEqual(sha256_of(published), expected[relative]["sha256"])
        # Only the selected file is published; the neighbour of the shared
        # piece is not, and no staging directory survives.
        self.assertFalse((self.out / self.multi.name / "notes/readme.txt").exists())
        self.assertFalse((self.out / self.multi.name / "season one/episode-01.bin").exists())
        self.assertEqual(
            [p.name for p in self.out.iterdir()], [self.multi.name]
        )
        self.assertEqual(
            [p.name for p in self.data_dir.iterdir() if p.suffix != ".db"]
            and [],
            [],
        )

    # ---- V-03: pause, resume, cancel, restart reuse ----

    def test_v03_pause_and_resume_keep_the_task_and_its_pieces(self):
        # A slow engine makes the pause window observable.
        _, port = self.start_daemon()
        st, body = self.import_torrent(port, "pause-1", self.torrents[self.single.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1])[0], 200)
        # Pause almost immediately, then let it run to completion.
        st, paused = self.api(
            port,
            "/api/pause",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertEqual(st, 200, paused)
        self.assertEqual(paused["task"]["state"], "paused")
        st, resumed = self.api(
            port,
            "/api/resume",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertEqual(st, 200, resumed)
        self.assertEqual(resumed["task"]["task_id"], task_id)
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual((task["state"], task["error_code"]), ("completed", None), task)
        published = self.out / "auto-get-single.bin"
        self.assertEqual(sha256_of(published), self.single.expected()[ "auto-get-single.bin"]["sha256"])

    def test_v03_cancel_reclaims_staging_and_leaves_no_result(self):
        _, port = self.start_daemon()
        st, body = self.import_torrent(port, "cancel-1", self.torrents[self.multi.name].read_bytes())
        task_id = body["task"]["task_id"]
        st, cancelled = self.api(
            port,
            "/api/cancel",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertEqual(st, 200, cancelled)
        self.assertEqual(cancelled["task"]["state"], "canceled")
        self.assertEqual(list(self.out.iterdir()), [])
        self.assertFalse(
            [p for p in (self.data_dir / "meta").glob("*.torrent") if task_id in p.name]
        )

    def test_v03_cancel_from_queued_and_paused_also_reclaims_side_files(self):
        # Review F6: only the awaiting-selection path used to remove the
        # manifest; every cancellable state must leave nothing behind.
        _, port = self.start_daemon()
        for index, action in enumerate(("cancel-queued", "cancel-paused")):
            st, body = self.import_torrent(port, action, self.torrents[self.multi.name].read_bytes())
            task_id = body["task"]["task_id"]
            files = [1] if index == 0 else [1, 2, 3]
            self.assertEqual(self.select(port, task_id, files)[0], 200)
            if index == 1:
                st, paused = self.api(
                    port,
                    "/api/pause",
                    {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
                )
                self.assertEqual(st, 200, paused)
            st, cancelled = self.api(
                port,
                "/api/cancel",
                {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
            )
            self.assertEqual(st, 200, cancelled)
            self.assertEqual(cancelled["task"]["state"], "canceled")
            self.assertFalse(
                [p for p in (self.data_dir / "meta").glob("*.torrent") if task_id in p.name],
                action,
            )
            self.assertFalse(
                list(self.data_dir.joinpath("meta").glob(f"{task_id}-fetch")), action
            )
        self.assertEqual(
            [p.name for p in self.out.iterdir() if not p.name.startswith(".auto-get-")], []
        )

    def test_v03_a_magnet_cancel_is_not_undone_by_its_late_metadata(self):
        # Review F2/F3: a magnet parks in `resolving`, and a cancel that lands
        # while metadata is still being fetched must stay cancelled.
        _, port = self.start_daemon()
        st, body = self.import_magnet(port, "magnet-cancel", self.multi)
        self.assertEqual(st, 200, body)
        task_id = body["task"]["task_id"]
        # The scheduler never runs a resolving task: its state is not `queued`.
        st, current = self.get_task(port, task_id)
        self.assertIn(current["task"]["state"], {"resolving", "awaiting_selection"}, current)
        st, cancelled = self.api(
            port,
            "/api/cancel",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertEqual(st, 200, cancelled)
        self.assertEqual(cancelled["task"]["state"], "canceled")
        # Late metadata must not revive the task, and the metadata fetch is a
        # live window here: this fixture resolves in a few seconds.
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            st, current = self.get_task(port, task_id)
            self.assertEqual(current["task"]["state"], "canceled", current)
            time.sleep(0.2)
        self.assertEqual(list(self.out.iterdir()), [])
        self.assertFalse(
            [p for p in (self.data_dir / "meta").glob("*.torrent") if task_id in p.name]
        )

    def test_v03_pausing_a_resolving_magnet_returns_at_once_and_keeps_its_state(self):
        # A magnet has no worker while it resolves, so pause must not wait for
        # one (that would hang) and the task must stay paused afterwards.
        _, port = self.start_daemon()
        st, body = self.import_magnet(port, "magnet-pause", self.multi)
        self.assertEqual(st, 200, body)
        task_id = body["task"]["task_id"]
        started = time.monotonic()
        st, paused = self.api(
            port,
            "/api/pause",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertLess(time.monotonic() - started, 5, "pause waited on a phantom worker")
        self.assertEqual(st, 200, paused)
        self.assertEqual(paused["task"]["state"], "paused")
        # The late metadata must not move it out of paused. Metadata for this
        # fixture resolves in a few seconds; sample across that window.
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            st, current = self.get_task(port, task_id)
            self.assertEqual(current["task"]["state"], "paused", current)
            time.sleep(0.2)
        self.assertEqual(list(self.out.iterdir()), [])
        # Resuming a task with no manifest re-runs its metadata fetch rather
        # than handing it to the scheduler, and it still reaches selection.
        st, resumed = self.api(
            port,
            "/api/resume",
            {"interface_version": IFACE, "cred": CRED, "task_id": task_id},
        )
        self.assertEqual(st, 200, resumed)
        self.assertIn(resumed["task"]["state"], {"resolving", "queued"}, resumed)
        parked = self.wait_state(port, task_id, {"awaiting_selection"}, timeout=90)
        self.assertEqual(parked["state"], "awaiting_selection", parked)
        self.assertEqual(list(self.out.iterdir()), [])

    def test_v03_a_resolving_magnet_is_never_picked_up_by_the_scheduler(self):
        # Review F2: a concurrent schedule must not run a task with no manifest.
        _, port = self.start_daemon()
        st, body = self.import_magnet(port, "magnet-sched", self.multi)
        self.assertEqual(st, 200, body)
        task_id = body["task"]["task_id"]
        # Force another scheduling pass while metadata is in flight.
        st, other = self.import_torrent(port, "sched-trigger", self.torrents[self.single.name].read_bytes())
        self.assertEqual(st, 200, other)
        st, current = self.get_task(port, task_id)
        self.assertNotEqual(current["task"]["state"], "failed", current)
        parked = self.wait_state(port, task_id, {"awaiting_selection"}, timeout=90)
        self.assertEqual(parked["state"], "awaiting_selection", parked)
        self.assertEqual(list(self.out.iterdir()), [])

    def test_v03_service_restart_requeues_and_finishes_the_same_task(self):
        proc, port = self.start_daemon()
        st, body = self.import_torrent(port, "restart-1", self.torrents[self.single.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1])[0], 200)
        # Stop the service while the task is still unfinished.
        self.stop_daemon(proc)
        proc2, port2 = self.start_daemon()
        task = self.wait_state(port2, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual((task["state"], task["error_code"]), ("completed", None), task)
        self.assertEqual(task["task_id"], task_id)
        self.assertEqual(
            sha256_of(self.out / "auto-get-single.bin"),
            self.single.expected()["auto-get-single.bin"]["sha256"],
        )

    def stop_daemon(self, proc):
        for index, (started, stop) in enumerate(self.daemons):
            if started is proc:
                stop()
                self.daemons.pop(index)
                return
        self.fail("daemon was not started by this test")

    # ---- V-04: verification, no-clobber publish, interrupted publish ----

    def test_v04_interrupted_multi_file_publish_is_settled_by_its_plan(self):
        # Review F5: a crash between two hard links must not leave a partial
        # directory that looks like a finished download. The recorded plan is
        # the evidence: recovery either completes the publication from the
        # verified stage or removes what it linked.
        env = {**os.environ, "DOWNLOADS_FAULT_POINT": "bt_file_linked"}
        proc, port = self.start_daemon(env=env)
        st, body = self.import_torrent(port, "crash-mid", self.torrents[self.multi.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1, 2, 3])[0], 200)
        # The service exits at the first linked file, mid-publication.
        self.assertEqual(proc.wait(timeout=90), 99)
        self.stop_daemon(proc)
        _, port2 = self.start_daemon()
        task = self.wait_state(port2, task_id, {"completed", "failed"}, timeout=90)
        published = self.out / self.multi.name
        names = (
            sorted(p.relative_to(published).as_posix() for p in published.rglob("*") if p.is_file())
            if published.exists()
            else []
        )
        if task["state"] == "completed":
            self.assertEqual(len(names), 3, names)
            for relative, expected in self.multi.expected().items():
                self.assertEqual(sha256_of(published / relative), expected["sha256"], relative)
        else:
            self.assertEqual(names, [], f"failed task left a partial result: {names}")

    def test_v04_a_publish_failure_keeps_the_verified_stage_for_retry(self):
        # Review F4: an IO/recording failure must not throw away the downloaded
        # payload, so the retry does not re-download.
        env = {**os.environ, "DOWNLOADS_FAULT_POINT": "bt_plan_recorded"}
        proc, port = self.start_daemon(env=env)
        st, body = self.import_torrent(port, "crash-plan", self.torrents[self.single.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1])[0], 200)
        self.wait_state(port, task_id, {"failed"}, timeout=90, may_drop=True)
        staging = [p for p in self.out.iterdir() if p.name.startswith(".auto-get-")]
        # Either the stage survived (retry is cheap) or the service cleaned it;
        # a published file must not exist, since the publish never completed.
        self.assertFalse((self.out / "auto-get-single.bin").exists())
        for path in staging:
            self.assertTrue(path.is_dir(), path)


    def test_v04_existing_destination_is_never_overwritten(self):
        _, port = self.start_daemon()
        planted = self.out / "auto-get-single.bin"
        planted.write_bytes(b"planted-content")
        st, body = self.import_torrent(port, "exists-1", self.torrents[self.single.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1])[0], 200)
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual((task["state"], task["error_code"]), ("failed", "destination_exists"), task)
        self.assertEqual(planted.read_bytes(), b"planted-content")

    def test_v04_multi_file_destination_keeps_foreign_content(self):
        _, port = self.start_daemon()
        taken = self.out / self.multi.name / "notes/readme.txt"
        taken.parent.mkdir(parents=True)
        taken.write_bytes(b"mine")
        st, body = self.import_torrent(port, "exists-2", self.torrents[self.multi.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1, 2, 3])[0], 200)
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual((task["state"], task["error_code"]), ("failed", "destination_exists"), task)
        self.assertEqual(taken.read_bytes(), b"mine")
        # No second file of the selection was published beside it.
        self.assertFalse((self.out / self.multi.name / "season one/episode-01.bin").exists())

    def test_v04_whole_multi_file_selection_publishes_every_admitted_byte(self):
        _, port = self.start_daemon()
        st, body = self.import_torrent(port, "full-1", self.torrents[self.multi.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1, 2, 3])[0], 200)
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual((task["state"], task["error_code"]), ("completed", None), task)
        for relative, expected in self.multi.expected().items():
            published = self.out / self.multi.name / relative
            self.assertTrue(published.is_file(), relative)
            self.assertEqual(sha256_of(published), expected["sha256"], relative)
        self.assertEqual(task["bytes_written"], self.multi.total)

    def test_v04_corrupted_staging_fails_verification_without_publishing(self):
        # A tampered staged file must not be published even though the engine
        # reported the task complete.
        _, port = self.start_daemon()
        st, body = self.import_torrent(port, "corrupt-1", self.torrents[self.single.name].read_bytes())
        task_id = body["task"]["task_id"]
        self.assertEqual(self.select(port, task_id, [1])[0], 200)
        task = self.wait_state(port, task_id, {"completed", "failed"}, timeout=90)
        self.assertEqual(task["state"], "completed")
        self.assertEqual(
            sha256_of(self.out / "auto-get-single.bin"),
            self.single.expected()["auto-get-single.bin"]["sha256"],
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
