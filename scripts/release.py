#!/usr/bin/env python3
"""Release command for AutoGet: stable-named service binary, launcher inputs, receipt.

  build   Explicit release build (cargo, and `auto build` for the API-client glue), then pack.
  pack    Assemble a versioned release directory from prebuilt inputs; never compiles.
  verify  Independently re-check a release directory against its receipt and the live
          health version of the released service binary; never compiles.

The receipt (`release-manifest.json`) binds source, dependency and artifact identities
so a target machine can install without an on-site build of the service.
"""
import argparse
import datetime as dt
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

SCHEMA = "auto-get-release/1"
HEALTH_INTERFACE = "downloads.fpack/1"
SERVICE_NAME = "downloads-service.exe"
CLI_NAME = "auto-get.exe"
BT_ENGINE_NAME = "engine/aria2c.exe"
# The engine ships under the GPLv2; its license and provenance must travel with it.
BT_ENGINE_DEFAULT_MATERIAL = ("COPYING",)
HLS_DIRECTORY = "engine/hls"
HLS_PROTOCOL = "autoget.hls/1"
HLS_RELEASE = {
    "version": "8.1.2-essentials_build",
    "license": "GPL-3.0-or-later",
    "build": "https://github.com/GyanD/codexffmpeg/releases/tag/8.1.2",
    "source": "https://github.com/FFmpeg/FFmpeg/commit/38b88335f9",
    "archive_sha256": "e25b682664025d49034c981afb4bae36238a40f29a3cc1c713ad9a8b5b3528f6",
}
HLS_FILES = {
    "bin/ffmpeg.exe": "1326dde4c84ff1f96fe6b8916c5bed29e163e9b5dccf995f6f3db069d143ec5e",
    "bin/ffprobe.exe": "b49ccc7c6547b141ad5a2f6ec69cc04323d7133d7704d70b331b904c63eecb07",
    "LICENSE": "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
    "README.txt": "9172433fb251059a58d2ff11ba8c6132e04819136ed96e809563911ff0d13816",
}
API_CLIENT_GLUE = "gen/front/vue/src/lib/api.ts"
# Tracked inputs the desktop launcher reads to generate the app and its proxy.
LAUNCHER_INPUTS = ("pac.at", "src")
HOSTED_ENV = {
    "marker": "DOWNLOADS_HOSTED",
    "port": "DOWNLOADS_SERVICE_PORT",
    "data_dir": "DOWNLOADS_DATA_DIR",
    "policy": "DOWNLOADS_POLICY",
}
PROXY_ENV = {"daemon_url": "AUTO_GET_DAEMON", "standalone_url": "DOWNLOADS_SERVICE_URL",
             "credential": "DOWNLOADS_FP_CRED", "target_dir": "DOWNLOADS_TARGET_DIR"}


class ReleaseError(Exception):
    """Named failure; the message never carries a credential."""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def git(root: Path, *args: str) -> str:
    result = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True)
    if result.returncode != 0:
        raise ReleaseError(f"git {' '.join(args)} failed in {root}: {result.stderr.strip()}")
    return result.stdout.strip()


def tracked_files(root: Path, *paths: str) -> list[Path]:
    out = git(root, "ls-files", "--", *paths)
    return sorted({Path(line) for line in out.splitlines() if line})


def pac_ports(pac_text: str) -> dict[str, int]:
    ports = {}
    for key in ("front_port", "back_port"):
        match = re.search(rf"^{key}:\s*(\d+)\s*$", pac_text, re.MULTILINE)
        if match:
            ports["front" if key == "front_port" else "proxy"] = int(match.group(1))
    return ports


def version_of(root: Path, override: str | None) -> str:
    if override:
        return override
    cargo = (root / "Cargo.toml").read_text(encoding="utf-8")
    base = re.search(r'^version\s*=\s*"([^"]+)"', cargo, re.MULTILINE)
    commit = git(root, "rev-parse", "--short=7", "HEAD")
    return f"{base.group(1) if base else '0.0.0'}+{commit}"


