import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from urllib.parse import urlsplit


if len(sys.argv) < 2:
    raise SystemExit("Usage: python test_cli.py <built auto-get executable> [unittest options]")
BINARY = Path(sys.argv.pop(1)).resolve()
BODY = bytes(range(256)) * 4096


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_GET(self):
        path = urlsplit(self.path).path
        self.server.requests.append(path)
        self.close_connection = True
        if path == "/redirect.bin":
            self.send_response(302)
            self.send_header("Location", "/payload.bin")
            self.send_header("Connection", "close")
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif path == "/chunked":
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            for chunk in (BODY[:65536], BODY[65536:]):
                self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            self.wfile.write(b"0\r\n\r\n")
        elif path == "/missing":
            self.reply(404, b"missing")
        elif path == "/partial":
            self.reply(206, b"part", {"Content-Range": "bytes 0-3/44"})
        elif path == "/range-on-ok":
            self.reply(200, b"part", {"Content-Range": "bytes 0-3/44"})
        elif path == "/truncated":
            self.reply(200, b"part", {"Content-Length": "1024"})
        elif path == "/race.bin":
            (self.server.folder / "race.bin").write_bytes(b"other writer")
            self.reply(200, BODY)
        else:
            self.reply(200, BODY, {"Content-Disposition": 'attachment; filename="ignored"'})

    def reply(self, status, body, headers=None):
        self.send_response(status)
        for name, value in {
            "Content-Length": str(len(body)),
            "Connection": "close",
            **(headers or {}),
        }.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)


class CliTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        server.folder = self.folder
        server.requests = []
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        self.requests = server.requests
        self.origin = f"http://127.0.0.1:{server.server_port}"

    def cli(self, *args, code=0):
        result = subprocess.run(
            [BINARY, *args],
            cwd=self.folder,
            env={**os.environ, "NO_PROXY": "127.0.0.1"},
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=4,
        )
        self.assertEqual(result.returncode, code, result)
        self.assertEqual(list(self.folder.glob(".auto-get-*")), [])
        return result

    def test_default_name_and_redirect_keep_the_requested_name(self):
        result = self.cli(self.origin + "/redirect.bin?token=redacted-test#fragment")
        self.assertEqual(self.requests, ["/redirect.bin", "/payload.bin"])
        self.assertEqual((self.folder / "redirect.bin").read_bytes(), BODY)
        self.assertEqual(result.stdout.strip(), f"Saved redirect.bin ({len(BODY)} bytes)")

    def test_chunked_response_and_unicode_output(self):
        destination = self.folder / "下载 文件.bin"
        result = self.cli("-O", destination, self.origin + "/chunked")
        self.assertEqual(destination.read_bytes(), BODY)
        self.assertIn(f"({len(BODY)} bytes)", result.stdout)

    def test_encoded_filenames_and_directory_urls(self):
        self.cli(self.origin + "/%E4%B8%8B%E8%BD%BD.bin")
        self.assertEqual((self.folder / "下载.bin").read_bytes(), BODY)
        self.cli(self.origin + "/folder/")
        self.assertEqual((self.folder / "index.html").read_bytes(), BODY)

    def test_multiple_urls_in_one_invocation(self):
        result = self.cli(self.origin + "/first.zip", self.origin + "/second.bin")
        self.assertEqual(self.requests, ["/first.zip", "/second.bin"])
        for name in ("first.zip", "second.bin"):
            self.assertEqual((self.folder / name).read_bytes(), BODY)
            self.assertIn(f"Saved {name} ({len(BODY)} bytes)", result.stdout)

    def test_input_file_accepts_utf8_bom_crlf_and_blank_lines(self):
        manifest = self.folder / "下载清单.txt"
        manifest.write_bytes(
            f"\ufeff  {self.origin}/file-a.bin  \r\n\r\n{self.origin}/file-b.bin\r\n".encode("utf-8")
        )
        self.cli("-i", manifest)
        self.assertEqual(self.requests, ["/file-a.bin", "/file-b.bin"])
        self.assertEqual((self.folder / "file-a.bin").read_bytes(), BODY)
        self.assertEqual((self.folder / "file-b.bin").read_bytes(), BODY)

    def test_positional_urls_precede_file_urls_and_single_file_item_allows_output(self):
        manifest = self.folder / "urls.txt"
        manifest.write_text(f"{self.origin}/listed.bin\n", encoding="utf-8")
        self.cli("-i", manifest, self.origin + "/argument.bin")
        self.assertEqual(self.requests, ["/argument.bin", "/listed.bin"])
        self.assertEqual((self.folder / "argument.bin").read_bytes(), BODY)
        self.assertEqual((self.folder / "listed.bin").read_bytes(), BODY)

        self.cli("-i", manifest, "-O", "renamed.bin")
        self.assertEqual(self.requests[-1], "/listed.bin")
        self.assertEqual((self.folder / "renamed.bin").read_bytes(), BODY)

    def test_invalid_input_and_ambiguous_output_fail_before_download(self):
        invalid = self.folder / "invalid.txt"
        invalid.write_bytes(
            f"{self.origin}/valid.bin\r\n\r\nfile:///secret?token=hidden\r\n".encode("utf-8")
        )
        binary = self.folder / "binary.txt"
        binary.write_bytes(b"\xff")
        empty = self.folder / "empty.txt"
        empty.write_bytes(b" \r\n\t")
        valid = self.folder / "valid.txt"
        valid.write_text(f"{self.origin}/first.bin\n", encoding="utf-8")
        for args, code, diagnostic in (
            (("-i", invalid), 2, "input file line 3"),
            (("-i", binary), 2, "input file must be UTF-8"),
            (("-i", empty), 2, "at least one URL is required"),
            (("-i", "missing.txt"), 1, "could not read input file"),
            (("-i",), 2, "-i requires a path"),
            (("-i", valid, "-i", valid), 2, "-i may be specified only once"),
            (
                (self.origin + "/second.bin", "-i", valid, "-O", "out.bin"),
                2,
                "-O requires exactly one URL",
            ),
        ):
            with self.subTest(args=args):
                result = self.cli(*args, code=code)
                self.assertIn(diagnostic, result.stderr)
                self.assertNotIn("token=hidden", result.stderr)
        self.assertEqual(self.requests, [])
        self.assertEqual(list(self.folder.glob("*.bin")), [])

    def test_batch_continues_after_http_failure_and_output_collision(self):
        result = self.cli(
            self.origin + "/first/same.bin",
            self.origin + "/second/same.bin",
            self.origin + "/missing?token=hidden",
            self.origin + "/last.bin",
            code=1,
        )
        self.assertEqual(self.requests, ["/first/same.bin", "/missing", "/last.bin"])
        self.assertIn("download 2 (same.bin)", result.stderr)
        self.assertIn("download 3 (missing): unexpected HTTP 404", result.stderr)
        self.assertNotIn("token=hidden", result.stderr)
        self.assertEqual((self.folder / "same.bin").read_bytes(), BODY)
        self.assertEqual((self.folder / "last.bin").read_bytes(), BODY)
        self.assertFalse((self.folder / "missing").exists())

    def test_failed_or_partial_responses_never_publish(self):
        for path, diagnostic in (
            ("missing", "HTTP 404"),
            ("partial", "HTTP 206"),
            ("range-on-ok", "not a complete file"),
            ("truncated", "download failed"),
        ):
            with self.subTest(path=path):
                result = self.cli(f"{self.origin}/{path}?secret=test-token", code=1)
                self.assertIn(diagnostic, result.stderr)
                self.assertNotIn("test-token", result.stderr)
                self.assertFalse((self.folder / path).exists())

    def test_existing_destination_preserved_without_request(self):
        existing = self.folder / "existing.bin"
        existing.write_bytes(b"original")
        self.cli(self.origin + "/existing.bin", code=1)
        self.assertEqual(existing.read_bytes(), b"original")
        self.assertEqual(self.requests, [])

    def test_destination_created_during_download_is_preserved(self):
        self.cli(self.origin + "/race.bin", code=1)
        self.assertEqual(self.requests, ["/race.bin"])
        self.assertEqual((self.folder / "race.bin").read_bytes(), b"other writer")

    def test_usage_errors_and_help(self):
        self.assertIn("Usage:", self.cli("--help").stdout)
        for args in (
            (),
            ("file:///payload",),
            (self.origin.replace("://", "://user:password@") + "/payload",),
            (self.origin + "/encoded%2Fpath",),
            (self.origin + "/LPT%C2%B9.txt",),
            (self.origin + "/payload", "-O"),
        ):
            with self.subTest(args=args):
                self.assertIn("Usage:", self.cli(*args, code=2).stderr)
        self.assertEqual(self.requests, [])


if __name__ == "__main__":
    unittest.main()
