// src/segments.rs — conditional parallel byte-range transfer for one task.
//
// A task becomes segmented only after a `bytes=0-0` probe proved that the
// origin answers ranges with a strong ETag and an exact total. Every segment
// request is a bounded range guarded by `If-Range`, so a changed remote version
// turns into a plain 200 and the whole set is discarded for the single
// connection path. Only bytes synced to disk and reported through a checkpoint
// are reused after a pause, an interruption or a restart.

use crate::engine::{is_strong_etag, parse_content_range, TransferControl, DEFAULT_IDLE_TIMEOUT};
use crate::publish::{available_bytes, ExpectedChecksum};
use crate::Source;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

/// Files below this size stay on one connection.
pub const DEFAULT_SEGMENT_THRESHOLD: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_SEGMENTS: usize = 4;
/// In-flight data requests across all tasks, and across tasks of one origin.
pub const DEFAULT_MAX_REQUESTS_GLOBAL: usize = 16;
pub const DEFAULT_MAX_REQUESTS_ORIGIN: usize = 8;
/// Extra attempts per segment for interruptions that keep the checkpoint.
pub const DEFAULT_NETWORK_RETRIES: u32 = 3;
/// Bytes between disk syncs of a segment.
pub const CHECKPOINT_INTERVAL: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub struct TransferLimits {
    pub segment_threshold: u64,
    pub max_segments: usize,
    pub max_requests_global: usize,
    pub max_requests_origin: usize,
    pub network_retries: u32,
}

impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            segment_threshold: DEFAULT_SEGMENT_THRESHOLD,
            max_segments: DEFAULT_MAX_SEGMENTS,
            max_requests_global: DEFAULT_MAX_REQUESTS_GLOBAL,
            max_requests_origin: DEFAULT_MAX_REQUESTS_ORIGIN,
            network_retries: DEFAULT_NETWORK_RETRIES,
        }
    }
}

impl TransferLimits {
    pub fn normalized(mut self) -> Self {
        self.max_segments = self.max_segments.clamp(1, 16);
        self.max_requests_global = self.max_requests_global.max(1);
        self.max_requests_origin = self.max_requests_origin.max(1);
        self
    }
}

/// Contiguous, non-overlapping inclusive ranges covering `0..total`.
pub fn plan_ranges(total: u64, parts: usize) -> Vec<(u64, u64)> {
    let parts = parts.max(1) as u64;
    if total == 0 {
        return Vec::new();
    }
    let parts = parts.min(total);
    let base = total / parts;
    let extra = total % parts;
    let mut ranges = Vec::with_capacity(parts as usize);
    let mut start = 0u64;
    for index in 0..parts {
        let len = base + u64::from(index < extra);
        ranges.push((start, start + len - 1));
        start += len;
    }
    ranges
}

/// The per-task staging directory, on the same volume as the destination.
pub fn staging_root(destination: &Path, task_id: &str) -> PathBuf {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".auto-get-{task_id}"))
}

pub fn segment_path(root: &Path, idx: usize) -> PathBuf {
    root.join(format!("seg-{idx}"))
}

pub const ASSEMBLE_NAME: &str = "assemble.part";

/// One planned byte range of a segmented transfer and its durable progress.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::len_without_is_empty)]
pub struct SegmentRecord {
    pub idx: usize,
    pub gen: i64,
    /// Inclusive byte offsets of the range within the remote resource.
    pub start: u64,
    pub end: u64,
    /// Bytes flushed to disk and recorded here; the only bytes a resume trusts.
    pub persisted: u64,
}