def source_identity(root: Path, allow_dirty: bool) -> dict:
    files = tracked_files(root, "pac.at", "src", "Cargo.toml", "Cargo.lock")
    if not (root / "pac.at").is_file() or not (root / "src").is_dir():
        raise ReleaseError(f"not an AutoGet checkout: {root}")
    status = git(root, "status", "--porcelain", "--", "pac.at", "src", "Cargo.toml", "Cargo.lock")
    untracked = [line[3:] for line in status.splitlines() if line.startswith("??")]
    dirty = bool(status)
    if dirty and not allow_dirty:
        raise ReleaseError(f"source tree is dirty (commit or pass --allow-dirty): {status}")
    return {
        "commit": git(root, "rev-parse", "HEAD"),
        "dirty": dirty,
        "dirty_paths": [line[3:] for line in status.splitlines()],
        "untracked_ignored": untracked,
        "files": [{"path": p.as_posix(), "sha256": sha256_file(root / p)} for p in files if (root / p).is_file()],
    }


def dependency_identity(root: Path, explicit: str | None) -> dict:
    """AutoLang provides `a2r-std` through `../auto-lang` (Cargo.toml path dependency)."""
    candidates = [explicit, os.environ.get("AUTO_LANG_ROOT"), str(root.parent / "auto-lang")]
    for candidate in candidates:
        if not candidate:
            continue
        path = Path(candidate).resolve()
        if (path / "crates/a2r-std/Cargo.toml").is_file():
            try:
                commit = git(path, "rev-parse", "HEAD")
            except ReleaseError as exc:
                raise ReleaseError(f"dependency revision unavailable: {exc}") from exc
            return {"name": "auto-lang", "path": str(path), "commit": commit,
                    "a2r_std_cargo_sha256": sha256_file(path / "crates/a2r-std/Cargo.toml")}
    raise ReleaseError("auto-lang dependency root not found (pass --auto-lang or set AUTO_LANG_ROOT)")


