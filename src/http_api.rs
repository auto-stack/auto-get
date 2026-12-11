use crate::bt_service::ImportRequest;
use crate::publish::{ChecksumAlgorithm, ExpectedChecksum};
use crate::service::{
    DownloadService, HandoffError, HandoffParams, ServiceError, SubmitParams, HANDOFF_PROTOCOL,
};
use crate::store::TaskState;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const INTERFACE_VERSION: &str = "downloads.fpack/1";
/// Advertised BitTorrent contract; absent when no engine is configured.
pub const BT_PROTOCOL: &str = "autoget.torrent/1";
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Whole-file checksums `/api/submit` accepts; advertised on `/api/health`.
const CHECKSUM_ALGORITHMS: [ChecksumAlgorithm; 2] =
    [ChecksumAlgorithm::Crc32, ChecksumAlgorithm::Sha256];

/// The optional expectation is exactly `{"algorithm": str, "value": str}`.
/// Anything else (array, non-string member, padded algorithm) is an input error.
fn parse_checksum(raw: Option<Value>) -> Result<Option<ExpectedChecksum>, ServiceError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let invalid = || ServiceError::InvalidRequest("checksum must be {algorithm, value}".to_owned());
    let member = |name: &str| -> Result<&str, ServiceError> {
        value.get(name).and_then(Value::as_str).ok_or_else(invalid)
    };
    let algorithm = member("algorithm")?;
    if algorithm != algorithm.trim() {
        return Err(invalid());
    }
    ExpectedChecksum::parse(algorithm, member("value")?)
        .map(Some)
        .map_err(ServiceError::InvalidRequest)
}

#[derive(Deserialize)]
struct Envelope {
    interface_version: String,
    cred: String,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    states: Option<Vec<String>>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    source_app_id: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    cursor: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    checksum: Option<Value>,
    #[serde(default)]
    handoff_id: Option<String>,
    #[serde(default)]
    known_size: Option<u64>,
    /// BitTorrent import: base64 `.torrent` bytes, or a magnet link.
    #[serde(default)]
    torrent_base64: Option<String>,
    #[serde(default)]
    magnet: Option<String>,
    /// BitTorrent selection confirm: 1-based file indexes.
    #[serde(default)]
    files: Option<Vec<usize>>,
    /// Directory a BitTorrent result is published into.
    #[serde(default)]
    target_dir: Option<String>,
    revision: Option<String>,
    selection: Option<usize>,
    /// Extra request headers for `submit`; see [`parse_request_headers`].
    #[serde(default)]
    headers: Option<std::collections::BTreeMap<String, String>>,
}

/// The request headers a caller may send with a download. Only these are
/// accepted: anything else is refused, so a caller cannot redirect the fetch
/// or rewrite what the server sees of the transfer itself.
const REQUEST_HEADER_ALLOWLIST: &[&str] = &[
    "cookie",
    "referer",
    "user-agent",
    "accept",
    "accept-language",
];

fn parse_request_headers(
    headers: Option<std::collections::BTreeMap<String, String>>,
) -> Result<Vec<(String, String)>, ServiceError> {
    let Some(headers) = headers else {
        return Ok(Vec::new());
    };
    let mut parsed = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if !REQUEST_HEADER_ALLOWLIST.contains(&lower.as_str()) {
            return Err(ServiceError::InvalidRequest(format!(
                "header '{lower}' is not accepted; allowed: {}",
                REQUEST_HEADER_ALLOWLIST.join(", ")
            )));
        }
        if reqwest::header::HeaderValue::from_str(&value).is_err() {
            return Err(ServiceError::InvalidRequest(format!(
                "header '{lower}' carries an invalid header value"
            )));
        }
        parsed.push((lower, value));
    }
    Ok(parsed)
}

fn parse_scope(scope: Option<&str>) -> Result<bool, ServiceError> {
    match scope {
        None | Some("owner") => Ok(false),
        Some("global") => Ok(true),
        Some(_) => Err(ServiceError::InvalidRequest(
            "scope must be 'owner' or 'global'".to_owned(),
        )),
    }
}

fn parse_states_filter(
    single: Option<&str>,
    multi: Option<&[String]>,
) -> Result<Option<Vec<TaskState>>, ServiceError> {
    let single_parsed = match single {
        None => None,
        Some(s) => Some(
            TaskState::parse(s)
                .ok_or_else(|| ServiceError::InvalidRequest("invalid state filter".to_owned()))?,
        ),
    };
    let multi_parsed = match multi {
        None => None,
        Some(list) => {
            let mut parsed = Vec::with_capacity(list.len());
            for item in list {
                let st = TaskState::parse(item).ok_or_else(|| {
                    ServiceError::InvalidRequest("invalid state filter".to_owned())
                })?;
                if !parsed.contains(&st) {
                    parsed.push(st);
                }
            }
            Some(parsed)
        }
    };
    match (single_parsed, multi_parsed) {
        (None, None) => Ok(None),
        (Some(s), None) => Ok(Some(vec![s])),
        (None, Some(v)) => Ok(Some(v)),
        (Some(s), Some(v)) => {
            if v.contains(&s) {
                Ok(Some(vec![s]))
            } else {
                Ok(Some(Vec::new()))
            }
        }
    }
}