impl SegmentRecord {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// Durable state of one segmented transfer, as resumed from the store.
#[derive(Debug, Clone)]
pub struct SegmentSet {
    pub gen: i64,
    pub root: PathBuf,
    pub etag: String,
    pub total: u64,
    pub segments: Vec<SegmentRecord>,
}

impl SegmentSet {
    pub fn persisted(&self) -> u64 {
        self.segments.iter().map(|segment| segment.persisted).sum()
    }
}

/// Bring a segment file in line with its checkpoint: the uncommitted tail is cut,
/// and a file shorter than its checkpoint is redone from the range start.
pub fn open_segment(path: &Path, persisted: u64) -> io::Result<(File, u64)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let len = file.metadata()?.len();
    let trusted = if len >= persisted { persisted } else { 0 };
    if len != trusted {
        file.set_len(trusted)?;
        file.sync_data()?;
    }
    file.seek(SeekFrom::Start(trusted))?;
    Ok((file, trusted))
}

/// Whether `path` is staging this task itself may own next to its destination:
/// its segment directory, or a `.part` file directly in the destination's
/// directory. A stored path that points anywhere else is never trusted.
pub fn is_owned_staging(task_id: &str, destination: &Path, path: &Path) -> bool {
    if path == staging_root(destination, task_id) {
        return true;
    }
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if path.parent() != Some(parent) {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".auto-get-") && name.ends_with(".part"))
}

/// Remove a task's staging: a single `.part` file or the segment directory.
pub fn remove_staging(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// Global and per-origin caps on in-flight data requests.
pub struct OriginBudget {
    global: Arc<Semaphore>,
    per_origin_limit: usize,
    origins: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl OriginBudget {
    pub fn new(global_limit: usize, per_origin_limit: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(global_limit.max(1))),
            per_origin_limit: per_origin_limit.max(1),
            origins: Mutex::new(HashMap::new()),
        }
    }

    /// Hold both request permits while opening or reading an HTTP response.
    pub async fn acquire(
        &self,
        origin_key: &str,
    ) -> (OwnedSemaphorePermit, OwnedSemaphorePermit) {
        let origin = {
            let mut origins = self.origins.lock().expect("origin budget lock");
            Arc::clone(
                origins
                    .entry(origin_key.to_owned())
                    .or_insert_with(|| Arc::new(Semaphore::new(self.per_origin_limit))),
            )
        };
        let global = self
            .global
            .clone()
            .acquire_owned()
            .await
            .expect("global budget is never closed");
        let origin = origin
            .acquire_owned()
            .await
            .expect("origin budget is never closed");
        (global, origin)
    }
}

/// What the probe established about the remote resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeIdentity {
    pub total: u64,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Range(RangeIdentity),
    /// Ranges are not usable here; the single connection path applies.
    Plain,
    Failed(&'static str),
}

/// Ask for the first byte only. A usable answer is a 206 for exactly `0-0`
/// with the full length and a strong ETag; `if_range` makes a changed version
/// answer 200 instead, which is reported as `Plain`.
pub async fn probe(
    client: &reqwest::Client,
    source: &Source,
    if_range: Option<&str>,
    task_permits: &Arc<Semaphore>,
    budget: &OriginBudget,
    deadline: Instant,
) -> Probe {
    match probe_response(client, source, if_range, task_permits, budget, deadline).await {
        Ok(Some((identity, final_source))) if final_source.as_str() == source.as_str() => {
            Probe::Range(identity)
        }
        Ok(_) => Probe::Plain,
        Err(code) => Probe::Failed(code),
    }
}

