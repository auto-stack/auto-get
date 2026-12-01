// src/bittorrent.rs — managed aria2 worker for BitTorrent v1 tasks.
//
// One worker process per task activation. The worker owns peer transport and
// piece checking; the service owns admission, selection, progress, verification,
// staging and publication. The worker listens only on a random loopback port
// with a random RPC secret, and is stopped by the service that started it: it is
// launched with `--stop-with-process=<our pid>` and is also killed explicitly on
// drop so a paused or failed task never leaves an orphan behind.

use reqwest::Client;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{sleep, Instant};

/// Everything the worker needs to run one task against its own staging.
pub struct WorkerSpec {
    pub engine: PathBuf,
    /// Directory the payload files are written into. It is task-owned staging.
    pub payload_dir: PathBuf,
    pub seed_time: u64,
    pub bt_stop_timeout: u64,
    /// Peers the tracker may announce to; kept small in the first release.
    pub max_peers: u32,
}

/// A live worker. Dropping it stops the process.
pub struct Worker {
    child: Child,
    client: Client,
    endpoint: String,
    secret: String,
    pub pid: u32,
    payload_dir: PathBuf,
}

/// What one `tellStatus` said about the download.
#[derive(Debug, Clone)]
pub struct WorkerStatus {
    pub status: String,
    pub completed: u64,
    pub total: u64,
    pub download_speed: u64,
    pub upload_speed: u64,
    pub connections: u64,
    pub seeders: u64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// Bitfield of completed pieces, when the worker reported one.
    pub bitfield: Option<Vec<bool>>,
    /// Selected files as `(path, length, completed_length)`.
    pub files: Vec<WorkerFile>,
}

#[derive(Debug, Clone)]
pub struct WorkerFile {
    pub path: String,
    pub length: u64,
    pub completed: u64,
    pub selected: bool,
}

impl WorkerStatus {
    pub fn finished(&self) -> bool {
        matches!(self.status.as_str(), "complete" | "error" | "removed")
    }
}