pub async fn serve(listener: TcpListener, service: Arc<DownloadService>) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let svc = Arc::clone(&service);
        tokio::spawn(async move {
            let _ = handle_connection(stream, svc).await;
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    service: Arc<DownloadService>,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            write_json(&mut stream, 400, json!({"error":"invalid_request"})).await?;
            return Ok(());
        }
    }

    let header_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();

    let mut content_length: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    drop(header_str);
    if content_length > MAX_BODY_BYTES {
        write_json(&mut stream, 413, json!({"error":"payload_too_large"})).await?;
        return Ok(());
    }

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[header_end..buf.len().min(header_end + content_length)];

    if (method == "GET" || method == "POST") && path == "/api/health" {
        write_json(
            &mut stream,
            200,
            health_payload(&service),
        )
        .await?;
        return Ok(());
    }

    if method != "POST" {
        write_json(&mut stream, 404, json!({"error": "not_found"})).await?;
        return Ok(());
    }

    let env: Envelope = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            write_json(
                &mut stream,
                400,
                json!({"error": "invalid_request", "message": e.to_string()}),
            )
            .await?;
            return Ok(());
        }
    };

    if env.interface_version != INTERFACE_VERSION {
        write_json(
            &mut stream,
            400,
            json!({"error": "unsupported_version", "expected": INTERFACE_VERSION}),
        )
        .await?;
        return Ok(());
    }

    let (status, payload) = dispatch(&path, env, &service).await;
    write_json(&mut stream, status, payload).await
}

/// The capability set, exactly as `/api/health` reports it.
///
/// `bittorrent` appears only when an engine is configured: an older or
/// engine-less service stays a valid plain HTTP download target, and its reply
/// carries no extra key at all.
fn health_payload(service: &Arc<DownloadService>) -> Value {
    let mut capabilities = json!({
        "checksum_algorithms": CHECKSUM_ALGORITHMS,
        "handoff": {
            "protocol": HANDOFF_PROTOCOL,
            "prepare_ttl_ms": service.handoff_ttl_ms(),
        },
    });
    if service.hls_available() {
        capabilities["hls"] = json!({"protocol": crate::hls::PROTOCOL});
    }
    if service.bt_available() {
        capabilities["bittorrent"] = json!({"protocol": BT_PROTOCOL, "seed_time": 0});
    }
    json!({
        "status": "ok",
        "interface": INTERFACE_VERSION,
        "capabilities": capabilities,
    })
}