pub(crate) async fn probe_response(
    client: &reqwest::Client,
    source: &Source,
    if_range: Option<&str>,
    task_permits: &Arc<Semaphore>,
    budget: &OriginBudget,
    deadline: Instant,
) -> Result<Option<(RangeIdentity, Source)>, &'static str> {
    let Ok(task_permit) = task_permits.clone().acquire_owned().await else {
        return Err("canceled");
    };
    let (_global, _origin) = budget.acquire(source.origin_key().as_str()).await;
    drop(task_permit);
    let mut request = client
        .get(source.as_str())
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header(reqwest::header::RANGE, "bytes=0-0");
    if let Some(etag) = if_range.filter(|tag| is_strong_etag(tag)) {
        request = request.header(reqwest::header::IF_RANGE, etag);
    }
    let response = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline.min(Instant::now() + DEFAULT_IDLE_TIMEOUT)),
        request.send(),
    )
    .await;
    let response = match response {
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.is_timeout() => return Err("timeout"),
        Ok(Err(_)) => return Err("transport"),
        Err(_) => return Err("timeout"),
    };
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(None);
    }
    let Some((start, end, total)) = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range)
    else {
        return Ok(None);
    };
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|tag| is_strong_etag(tag));
    match (start, end, etag) {
        (0, 0, Some(etag)) => {
            let final_source = Source::parse(response.url().as_str()).map_err(|_| "transport")?;
            Ok(Some((
                RangeIdentity {
                    total,
                    etag: etag.to_owned(),
                },
                final_source,
            )))
        }
        _ => Ok(None),
    }
}

/// Free space check for a transfer that stages `copies` of the resource.
pub fn has_staging_space(destination: &Path, total: u64, copies: u64) -> bool {
    let needed = match total.checked_mul(copies) {
        Some(needed) => needed,
        None => return false,
    };
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty());
    match parent.and_then(available_bytes) {
        Some(available) => available >= needed,
        // Unknown capacity must not block the transfer; write errors report it.
        None => true,
    }
}

enum SegmentEnd {
    Done,
    Paused,
    Canceled,
    /// Another segment ended the generation; this one has no verdict.
    Aborted,
    /// Interruptions that exhausted the bounded retries; the checkpoint stays usable.
    Exhausted {
        code: &'static str,
        message: String,
    },
    Fallback {
        reason: &'static str,
    },
    Fatal {
        code: &'static str,
        message: String,
    },
}

struct Shared {
    client: reqwest::Client,
    url: String,
    origin_key: String,
    etag: String,
    total: u64,
    root: PathBuf,
    deadline: Instant,
    control: Arc<TransferControl>,
    abort: Arc<TransferControl>,
    task_permits: Arc<Semaphore>,
    budget: Arc<OriginBudget>,
    retries: u32,
    checkpoints: mpsc::UnboundedSender<(usize, u64)>,
}

pub fn file_error_code(error: &io::Error) -> &'static str {
    if error.kind() == io::ErrorKind::StorageFull {
        "insufficient_space"
    } else {
        "file"
    }
}

fn stop_reason(shared: &Shared, file: &mut File) -> Option<SegmentEnd> {
    if shared.control.is_canceled() {
        return Some(SegmentEnd::Canceled);
    }
    if shared.abort.is_canceled() {
        return Some(SegmentEnd::Aborted);
    }
    if shared.control.is_paused() {
        if let Err(error) = file.sync_data() {
            return Some(SegmentEnd::Fatal {
                code: file_error_code(&error),
                message: error.to_string(),
            });
        }
        return Some(SegmentEnd::Paused);
    }
    None
}