fn free_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn random_secret() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("no randomness for the worker secret: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl Worker {
    /// Start a worker that owns no download yet, and wait for its RPC port.
    pub async fn start(spec: &WorkerSpec) -> Result<Self, String> {
        std::fs::create_dir_all(&spec.payload_dir)
            .map_err(|error| format!("staging not creatable: {error}"))?;
        let port = free_port().map_err(|error| format!("no loopback port: {error}"))?;
        let secret = random_secret()?;
        // A port that cannot be reserved fails the start: falling back to a
        // shared default would let two workers collide.
        let bt_port = free_port().map_err(|error| format!("no peer port: {error}"))?;
        let dht_port = free_port().map_err(|error| format!("no DHT port: {error}"))?;
        let mut command = Command::new(&spec.engine);
        command
            .arg("--no-conf")
            .arg("--enable-rpc=true")
            .arg(format!("--rpc-listen-port={port}"))
            .arg("--rpc-listen-all=false")
            .arg("--rpc-allow-origin-all=false")
            .arg(format!("--rpc-secret={secret}"))
            // Peer discovery stays local: no DHT, no LPD, no Web seeds.
            .arg("--enable-dht=false")
            .arg("--enable-dht6=false")
            .arg("--bt-enable-lpd=false")
            .arg("--follow-torrent=false")
            .arg(format!("--listen-port={bt_port}"))
            .arg(format!("--dht-listen-port={dht_port}"))
            .arg(format!("--bt-max-peers={}", spec.max_peers.max(1)))
            .arg(format!("--seed-time={}", spec.seed_time))
            .arg(format!("--bt-stop-timeout={}", spec.bt_stop_timeout))
            .arg("--file-allocation=none")
            .arg("--auto-file-renaming=false")
            // The payload directory is task-owned staging, so an interrupted
            // activation may be resumed into it; the target is never written.
            .arg("--allow-overwrite=true")
            .arg("--check-integrity=false")
            .arg("--bt-save-metadata=true")
            .arg("--summary-interval=0")
            .arg("--console-log-level=warn")
            .arg(format!("--dir={}", spec.payload_dir.to_string_lossy()))
            .arg(format!("--stop-with-process={}", std::process::id()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("engine start failed: {error}"))?;
        let pid = child.id();
        let worker = Self {
            child,
            client: Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .map_err(|error| error.to_string())?,
            endpoint: format!("http://127.0.0.1:{port}/jsonrpc"),
            secret,
            pid,
            payload_dir: spec.payload_dir.clone(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match worker.call("aria2.getVersion", json!([])).await {
                Ok(_) => return Ok(worker),
                Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
                Err(error) => return Err(format!("engine RPC never answered: {error}")),
            }
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut list = vec![json!(format!("token:{}", self.secret))];
        if let Value::Array(items) = params {
            list.extend(items);
        }
        let body = json!({"jsonrpc": "2.0", "id": "auto-get", "method": method, "params": list});
        let response = self
            .client
            .post(&self.endpoint)
            .json(&body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let value: Value = response.json().await.map_err(|error| error.to_string())?;
        if let Some(error) = value.get("error") {
            return Err(error.to_string());
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| "worker reply has no result".to_owned())
    }

    /// Add a saved `.torrent` with an explicit 1-based file selection.
    pub async fn add_torrent(&self, torrent: &[u8], selected: &[usize]) -> Result<String, String> {
        let options = json!({
            "select-file": selected
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
            "seed-time": "0",
            "bt-metadata-only": "false",
        });
        let encoded = base64_encode(torrent);
        let gid = self
            .call("aria2.addTorrent", json!([encoded, [], options]))
            .await?;
        gid.as_str()
            .map(str::to_owned)
            .ok_or_else(|| "addTorrent returned no gid".to_owned())
    }

    /// Fetch only the metadata of a magnet link and report the saved torrent.
    pub async fn fetch_metadata(&self, magnet: &str) -> Result<Vec<u8>, String> {
        let gid = self
            .call(
                "aria2.addUri",
                json!([
                    [magnet],
                    {"bt-metadata-only": "true", "bt-save-metadata": "true", "seed-time": "0"}
                ]),
            )
            .await?;
        let gid = gid
            .as_str()
            .ok_or_else(|| "addUri returned no gid".to_owned())?
            .to_owned();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let status = self.status(&gid).await?;
            if status.finished() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.call("aria2.forceRemove", json!([gid])).await;
                return Err("metadata request timed out".to_owned());
            }
            sleep(Duration::from_millis(200)).await;
        }
        let mut saved = None;
        let mut stack = vec![self.payload_dir.clone()];
        while let Some(directory) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "torrent") {
                    saved = Some(path);
                }
            }
        }
        let path = saved.ok_or_else(|| "the engine saved no metadata".to_owned())?;
        std::fs::read(&path).map_err(|error| error.to_string())
    }

    pub async fn status(&self, gid: &str) -> Result<WorkerStatus, String> {
        let raw = self.call("aria2.tellStatus", json!([gid])).await?;
        Ok(parse_status(&raw))
    }

    pub async fn force_pause(&self, gid: &str) -> Result<(), String> {
        self.call("aria2.forcePause", json!([gid])).await.map(|_| ())
    }

    pub async fn unpause(&self, gid: &str) -> Result<(), String> {
        self.call("aria2.unpause", json!([gid])).await.map(|_| ())
    }

    pub async fn force_remove(&self, gid: &str) -> Result<(), String> {
        let _ = self.call("aria2.forceRemove", json!([gid])).await;
        let _ = self.call("aria2.removeDownloadResult", json!([gid])).await;
        Ok(())
    }

    /// Stop the worker and wait for it to be gone.
    ///
    /// `aria2.shutdown` can take seconds to drain its session; the process is
    /// killed once a short grace period passes, which is safe because the
    /// caller only shuts down after the download is paused, finished or
    /// cancelled and the engine has no transfer in flight.
    pub async fn shutdown(mut self) {
        let _ = self.call("aria2.shutdown", json!([])).await;
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(20)).await,
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn parse_status(raw: &Value) -> WorkerStatus {
    let number = |key: &str| -> u64 {
        raw.get(key)
            .and_then(Value::as_str)
            .and_then(|text| text.parse().ok())
            .unwrap_or(0)
    };
    let text = |key: &str| -> Option<String> {
        raw.get(key).and_then(Value::as_str).map(str::to_owned)
    };
    let files = raw
        .get("files")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| WorkerFile {
                    path: item
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    length: item
                        .get("length")
                        .and_then(Value::as_str)
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(0),
                    completed: item
                        .get("completedLength")
                        .and_then(Value::as_str)
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(0),
                    selected: item
                        .get("selected")
                        .and_then(Value::as_str)
                        .map(|text| text == "true")
                        .unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();
    let error_code = text("errorCode").filter(|code| code != "0");
    WorkerStatus {
        status: text("status").unwrap_or_else(|| "unknown".to_owned()),
        completed: number("completedLength"),
        total: number("totalLength"),
        download_speed: number("downloadSpeed"),
        upload_speed: number("uploadSpeed"),
        connections: number("connections"),
        seeders: number("numSeeders"),
        error_code,
        error_message: text("errorMessage").filter(|message| !message.is_empty()),
        bitfield: text("bitfield").map(|hex| decode_bitfield(&hex)),
        files,
    }
}

/// aria2 reports the piece map as hex digits, high bit of the first byte first.
fn decode_bitfield(hex: &str) -> Vec<bool> {
    let mut bits = Vec::with_capacity(hex.len() * 4);
    for character in hex.chars() {
        let Some(value) = character.to_digit(16) else {
            return bits;
        };
        for shift in (0..4).rev() {
            bits.push((value >> shift) & 1 == 1);
        }
    }
    bits
}

pub fn base64_encode(raw: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(raw)
}

pub fn base64_decode(raw: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .map_err(|error| format!("torrent bytes are not valid base64: {error}"))
}

/// Map an engine error code to the task's named failure.
pub fn failure_code(status: &WorkerStatus) -> (&'static str, String) {
    let message = status
        .error_message
        .clone()
        .filter(|message| !message.is_empty())
        .or_else(|| status.error_code.clone())
        .unwrap_or_else(|| "engine reported an error".to_owned());
    match status.error_code.as_deref() {
        // 1 unknown, 2 timeout, 3 resource not found, 4 max file not found,
        // 5 speed too slow, 6 network problem, 7 unfinished downloads,
        // 8 remote server did not support resume, 9 not enough disk space,
        // 10 piece length differs, 11 same file already downloaded,
        // 12 same info hash torrent, 13 file already existed,
        // 14 renaming failed, 15 could not open existing file,
        // 16 could not create new file, 17 file system error,
        // 18 could not create directory, 19 name resolution failed,
        // 20 could not parse Metalink, 21 FTP command failed, 22 HTTP response
        // header bad, 23 too many redirects, 24 HTTP authorization failed.
        Some("2") | Some("5") | Some("6") => ("transport", message),
        Some("9") => ("insufficient_space", message),
        Some("3") | Some("4") => ("torrent_unavailable", message),
        Some("13") | Some("11") => ("destination_exists", message),
        Some("24") => ("http_status", message),
        _ => ("torrent_engine", message),
    }
}

/// Wait until the worker reports a terminal state, forwarding each poll.
/// Cancellation stops the engine download before returning the last status.
pub async fn wait_for(
    worker: &Worker,
    gid: &str,
    mut on_poll: impl FnMut(&WorkerStatus),
    canceled: impl Fn() -> bool,
) -> Result<WorkerStatus, String> {
    loop {
        let status = worker.status(gid).await?;
        if status.finished() {
            return Ok(status);
        }
        on_poll(&status);
        if canceled() {
            worker.force_remove(gid).await?;
            return Ok(status);
        }
        sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitfield_is_decoded_high_bit_first() {
        // 0xF0 = four set pieces then four clear.
        let bits = decode_bitfield("F0");
        assert_eq!(
            bits,
            vec![true, true, true, true, false, false, false, false]
        );
        assert!(decode_bitfield("zz").is_empty());
    }

    #[test]
    fn engine_codes_map_to_named_failures() {
        let mut status = WorkerStatus {
            status: "error".to_owned(),
            completed: 0,
            total: 0,
            download_speed: 0,
            upload_speed: 0,
            connections: 0,
            seeders: 0,
            error_code: Some("9".to_owned()),
            error_message: Some("disk".to_owned()),
            bitfield: None,
            files: Vec::new(),
        };
        assert_eq!(failure_code(&status).0, "insufficient_space");
        status.error_code = Some("6".to_owned());
        assert_eq!(failure_code(&status).0, "transport");
        status.error_code = Some("13".to_owned());
        assert_eq!(failure_code(&status).0, "destination_exists");
        status.error_code = Some("42".to_owned());
        assert_eq!(failure_code(&status).0, "torrent_engine");
    }
}