async fn dispatch(path: &str, env: Envelope, service: &Arc<DownloadService>) -> (u16, Value) {
    let op = match path {
        "/api/submit" => "submit",
        "/api/get" => "get",
        "/api/reveal" => "reveal",
        "/api/list" => "list",
        "/api/sources" => "sources",
        "/api/pause" => "pause",
        "/api/resume" => "resume",
        "/api/cancel" => "cancel",
        "/api/retry" => "retry",
        "/api/receipt" => "receipt",
        "/api/handoff/prepare" => "handoff_prepare",
        "/api/handoff/confirm" => "handoff_confirm",
        "/api/handoff/get" => "handoff_get",
        "/api/handoff/abandon" => "handoff_abandon",
        "/api/hls/preview" => "hls_preview",
        "/api/hls/confirm" => "hls_confirm",
        "/api/hls/get" => "hls_get",
        "/api/hls/reveal" => "hls_reveal",
        "/api/torrents/import" => "torrents_import",
        "/api/torrents/get" => "torrents_get",
        "/api/torrents/select" => "torrents_select",
        _ => return (404, json!({"error": "not_found"})),
    };

    // BitTorrent uses the same operations as plain downloads: an import and a
    // selection are task writes (`submit`), and a manifest read is `get`.
    let auth_op = match op {
        "torrents_import" | "torrents_select" | "hls_preview" | "hls_confirm" => "submit",
        "torrents_get" | "hls_get" | "hls_reveal" | "reveal" => "get",
        other => other,
    };
    let caller = match op {
        "sources" => service.authorize_any(&env.cred, &["sources", "list"]),
        _ => service.authorize(&env.cred, auth_op),
    };
    let caller = match caller {
        Ok(c) => c,
        Err(e) => return map_error(e),
    };

    match op {
        "hls_preview" => {
            let Some(url) = env.url else {
                return (400, json!({"error": "invalid_request", "message": "url is required"}));
            };
            match service.preview_hls(&caller, &url).await {
                Ok(preview) => (200, json!({"ok": true, "preview": preview})),
                Err(error) => map_error(error),
            }
        }
        "hls_confirm" => {
            let (Some(request_id), Some(url), Some(target), Some(revision), Some(selection)) =
                (env.request_id, env.url, env.target, env.revision, env.selection) else {
                return (400, json!({"error": "invalid_request", "message": "request_id, url, target, revision and selection are required"}));
            };
            let input = crate::hls_service::Confirm { request_id, url, target: PathBuf::from(target), revision, selection };
            match service.confirm_hls(&caller, input).await {
                Ok((task, created)) => (200, json!({"ok": true, "created": created, "task": task})),
                Err(error) => map_error(error),
            }
        }
        "hls_reveal" | "reveal" => {
            let Some(task_id) = env.task_id else {
                return (400, json!({"error": "invalid_request", "message": "task_id is required"}));
            };
            let result = if op == "hls_reveal" {
                service.reveal_hls(&caller, &task_id).await
            } else {
                service.reveal_download(&caller, &task_id, false).await
            };
            match result {
                Ok(path) => (200, json!({"ok": true, "path": path})),
                Err(error) => map_error(error),
            }
        }
        "hls_get" => {
            let Some(task_id) = env.task_id else {
                return (400, json!({"error": "invalid_request", "message": "task_id is required"}));
            };
            match service.hls_progress(&caller, &task_id) {
                Ok(progress) => (200, json!({"ok": true, "progress": progress})),
                Err(error) => map_error(error),
            }
        }
        "submit" => {
            let checksum = match parse_checksum(env.checksum) {
                Ok(checksum) => checksum,
                Err(e) => return map_error(e),
            };
            let (Some(request_id), Some(url), Some(target)) = (env.request_id, env.url, env.target)
            else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "request_id, url, and target are required"}),
                );
            };
            let headers = match parse_request_headers(env.headers) {
                Ok(headers) => headers,
                Err(e) => return map_error(e),
            };
            match service.submit(
                &caller,
                SubmitParams {
                    request_id,
                    url,
                    destination: PathBuf::from(target),
                    checksum,
                    headers,
                },
            ) {
                Ok((task, created)) => (200, json!({"ok": true, "created": created, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "get" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.get(&caller, &task_id) {
                Ok(task) => (200, json!({"ok": true, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "list" => {
            let global = match parse_scope(env.scope.as_deref()) {
                Ok(g) => g,
                Err(e) => return map_error(e),
            };
            let states_filter =
                match parse_states_filter(env.state.as_deref(), env.states.as_deref()) {
                    Ok(s) => s,
                    Err(e) => return map_error(e),
                };
            let after_seq = env.cursor.unwrap_or(0);
            let limit = env.limit.unwrap_or(50);
            match service.list_filtered(
                &caller,
                global,
                states_filter,
                env.source_app_id,
                env.query,
                after_seq,
                limit,
            ) {
                Ok((tasks, next_cursor)) => (
                    200,
                    json!({"ok": true, "tasks": tasks, "next_cursor": next_cursor}),
                ),
                Err(e) => map_error(e),
            }
        }
        "sources" => {
            let global = match parse_scope(env.scope.as_deref()) {
                Ok(g) => g,
                Err(e) => return map_error(e),
            };
            match service.list_sources(&caller, global) {
                Ok(sources) => (200, json!({"ok": true, "sources": sources})),
                Err(e) => map_error(e),
            }
        }
        "pause" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.pause(&caller, &task_id).await {
                Ok(task) => (200, json!({"ok": true, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "resume" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.resume(&caller, &task_id) {
                Ok(task) => (200, json!({"ok": true, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "cancel" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.cancel(&caller, &task_id).await {
                Ok(task) => (200, json!({"ok": true, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "retry" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.retry(&caller, &task_id) {
                Ok(task) => (200, json!({"ok": true, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "receipt" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.receipt(&caller, &task_id) {
                Ok(receipt) => (200, json!({"ok": true, "receipt": receipt})),
                Err(e) => map_error(e),
            }
        }
        // BitTorrent import, manifest and selection. All three reuse the task
        // authorization of submit/get: the manifest is only visible to the
        // task owner, and a selection is a task write.
        "torrents_import" => {
            let (Some(request_id), Some(target_dir)) = (env.request_id, env.target_dir) else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "request_id and target_dir are required"}),
                );
            };
            let torrent = match env.torrent_base64 {
                Some(encoded) => match crate::bittorrent::base64_decode(&encoded) {
                    Ok(raw) => Some(raw),
                    Err(message) => return (400, json!({"error": "invalid_request", "message": message})),
                },
                None => None,
            };
            match service.import_torrent(
                &caller,
                ImportRequest {
                    request_id,
                    target_dir: PathBuf::from(target_dir),
                    torrent,
                    magnet: env.magnet,
                },
            ) {
                Ok((task, created)) => (200, json!({"ok": true, "created": created, "task": task})),
                Err(e) => map_error(e),
            }
        }
        "torrents_get" => {
            let Some(task_id) = env.task_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id is required"}),
                );
            };
            match service.torrent_manifest(&caller, &task_id) {
                Ok(manifest) => (
                    200,
                    json!({"ok": true, "manifest": manifest}),
                ),
                Err(e) => map_error(e),
            }
        }
        "torrents_select" => {
            let (Some(task_id), Some(files)) = (env.task_id, env.files) else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "task_id and files are required"}),
                );
            };
            match service.confirm_torrent_selection(&caller, &task_id, files) {
                Ok(task) => {
                    let manifest = service
                        .torrent_manifest(&caller, &task_id)
                        .ok();
                    (200, json!({"ok": true, "task": task, "manifest": manifest}))
                }
                Err(e) => map_error(e),
            }
        }
        // Browser handoff. Intents are scoped to (principal, handoff_id); the
        // caller's global rights never reach another principal's intent.
        "handoff_prepare" => {
            let (Some(handoff_id), Some(url), Some(target)) = (env.handoff_id, env.url, env.target)
            else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "handoff_id, url, and target are required"}),
                );
            };
            match service.handoff_prepare(
                &caller,
                HandoffParams {
                    handoff_id,
                    url,
                    destination: PathBuf::from(target),
                    known_size: env.known_size,
                },
            ) {
                Ok((view, created)) => (
                    200,
                    json!({"ok": true, "created": created, "handoff": view}),
                ),
                Err(e) => map_error(e),
            }
        }
        "handoff_confirm" => {
            let Some(handoff_id) = env.handoff_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "handoff_id is required"}),
                );
            };
            match service.handoff_confirm(&caller, &handoff_id) {
                Ok((view, created)) => (
                    200,
                    json!({"ok": true, "created": created, "handoff": view}),
                ),
                Err(e) => map_error(e),
            }
        }
        "handoff_get" => {
            let Some(handoff_id) = env.handoff_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "handoff_id is required"}),
                );
            };
            match service.handoff_get(&caller, &handoff_id) {
                Ok(view) => (200, json!({"ok": true, "handoff": view})),
                Err(e) => map_error(e),
            }
        }
        "handoff_abandon" => {
            let Some(handoff_id) = env.handoff_id else {
                return (
                    400,
                    json!({"error": "invalid_request", "message": "handoff_id is required"}),
                );
            };
            match service.handoff_abandon(&caller, &handoff_id) {
                Ok(view) => (200, json!({"ok": true, "handoff": view})),
                Err(e) => map_error(e),
            }
        }
        _ => (404, json!({"error": "not_found"})),
    }
}