async fn transfer_segment(
    shared: Arc<Shared>,
    range: (u64, u64),
    idx: usize,
    mut persisted: u64,
) -> SegmentEnd {
    let (start, end) = range;
    let len = end - start + 1;
    let mut file = match open_segment(&segment_path(&shared.root, idx), persisted) {
        Ok((file, trusted)) => {
            persisted = trusted;
            file
        }
        Err(error) => {
            return SegmentEnd::Fatal {
                code: file_error_code(&error),
                message: error.to_string(),
            }
        }
    };
    let checkpoint = |file: &mut File, persisted: u64| -> Result<(), io::Error> {
        file.sync_data()?;
        let _ = shared.checkpoints.send((idx, persisted));
        Ok(())
    };
    if persisted == len {
        return match checkpoint(&mut file, persisted) {
            Ok(()) => SegmentEnd::Done,
            Err(error) => SegmentEnd::Fatal {
                code: file_error_code(&error),
                message: error.to_string(),
            },
        };
    }

    let mut attempts_left = shared.retries.saturating_add(1);
    let mut backoff = Duration::from_millis(200);
    loop {
        if let Some(stop) = stop_reason(&shared, &mut file) {
            return match stop {
                SegmentEnd::Paused => match checkpoint(&mut file, persisted) {
                    Ok(()) => SegmentEnd::Paused,
                    Err(error) => SegmentEnd::Fatal {
                        code: file_error_code(&error),
                        message: error.to_string(),
                    },
                },
                other => other,
            };
        }
        if Instant::now() >= shared.deadline {
            let _ = checkpoint(&mut file, persisted);
            return SegmentEnd::Exhausted {
                code: "timeout",
                message: "download failed (timeout)".to_owned(),
            };
        }
        if attempts_left == 0 {
            let _ = checkpoint(&mut file, persisted);
            return SegmentEnd::Exhausted {
                code: "transport",
                message: "download failed (transport)".to_owned(),
            };
        }
        attempts_left -= 1;

        // The request waits for the task and origin budgets; pause, cancel and
        // abort interrupt the wait.
        let permits = {
            let notified = shared.control.wait_paused_or_canceled();
            let aborted = shared.abort.wait_paused_or_canceled();
            tokio::pin!(notified, aborted);
            let task_permit = shared.task_permits.clone().acquire_owned();
            tokio::select! {
                task_permit = task_permit => task_permit,
                _ = &mut notified => continue,
                _ = &mut aborted => continue,
            }
        };
        let Ok(task_permit) = permits else {
            return SegmentEnd::Canceled;
        };
        let budget = {
            let notified = shared.control.wait_paused_or_canceled();
            let aborted = shared.abort.wait_paused_or_canceled();
            tokio::pin!(notified, aborted);
            tokio::select! {
                permits = shared.budget.acquire(&shared.origin_key) => Some(permits),
                _ = &mut notified => None,
                _ = &mut aborted => None,
            }
        };
        let Some((_global, _origin)) = budget else {
            continue;
        };

        let request = shared
            .client
            .get(&shared.url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::IF_RANGE, shared.etag.as_str())
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", start + persisted, end),
            );
        let now = Instant::now();
        let step_timeout = (shared.deadline - now).min(DEFAULT_IDLE_TIMEOUT);
        let response = tokio::time::timeout(step_timeout, request.send()).await;
        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => {
                drop(task_permit);
                if let Err(error) = checkpoint(&mut file, persisted) {
                    return SegmentEnd::Fatal {
                        code: file_error_code(&error),
                        message: error.to_string(),
                    };
                }
                if attempts_left > 0 {
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = shared.control.wait_paused_or_canceled() => {}
                        _ = shared.abort.wait_paused_or_canceled() => {}
                    }
                    backoff = (backoff * 3).min(Duration::from_secs(5));
                }
                continue;
            }
            Err(_) => {
                drop(task_permit);
                if let Err(error) = checkpoint(&mut file, persisted) {
                    return SegmentEnd::Fatal {
                        code: file_error_code(&error),
                        message: error.to_string(),
                    };
                }
                if attempts_left == 0 {
                    return SegmentEnd::Exhausted {
                        code: "timeout",
                        message: "download failed (timeout)".to_owned(),
                    };
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shared.control.wait_paused_or_canceled() => {}
                    _ = shared.abort.wait_paused_or_canceled() => {}
                }
                backoff = (backoff * 3).min(Duration::from_secs(5));
                continue;
            }
        };
        drop(task_permit);

        let status = response.status();
        let verdict = if response.url().as_str() != shared.url {
            Some("redirected")
        } else if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range);
            let etag_ok = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(|tag| is_strong_etag(tag) && tag.trim() == shared.etag)
                .unwrap_or(true);
            let length_ok = response
                .content_length()
                .map(|declared| declared == len - persisted)
                .unwrap_or(true);
            match range {
                Some((s, e, total))
                    if s == start + persisted && e == end && total == shared.total =>
                {
                    if etag_ok && length_ok {
                        None
                    } else {
                        Some("invalid_partial_response")
                    }
                }
                _ => Some("invalid_partial_response"),
            }
        } else if status == reqwest::StatusCode::OK {
            // The origin ignored the range, or `If-Range` rejected a changed version.
            Some("range_ignored")
        } else if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            Some("range_not_satisfiable")
        } else if status == reqwest::StatusCode::REQUEST_TIMEOUT || status.is_server_error() {
            // Transient; count as an interruption that keeps the checkpoint.
            None
        } else {
            return SegmentEnd::Fatal {
                code: "http_status",
                message: format!("unexpected HTTP {}", status.as_u16()),
            };
        };
        if let Some(reason) = verdict {
            return SegmentEnd::Fallback { reason };
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            let _ = checkpoint(&mut file, persisted);
            if attempts_left > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shared.control.wait_paused_or_canceled() => {}
                    _ = shared.abort.wait_paused_or_canceled() => {}
                }
                backoff = (backoff * 3).min(Duration::from_secs(5));
            }
            continue;
        }

        let mut response = response;
        let mut failure: Option<(&'static str, String)> = None;
        loop {
            let notified = shared.control.wait_paused_or_canceled();
            let aborted = shared.abort.wait_paused_or_canceled();
            tokio::pin!(notified, aborted);
            let step_timeout = (shared.deadline - Instant::now()).min(DEFAULT_IDLE_TIMEOUT);
            let chunk = tokio::select! {
                chunk = tokio::time::timeout(step_timeout, response.chunk()) => Some(chunk),
                _ = &mut notified => None,
                _ = &mut aborted => None,
            };
            let chunk = match chunk {
                Some(chunk) => chunk,
                None => {
                    // Control arrived: drop the stream, keep what was synced, re-check.
                    if let Err(error) = checkpoint(&mut file, persisted) {
                        return SegmentEnd::Fatal {
                            code: file_error_code(&error),
                            message: error.to_string(),
                        };
                    }
                    break;
                }
            };
            match chunk {
                Ok(Ok(Some(bytes))) => {
                    let next = persisted + bytes.len() as u64;
                    if next > len {
                        // More bytes than the bounded range declared.
                        return SegmentEnd::Fallback {
                            reason: "invalid_partial_response",
                        };
                    }
                    if let Err(error) = file.write_all(&bytes) {
                        return SegmentEnd::Fatal {
                            code: file_error_code(&error),
                            message: error.to_string(),
                        };
                    }
                    persisted = next;
                    // A checkpoint at every crossed 256 KiB boundary.
                    if persisted / CHECKPOINT_INTERVAL
                        != (persisted - bytes.len() as u64) / CHECKPOINT_INTERVAL
                    {
                        if let Err(error) = checkpoint(&mut file, persisted) {
                            return SegmentEnd::Fatal {
                                code: file_error_code(&error),
                                message: error.to_string(),
                            };
                        }
                    }
                }
                Ok(Ok(None)) => {
                    if persisted == len {
                        if let Err(error) = file.sync_all() {
                            return SegmentEnd::Fatal {
                                code: file_error_code(&error),
                                message: error.to_string(),
                            };
                        }
                        let _ = shared.checkpoints.send((idx, persisted));
                        return SegmentEnd::Done;
                    }
                    // The body ended early: keep the synced prefix and ask again.
                    failure = Some((
                        "transport",
                        "download failed (truncated segment)".to_owned(),
                    ));
                    break;
                }
                Ok(Err(_)) => {
                    failure = Some(("transport", "download failed (transport)".to_owned()));
                    break;
                }
                Err(_) => {
                    failure = Some(("timeout", "download failed (idle timeout)".to_owned()));
                    break;
                }
            }
        }
        if let Err(error) = checkpoint(&mut file, persisted) {
            return SegmentEnd::Fatal {
                code: file_error_code(&error),
                message: error.to_string(),
            };
        }
        // No backoff after the last attempt: the loop top reports exhaustion.
        if failure.take().is_some() && attempts_left > 0 {
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = shared.control.wait_paused_or_canceled() => {}
                _ = shared.abort.wait_paused_or_canceled() => {}
            }
            backoff = (backoff * 3).min(Duration::from_secs(5));
        }
    }
}