def pack(args) -> int:
    root = Path(args.app).resolve()
    repo = Path(args.source_root).resolve() if args.source_root else Path(__file__).resolve().parent.parent
    version = version_of(repo, args.version)
    out_dir = Path(args.out).resolve() / f"auto-get-{version}"
    if out_dir.exists():
        if not args.force:
            raise ReleaseError(f"release directory already exists: {out_dir} (pass --force to replace)")
        shutil.rmtree(out_dir)
    service = Path(args.service).resolve()
    if not service.is_file():
        raise ReleaseError(f"prebuilt service binary not found: {service} (run `build` or pass --service)")
    glue = root / API_CLIENT_GLUE
    if not glue.is_file():
        raise ReleaseError(
            f"missing pre-generated API client {API_CLIENT_GLUE} under {root}: the desktop shell skips an "
            "API-backed app without it (run `auto build` or `build --app-gen`)"
        )
    source = source_identity(repo, args.allow_dirty)
    dependency = dependency_identity(Path(__file__).resolve().parent.parent, args.auto_lang)

    hls_root = Path(args.hls_tools).resolve() if args.hls_tools else None
    if hls_root is not None:
        for name, digest in HLS_FILES.items():
            file = hls_root / name
            if not file.is_file() or sha256_file(file) != digest:
                raise ReleaseError(f"missing or unpinned FFmpeg 8.1.2 artifact: {name}")

    out_dir.mkdir(parents=True)
    artifacts = []

    def emit(src: Path, rel: str, role: str):
        dst = out_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        digest = sha256_file(src)
        if sha256_file(dst) != digest:
            raise ReleaseError(f"copy verification failed for {rel}")
        artifacts.append({"path": rel, "role": role, "sha256": digest, "bytes": dst.stat().st_size})

    emit(service, SERVICE_NAME, "daemon")
    if args.cli:
        emit(Path(args.cli).resolve(), CLI_NAME, "cli")
    inputs = tracked_files(root, *LAUNCHER_INPUTS) if (root / ".git").exists() else []
    if not inputs:
        inputs = sorted(p for base in LAUNCHER_INPUTS for p in ([root / base] if (root / base).is_file() else (root / base).rglob("*")) if p.is_file())
    for path in inputs:
        rel = path.relative_to(root) if path.is_absolute() else path
        emit(root / rel, (Path("app") / rel).as_posix(), "launcher-input")
    emit(glue, f"app/{API_CLIENT_GLUE}", "desktop-api-client-glue")
    # PLAN-008: the BitTorrent engine is an operator-pinned external artifact.
    # It is packaged with its license and pinned digest so an installer can
    # verify it instead of trusting whatever aria2c happens to be on PATH.
    if args.bt_engine:
        engine = Path(args.bt_engine).resolve()
        if not engine.is_file():
            raise ReleaseError(f"prebuilt engine not found: {engine}")
        emit(engine, BT_ENGINE_NAME, "torrent-engine")
        for extra in args.bt_engine_extra or ():
            material = Path(extra).resolve()
            if not material.is_file():
                raise ReleaseError(f"engine material not found: {material}")
            emit(material, (Path("engine") / material.name).as_posix(), "torrent-engine-material")

    if hls_root is not None:
        for name in HLS_FILES:
            role = "hls-tool" if name.startswith("bin/") else "hls-distribution-material"
            emit(hls_root / name, f"{HLS_DIRECTORY}/{Path(name).name}", role)

    manifest = {
        "schema": SCHEMA,
        "product": "auto-get",
        "version": version,
        "created_at": dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat(),
        "health_interface": HEALTH_INTERFACE,
        "source": source,
        "dependencies": [dependency],
        "hosted_env": {**HOSTED_ENV, **({"bt_engine": "DOWNLOADS_BT_ENGINE"} if args.bt_engine else {})},
        "proxy_env": PROXY_ENV,
        "ports": pac_ports((out_dir / "app/pac.at").read_text(encoding="utf-8")),
        "expected_relative_paths": {
            "daemon_bin": SERVICE_NAME,
            "cli_bin": CLI_NAME if args.cli else None,
            "app_dir": "app",
            "api_client_glue": f"app/{API_CLIENT_GLUE}",
            "torrent_engine": BT_ENGINE_NAME if args.bt_engine else None,
        },
        "hls_tools": {**HLS_RELEASE, "directory": HLS_DIRECTORY} if hls_root is not None else None,
        "torrent_engine": (
            {
                "path": BT_ENGINE_NAME,
                "license": "GPL-2.0-or-later",
                "source": "https://github.com/aria2/aria2/releases/tag/release-1.37.0",
                "material": [f"engine/{Path(item).name}" for item in (args.bt_engine_extra or [])],
            }
            if args.bt_engine
            else None
        ),
        "artifacts": artifacts,
    }
    (out_dir / "release-manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    report = verify_dir(out_dir)
    if not report["ok"]:
        raise ReleaseError(f"packed release failed self-verification: {report['failures']}")
    print(json.dumps({"ok": True, "release_dir": str(out_dir), "version": version, "artifacts": len(artifacts)}, ensure_ascii=False))
    return 0


def verify_dir(release_dir: Path) -> dict:  # noqa: C901 - one linear receipt check
    manifest_path = release_dir / "release-manifest.json"
    failures = []
    if not manifest_path.is_file():
        return {"ok": False, "release_dir": str(release_dir), "failures": ["missing release-manifest.json"]}
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        return {"ok": False, "release_dir": str(release_dir), "failures": [f"receipt is not valid JSON: {exc}"]}
    if manifest.get("schema") != SCHEMA:
        failures.append(f"unexpected receipt schema {manifest.get('schema')!r}")
    if manifest.get("health_interface") != HEALTH_INTERFACE:
        failures.append(f"unexpected health_interface {manifest.get('health_interface')!r}")
    listed = set()
    for artifact in manifest.get("artifacts", []):
        listed.add(artifact["path"])
        path = release_dir / artifact["path"]
        if not path.is_file():
            failures.append(f"missing artifact {artifact['path']}")
            continue
        if path.stat().st_size != artifact["bytes"]:
            failures.append(f"size mismatch {artifact['path']}")
        if sha256_file(path) != artifact["sha256"]:
            failures.append(f"sha256 mismatch {artifact['path']}")
    expected = manifest.get("expected_relative_paths", {})
    for key in ("daemon_bin", "app_dir", "api_client_glue"):
        rel = expected.get(key)
        if not rel or not (release_dir / rel).exists():
            failures.append(f"expected relative path missing: {key}={rel!r}")
    engine = manifest.get("torrent_engine")
    if engine:
        # A shipped engine must be present, carry its license material, and be
        # hash-pinned by the artifact list (checked above).
        if not (release_dir / engine["path"]).is_file():
            failures.append(f"torrent engine missing: {engine['path']}")
        for rel in engine.get("material", []):
            if not (release_dir / rel).is_file():
                failures.append(f"torrent engine material missing: {rel}")
        if engine.get("path") not in listed:
            failures.append("torrent engine is not hash-pinned in the artifact list")
    extras = sorted(
        p.relative_to(release_dir).as_posix()
        for p in release_dir.rglob("*")
        if p.is_file() and p.name != "release-manifest.json" and p.relative_to(release_dir).as_posix() not in listed
    )
    if extras:
        failures.append(f"unlisted files present: {extras}")
    hls = manifest.get("hls_tools")
    hls_listed = any(path.startswith(f"{HLS_DIRECTORY}/") for path in listed)
    if bool(hls) != hls_listed:
        failures.append("HLS artifacts and declaration disagree")
    if hls_listed:
        if hls != {**HLS_RELEASE, "directory": HLS_DIRECTORY}:
            failures.append("unexpected HLS build provenance")
        for name, digest in HLS_FILES.items():
            rel = f"{HLS_DIRECTORY}/{Path(name).name}"
            file = release_dir / rel
            if rel not in listed or not file.is_file() or sha256_file(file) != digest:
                failures.append(f"missing or unpinned HLS artifact: {rel}")
    health = None
    daemon = release_dir / expected.get("daemon_bin", SERVICE_NAME)
    if daemon.is_file() and not failures:
        # The engine is optional: a release without it is still a plain HTTP
        # download target, and its health reply must not claim BitTorrent.
        health = check_live_health(
            daemon,
            manifest.get("health_interface"),
            (release_dir / engine["path"]) if engine else None,
        )
        if not health["ok"]:
            failures.append(f"released service health check failed: {health}")
        elif engine and not health.get("capabilities", {}).get("bittorrent"):
            failures.append("released service does not advertise BitTorrent although an engine shipped")
        hls_protocol = (health.get("capabilities") or {}).get("hls", {}).get("protocol")
        if hls_protocol != (HLS_PROTOCOL if hls else None):
            failures.append("released HLS capability disagrees with receipt")
    return {"ok": not failures, "release_dir": str(release_dir), "version": manifest.get("version"),
            "artifacts_checked": len(listed), "health": health, "failures": failures}


def check_live_health(service: Path, interface: str, engine: Path | None = None) -> dict:
    """Start the released binary in hosted mode on a throwaway port and read its health.

    When an engine ships with the release it is passed through the hosted
    environment, so the capability the receipt claims is the one observed.
    """
    with tempfile.TemporaryDirectory(prefix="auto-get-release-verify-") as tmp:
        tmp_path = Path(tmp)
        policy = tmp_path / "policy.json"
        policy.write_text(json.dumps({"entries": [{"cred": "0" * 64, "principal": "release-verify", "operations": ["get"]}]}), encoding="utf-8")
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        env = {**os.environ, HOSTED_ENV["marker"]: "1", HOSTED_ENV["port"]: str(port),
               HOSTED_ENV["data_dir"]: str(tmp_path / "data"), HOSTED_ENV["policy"]: str(policy)}
        env.pop("DOWNLOADS_HLS_TOOLS", None)
        if engine is not None:
            env["DOWNLOADS_BT_ENGINE"] = str(engine)
        proc = subprocess.Popen([str(service)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 5.0
            body = None
            while time.monotonic() < deadline and body is None:
                if proc.poll() is not None:
                    break
                try:
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
                    conn.request("GET", "/api/health")
                    resp = conn.getresponse()
                    body = json.loads(resp.read().decode("utf-8"))
                    conn.close()
                except Exception:  # noqa: BLE001
                    time.sleep(0.05)
            data_files = sorted(p.name for p in (tmp_path / "data").iterdir()) if (tmp_path / "data").is_dir() else []
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
        ok = body is not None and body.get("status") == "ok" and body.get("interface") == interface
        return {"ok": ok, "interface": (body or {}).get("interface"), "status": (body or {}).get("status"),
                "capabilities": (body or {}).get("capabilities"),
                "exit_code": proc.returncode, "data_dir_files": data_files}


def build(args) -> int:
    root = Path(__file__).resolve().parent.parent
    profile = "release" if args.profile == "release" else "dev"
    cargo_profile = [] if profile == "dev" else ["--release"]
    log = open(args.build_log, "w", encoding="utf-8") if args.build_log else sys.stderr
    try:
        started = time.monotonic()
        rc = subprocess.run(["cargo", "build", "--locked", *cargo_profile], cwd=str(root), stdout=log, stderr=subprocess.STDOUT).returncode
        if rc != 0:
            raise ReleaseError(f"cargo build failed (exit {rc}); see build log")
        if not args.skip_app_gen:
            auto_bin = os.environ.get("AUTO_BIN", "auto")
            rc = subprocess.run([auto_bin, "build", "-d", str(root)], cwd=str(root), stdout=log, stderr=subprocess.STDOUT).returncode
            if rc != 0:
                raise ReleaseError(f"auto build failed (exit {rc}); the desktop API-client glue was not generated")
        print(f"build: profile={profile} seconds={time.monotonic() - started:.1f}", file=sys.stderr)
    finally:
        if args.build_log:
            log.close()
    bin_dir = root / "target" / ("release" if profile == "release" else "debug")
    service = bin_dir / ("downloads-service.exe" if os.name == "nt" else "downloads-service")
    cli = bin_dir / ("auto-get.exe" if os.name == "nt" else "auto-get")
    pack_args = argparse.Namespace(**{**vars(args), "service": str(service), "cli": str(cli) if cli.is_file() else None,
                                      "app": str(root), "source_root": str(root)})
    return pack(pack_args)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("build", "pack"):
        p = sub.add_parser(name, help="explicit release build then pack" if name == "build" else "assemble a release from prebuilt inputs (never compiles)")
        p.add_argument("--out", default=str(Path(__file__).resolve().parent.parent / "dist/release"), help="release root; writes <out>/auto-get-<version>/")
        p.add_argument("--version", help="release version (default: Cargo version + short commit)")
        p.add_argument("--force", action="store_true", help="replace an existing release directory")
        p.add_argument("--allow-dirty", action="store_true", help="pack a dirty source tree (recorded in the receipt)")
        p.add_argument("--auto-lang", help="auto-lang checkout providing a2r-std (default: AUTO_LANG_ROOT, then ../auto-lang)")
        p.add_argument("--hls-tools", help="extracted pinned FFmpeg 8.1.2 Essentials build with bin/, LICENSE and README.txt")
        if name == "build":
            p.add_argument("--profile", choices=["release", "dev"], default="release")
            p.add_argument("--skip-app-gen", action="store_true", help="do not run `auto build`; the API-client glue must already exist")
            p.add_argument("--build-log", help="write build output here instead of stderr")
            p.add_argument("--bt-engine", help="prebuilt aria2c.exe to ship for BitTorrent support")
            p.add_argument("--bt-engine-extra", nargs="*", default=[], metavar="FILE", help="engine distribution material to ship beside it (license, notices)")
        else:
            p.add_argument("--service", required=True, help="prebuilt downloads-service binary")
            p.add_argument("--cli", help="prebuilt auto-get CLI binary")
            p.add_argument("--app", default=str(Path(__file__).resolve().parent.parent), help="app directory carrying pac.at, src/ and the generated API client")
            p.add_argument("--source-root", help="checkout used for source identity (default: this repository)")
            p.add_argument("--bt-engine", help="prebuilt aria2c.exe to ship for BitTorrent support")
            p.add_argument("--bt-engine-extra", nargs="*", default=[], metavar="FILE", help="engine distribution material to ship beside it (license, notices)")
    v = sub.add_parser("verify", help="re-check a release directory against its receipt (never compiles)")
    v.add_argument("release_dir")
    args = parser.parse_args()
    try:
        if args.command == "verify":
            report = verify_dir(Path(args.release_dir).resolve())
            print(json.dumps(report, ensure_ascii=False, indent=2))
            return 0 if report["ok"] else 1
        return build(args) if args.command == "build" else pack(args)
    except ReleaseError as exc:
        print(json.dumps({"ok": False, "error": "release_failed", "message": str(exc)}, ensure_ascii=False), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
