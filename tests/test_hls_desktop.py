"""Exercise the compiled Windows Download Center through its real Vue and VM routes."""
from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import subprocess
import threading
import time
import unittest
import urllib.request

from playwright.sync_api import sync_playwright
import test_hls
from test_hls import CRED, wait_for

ROOT = Path(__file__).resolve().parents[1]
VUE = ROOT / "gen/front/vue"
AUTO = Path(os.environ.get("AUTO_BIN", "D:/autostack/auto-man/target/debug/auto.exe"))
DIST = Path(os.environ["HLS_DESKTOP_DIST"])
REAL = os.environ.get("HLS_DESKTOP_REAL_LOCATE") == "1"


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def answered(url):
    try:
        with urllib.request.urlopen(url, timeout=0.4) as page:
            return page.status == 200
    except OSError:
        return False


def explorer_selected(path):
    script = r"""$app = New-Object -ComObject Shell.Application
foreach ($window in @($app.Windows())) {
    try { foreach ($item in @($window.Document.SelectedItems())) { $item.Path } } catch {}
}"""
    output = subprocess.check_output(["pwsh.exe", "-NoProfile", "-NonInteractive", "-Command", script],
                                     text=True, timeout=3)
    return str(path).casefold() in [item.casefold() for item in output.splitlines()]


class DesktopTest(unittest.TestCase):
    def runTest(self):
        started = time.monotonic()
        self.addCleanup(lambda: print(f"CASE download_center_play_and_locate {time.monotonic()-started:.3f}s", flush=True))
        # Use the same isolated service and origin fixture as the API tests.
        fixture = test_hls.HlsTests(methodName="test_fmp4_verified_offline")
        fixture.report_time = False
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        fixture.start_service()
        gate = threading.Event()
        fixture.origin.gates["/low/index2.m4s"] = gate
        back, front = port(), port()
        env = {**os.environ,
               "DOWNLOADS_SERVICE_URL": f"http://127.0.0.1:{fixture.port}",
               "DOWNLOADS_FP_CRED": CRED, "DOWNLOADS_TARGET_DIR": str(fixture.out),
               "AUTO_HTTP_PORT": str(back), "AUTO_FRONT_PORT": str(front),
               "DOWNLOADS_OPEN_DIR_DRYRUN": "" if REAL else "1"}

        def start(name, args, cwd):
            log = open(fixture.root / f"{name}.log", "wb")
            self.addCleanup(log.close)
            proc = subprocess.Popen(args, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT)
            def stop():
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=2)
            self.addCleanup(stop)

        start("proxy", [str(AUTO), "service", "--server", "vm", "-B", str(back)], ROOT)
        start("preview", ["node", "node_modules/vite/bin/vite.js", "preview", "--host",
                          "127.0.0.1", "--port", str(front), "--outDir", str(DIST)], VUE)
        url = f"http://127.0.0.1:{front}"
        wait_for(lambda: answered(url + "/api/dc/health"), 5)
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch()
            try:
                page = browser.new_page()
                page.set_default_timeout(4000)
                page.goto(url, wait_until="domcontentloaded")
                page.get_by_text("新建下载", exact=True).first.click()
                page.get_by_text("HLS 视频", exact=True).click()
                page.get_by_placeholder("输入 HTTP/HTTPS 下载链接").fill(fixture.url("/master.m3u8"))
                page.get_by_placeholder("保存文件名（可选）").fill("hls-desktop-video.mp4")
                page.get_by_text("读取清单", exact=True).click()
                page.get_by_text("160x90 · French · fr", exact=True).click()
                page.get_by_text("开始下载", exact=True).click()
                page.get_by_text("暂停", exact=True).last.click()
                page.get_by_text("继续", exact=True).last.wait_for()
                gate.set()
                page.get_by_text("继续", exact=True).last.click()
                page.get_by_text("160x90 · French · 9/9 个分片", exact=True).wait_for()
                with page.expect_response(lambda response: response.url.endswith("/api/dc/open_dir")) as locating:
                    page.get_by_text("打开目录", exact=True).last.click()
                located = locating.value.json()
                if isinstance(located, str):
                    located = json.loads(located)
                self.assertTrue(located["ok"], located)
                mp4 = fixture.out / "hls-desktop-video.mp4"
                self.assertEqual(mp4.name, Path(located["path"]).name)
                if REAL:
                    self.assertTrue(wait_for(lambda: explorer_selected(mp4), 3))
                else:
                    self.assertTrue(located["dry_run"])
                fixture.stop_origin()
                fixture.verify_playable(mp4)
                video_page = browser.new_page()
                video_page.set_default_timeout(2000)
                video_page.goto(mp4.as_uri(), wait_until="domcontentloaded")
                video_page.locator("video").evaluate("element => { element.muted = true; element.play(); }")
                video_page.wait_for_function("document.querySelector('video').currentTime > 0.2")
                self.assertEqual(160, video_page.locator("video").evaluate("element => element.videoWidth"))
            finally:
                browser.close()


if __name__ == "__main__":
    unittest.main()