pub enum SegmentedOutcome {
    /// Every segment matched its range and the assembled file is synced.
    Assembled {
        stage: PathBuf,
    },
    Paused {
        persisted: u64,
    },
    Canceled,
    Failed {
        code: &'static str,
        message: String,
        /// The checkpoint is intact and a user retry may reuse it.
        resumable: bool,
    },
    /// The remote no longer matches the planned identity; start one connection.
    Fallback {
        reason: &'static str,
    },
}

#[allow(clippy::too_many_arguments)]
pub async fn run_segmented(
    client: &reqwest::Client,
    source: &Source,
    set: &SegmentSet,
    expected: Option<&ExpectedChecksum>,
    limits: &TransferLimits,
    budget: Arc<OriginBudget>,
    control: Arc<TransferControl>,
    deadline: Instant,
    mut on_checkpoint: impl FnMut(usize, u64, u64),
) -> SegmentedOutcome {
    let abort = Arc::new(TransferControl::new());
    let (checkpoints, mut events) = mpsc::unbounded_channel::<(usize, u64)>();
    let shared = Arc::new(Shared {
        client: client.clone(),
        url: source.as_str().to_owned(),
        origin_key: source.origin_key(),
        etag: set.etag.clone(),
        total: set.total,
        root: set.root.clone(),
        deadline,
        control: control.clone(),
        abort: abort.clone(),
        task_permits: Arc::new(Semaphore::new(limits.max_segments)),
        budget,
        retries: limits.network_retries,
        checkpoints,
    });
    let mut persisted: Vec<u64> = set
        .segments
        .iter()
        .map(|segment| segment.persisted)
        .collect();
    let mut sum = persisted.iter().sum::<u64>();

    let mut workers = JoinSet::new();
    for segment in &set.segments {
        let shared = Arc::clone(&shared);
        workers.spawn(transfer_segment(
            shared,
            (segment.start, segment.end),
            segment.idx,
            segment.persisted,
        ));
    }
    let mut remaining = set.segments.len();
    let mut fallback: Option<&'static str> = None;
    let mut failure: Option<(&'static str, String, bool)> = None;
    let mut fatal = false;
    while remaining > 0 {
        tokio::select! {
            event = events.recv() => {
                if let Some((idx, bytes)) = event {
                    if idx < persisted.len() {
                        sum = sum - persisted[idx] + bytes;
                        persisted[idx] = bytes;
                        on_checkpoint(idx, bytes, sum);
                    }
                }
            }
            joined = workers.join_next(), if !workers.is_empty() => {
                remaining -= 1;
                let end = match joined {
                    Some(Ok(end)) => end,
                    _ => {
                        failure = Some(("internal", "segment worker panicked".to_owned(), false));
                        fatal = true;
                        abort.request_cancel();
                        continue;
                    }
                };
                match end {
                    SegmentEnd::Done => {}
                    SegmentEnd::Paused => {}
                    SegmentEnd::Aborted => {}
                    SegmentEnd::Canceled => {}
                    SegmentEnd::Fallback { reason } => {
                        if fallback.is_none() {
                            fallback = Some(reason);
                        }
                        abort.request_cancel();
                    }
                    SegmentEnd::Exhausted { code, message } => {
                        if failure.is_none() {
                            failure = Some((code, message, true));
                        }
                        abort.request_cancel();
                    }
                    SegmentEnd::Fatal { code, message } => {
                        if !fatal {
                            failure = Some((code, message, false));
                            fatal = true;
                        }
                        abort.request_cancel();
                    }
                }
            }
        }
    }
    // Checkpoints sent before a worker exited may still be queued.
    while let Ok((idx, bytes)) = events.try_recv() {
        if idx < persisted.len() {
            sum = sum - persisted[idx] + bytes;
            persisted[idx] = bytes;
            on_checkpoint(idx, bytes, sum);
        }
    }
    let _ = abort;

    if control.is_canceled() {
        return SegmentedOutcome::Canceled;
    }
    if let Some(reason) = fallback {
        return SegmentedOutcome::Fallback { reason };
    }
    if let Some((code, message, resumable)) = failure {
        return SegmentedOutcome::Failed {
            code,
            message,
            resumable,
        };
    }
    if control.is_paused() {
        return SegmentedOutcome::Paused { persisted: sum };
    }
    assemble(set, expected, &control).await
}

async fn assemble(
    set: &SegmentSet,
    expected: Option<&ExpectedChecksum>,
    control: &TransferControl,
) -> SegmentedOutcome {
    let failed = |code: &'static str, message: String| SegmentedOutcome::Failed {
        code,
        message,
        resumable: false,
    };
    let stage = set.root.join(ASSEMBLE_NAME);
    let mut out = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&stage)
    {
        Ok(out) => out,
        Err(error) => return failed(file_error_code(&error), error.to_string()),
    };
    let _ = expected;
    let mut assembled = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    for segment in &set.segments {
        if control.is_canceled() {
            drop(out);
            let _ = fs::remove_file(&stage);
            return SegmentedOutcome::Canceled;
        }
        let mut file = match File::open(segment_path(&set.root, segment.idx)) {
            Ok(file) => file,
            Err(error) => return failed("file", error.to_string()),
        };
        let mut copied = 0u64;
        loop {
            let read = match file.read(&mut buffer) {
                Ok(read) => read,
                Err(error) => return failed("file", error.to_string()),
            };
            if read == 0 {
                break;
            }
            copied += read as u64;
            if copied > segment.len() {
                return failed(
                    "invalid_partial_response",
                    "segment file longer than its range".to_owned(),
                );
            }
            if let Err(error) = out.write_all(&buffer[..read]) {
                return failed(file_error_code(&error), error.to_string());
            }
        }
        if copied != segment.len() {
            return failed(
                "invalid_partial_response",
                format!("segment {} is incomplete", segment.idx),
            );
        }
        assembled += copied;
    }
    if assembled != set.total {
        return failed(
            "truncated_response",
            "download failed (assembled length mismatch)".to_owned(),
        );
    }
    if let Err(error) = out.flush().and_then(|_| out.sync_all()) {
        return failed(file_error_code(&error), error.to_string());
    }
    SegmentedOutcome::Assembled { stage }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_contiguous_complete_and_bounded() {
        assert_eq!(
            plan_ranges(100, 4),
            vec![(0, 24), (25, 49), (50, 74), (75, 99)]
        );
        assert_eq!(plan_ranges(3, 4), vec![(0, 0), (1, 1), (2, 2)]);
        assert_eq!(plan_ranges(7, 1), vec![(0, 6)]);
        assert!(plan_ranges(0, 4).is_empty());
        for (total, parts) in [(1u64 << 40, 4usize), (10, 3), (5, 16)] {
            let ranges = plan_ranges(total, parts);
            let mut next = 0;
            for (start, end) in ranges {
                assert_eq!(start, next);
                assert!(end >= start);
                next = end + 1;
            }
            assert_eq!(next, total);
        }
    }

    #[test]
    fn production_defaults_match_the_service_limits() {
        let limits = TransferLimits::default().normalized();
        assert_eq!(limits.segment_threshold, 16 * 1024 * 1024);
        assert_eq!(limits.max_segments, 4);
        assert_eq!(limits.max_requests_global, 16);
        assert_eq!(limits.max_requests_origin, 8);
        assert_eq!(limits.network_retries, 3);
        assert_eq!(limits.max_segments * 4, limits.max_requests_global);
        assert_eq!(limits.max_segments * 2, limits.max_requests_origin);
    }
}
