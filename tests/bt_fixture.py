"""BitTorrent test fixture shared by the AutoGet service tests (PLAN-008).

Builds a controlled loopback swarm: one tracker that only serves the fixtures'
own info hashes, plus one seeder per torrent. Nothing here touches the public
network, and every payload byte is deterministic so a rerun is byte-identical.
"""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import threading
import time

PIECE = 16 * 1024


def _encode(value):
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    if isinstance(value, str):
        raw = value.encode()
        return b"%d:%s" % (len(raw), raw)
    if isinstance(value, list):
        return b"l" + b"".join(_encode(item) for item in value) + b"e"
    if isinstance(value, dict):
        out = [b"d"]
        for key in sorted(value, key=lambda k: k.encode() if isinstance(k, str) else k):
            out.append(_encode(key))
            out.append(_encode(value[key]))
        out.append(b"e")
        return b"".join(out)
    raise TypeError(type(value))


def deterministic_bytes(name, size):
    out = bytearray()
    counter = 0
    while len(out) < size:
        out += hashlib.sha256(f"{name}:{counter}".encode()).digest()
        counter += 1
    return bytes(out[:size])


def _pieces(blob):
    return b"".join(
        hashlib.sha1(blob[offset : offset + PIECE]).digest()
        for offset in range(0, len(blob), PIECE)
    )


class TorrentFixture:
    """A torrent plus the exact bytes it describes."""

    def __init__(self, root, name, files, single, private=True):
        self.root = Path(root)
        self.name = name
        self.files = files  # list of (relative path, bytes)
        self.single = single
        self.private = private
        payload = b"".join(data for _, data in files)
        self.total = len(payload)
        self.piece_length = PIECE
        info = {
            "name": name,
            "piece length": PIECE,
            "pieces": _pieces(payload),
        }
        if private:
            info["private"] = 1
        if single:
            info["length"] = len(files[0][1])
        else:
            info["files"] = [
                {"length": len(data), "path": path.split("/")} for path, data in files
            ]
        self.info_hash = hashlib.sha1(_encode(info)).hexdigest()
        self.info = info
        self.payload = payload

    def torrent_bytes(self, announce):
        return _encode({"announce": announce, "info": self.info})

    def write_seed_tree(self, directory):
        """The files as a seeder expects them: the torrent name at the root."""
        directory = Path(directory)
        directory.mkdir(parents=True, exist_ok=True)
        if self.single:
            (directory / self.name).write_bytes(self.files[0][1])
        else:
            for path, data in self.files:
                target = directory / self.name / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(data)
        return directory

    def expected(self, indexes=None):
        """path -> {length, sha256} for the selected (1-based) files."""
        out = {}
        for position, (path, data) in enumerate(self.files, start=1):
            if indexes is not None and position not in indexes:
                continue
            out[path] = {"length": len(data), "sha256": hashlib.sha256(data).hexdigest()}
        return out


class Tracker:
    """Loopback tracker serving only the fixture info hashes."""

    def __init__(self, info_hashes):
        self.allowed = set(info_hashes)
        self.peers = {}
        self.socket = socket.socket()
        self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen(16)
        self.port = self.socket.getsockname()[1]
        self._stop = threading.Event()
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    @property
    def announce(self):
        return f"http://127.0.0.1:{self.port}/announce"

    def _serve(self):
        while not self._stop.is_set():
            try:
                connection, _ = self.socket.accept()
            except OSError:
                return
            try:
                connection.settimeout(2)
                request = b""
                while b"\r\n\r\n" not in request:
                    chunk = connection.recv(4096)
                    if not chunk:
                        break
                    request += chunk
                connection.sendall(self._reply(request))
            except OSError:
                pass
            finally:
                connection.close()

    def _reply(self, request):
        line = request.split(b"\r\n", 1)[0].decode("latin-1")
        if "/announce" not in line:
            return b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
        query = line.split("?", 1)[1] if "?" in line else ""
        fields = {}
        for pair in query.split("&"):
            key, _, value = pair.partition("=")
            fields.setdefault(key, value)
        info_hash = _unquote_hex(fields.get("info_hash", ""))
        if info_hash not in self.allowed:
            body = _encode({"failure reason": "unknown infohash"})
        else:
            port = int(fields.get("port", "0") or 0)
            peer = (port, fields.get("left", "0") == "0")
            if fields.get("event") == "stopped":
                self.peers.pop((info_hash, port), None)
            else:
                self.peers[(info_hash, port)] = peer
            seeders = [
                (port_, is_seed)
                for (hash_, port_), is_seed in self.peers.items()
                if hash_ == info_hash and is_seed
            ]
            body = _encode(
                {
                    "interval": 2,
                    "peers": [{"ip": "127.0.0.1", "port": port_} for port_, _ in seeders],
                }
            )
        return (
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: "
            + str(len(body)).encode()
            + b"\r\nConnection: close\r\n\r\n"
            + body
        )

    def close(self):
        self._stop.set()
        try:
            self.socket.close()
        except OSError:
            pass
        self.thread.join(timeout=2)


def _unquote_hex(raw):
    if isinstance(raw, bytes):
        raw = raw.decode("latin-1")
    out = bytearray()
    index = 0
    while index < len(raw):
        if raw[index] == "%" and index + 2 < len(raw) + 1:
            try:
                out.append(int(raw[index + 1 : index + 3], 16))
                index += 3
                continue
            except ValueError:
                pass
        out.append(ord(raw[index]))
        index += 1
    return bytes(out).hex()


class Seeder:
    """An aria2c process seeding one fixture inside a loopback swarm."""

    def __init__(self, engine, seed_dir, torrent_path, log_path, extra=()):
        self.engine = str(engine)
        self.log = open(log_path, "wb")
        self.process = subprocess.Popen(
            [
                self.engine,
                "--no-conf",
                "--enable-dht=false",
                "--enable-dht6=false",
                "--bt-enable-lpd=false",
                f"--listen-port={_free_port()}",
                f"--dht-listen-port={_free_port()}",
                f"--dir={seed_dir}",
                f"--torrent-file={torrent_path}",
                "--seed-ratio=0.0",
                "--check-integrity=true",
                "--log-level=error",
                "--console-log-level=error",
                *extra,
            ],
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )

    def stop(self):
        if self.process.poll() is None:
            self.process.kill()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        self.log.close()


def _free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def start_swarm(engine, fixtures, root):
    """Track the fixtures, seed each one, and wait until the swarm answers.

    Returns (tracker, seeders, torrent_paths) where torrent_paths maps the
    fixture name to a `.torrent` announcing the live tracker port.
    """
    tracker = Tracker([fixture.info_hash for fixture in fixtures])
    seeders = []
    torrent_paths = {}
    root = Path(root)
    for fixture in fixtures:
        torrent_path = root / f"{fixture.name}.torrent"
        torrent_path.write_bytes(fixture.torrent_bytes(tracker.announce))
        torrent_paths[fixture.name] = torrent_path
        seed_dir = root / f"seed-{fixture.name}"
        fixture.write_seed_tree(seed_dir)
        seeders.append(
            Seeder(engine, seed_dir, torrent_path, root / f"seed-{fixture.name}.log")
        )
    # Give the seeders time to verify and announce.
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if len(tracker.peers) >= len(fixtures):
            break
        time.sleep(0.1)
    return tracker, seeders, torrent_paths