fn map_error(error: ServiceError) -> (u16, Value) {
    match error {
        ServiceError::InvalidRequest(msg) => {
            (400, json!({"error": "invalid_request", "message": msg}))
        }
        ServiceError::PermissionDenied(msg) => {
            (403, json!({"error": "permission_denied", "message": msg}))
        }
        ServiceError::Hls(crate::hls::Error(code, message)) => {
            let status = match code {
                "hls_source_changed" | "hls_engine_unavailable" => 409,
                "hls_network_policy" => 403,
                "hls_storage" | "hls_staging_io" | "hls_reveal" | "reveal" => 500,
                _ => 400,
            };
            (status, json!({"error": code, "message": message}))
        }
        ServiceError::NotFound => (404, json!({"error": "not_found"})),
        ServiceError::Conflict(msg) => (409, json!({"error": "conflict", "message": msg})),
        ServiceError::Internal(msg) => (500, json!({"error": "internal", "message": msg})),
        ServiceError::Handoff(HandoffError::NotFound) => {
            (404, json!({"error": "handoff_not_found"}))
        }
        ServiceError::Handoff(HandoffError::Conflict) => (
            409,
            json!({"error": "handoff_conflict", "message": "handoff_id already prepared with different parameters"}),
        ),
        ServiceError::Handoff(HandoffError::Closed(reason)) => (
            409,
            json!({
                "error": if reason == "expired" { "handoff_expired" } else { "handoff_abandoned" },
                "reason": reason,
            }),
        ),
        ServiceError::Handoff(HandoffError::KeyTaken) => (
            409,
            json!({"error": "handoff_key_taken", "message": "a task already exists under this handoff key"}),
        ),
        ServiceError::Handoff(HandoffError::AlreadyConfirmed) => (
            409,
            json!({"error": "handoff_confirmed", "message": "the task already exists; cancel the task instead"}),
        ),
    }
}

async fn write_json(stream: &mut TcpStream, status: u16, value: Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}
