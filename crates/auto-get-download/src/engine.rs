use crate::publish::{
    available_bytes, publish_staged, ExpectedChecksum, PublishError, PublishIntent, PublishOutcome,
};
use crate::Source;
use reqwest::StatusCode;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::Builder;
use tokio::sync::Notify;

pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct TransferControl {
    pause_flag: AtomicBool,
    cancel_flag: AtomicBool,
    pub(crate) notify: Notify,
}

impl TransferControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request_pause(&self) {
        self.pause_flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn request_cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_paused(&self) -> bool {
        self.pause_flag.load(Ordering::SeqCst)
    }

    /// Resolves once a pause or cancel request arrives. The wait is registered
    /// before the flags are read, so a request made just before is not lost.
    pub async fn wait_paused_or_canceled(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        if self.is_paused() || self.is_canceled() {
            return;
        }
        notified.await;
    }

    pub fn is_canceled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub part_path: PathBuf,
    pub bytes_written: u64,
    pub total_bytes: Option<u64>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineOutcome {
    Completed {
        bytes_written: u64,
        total_bytes: Option<u64>,
    },
    Paused(Checkpoint),
    Canceled,
    Failed {
        code: &'static str,
        message: String,
    },
}

pub fn is_strong_etag(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && !trimmed.starts_with("W/")
        && !trimmed.starts_with("w/")
}

pub fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?.trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let total: u64 = total_part.trim().parse().ok()?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end: u64 = end_s.trim().parse().ok()?;
    if end < start || total <= end {
        return None;
    }
    Some((start, end, total))
}

pub fn parse_416_total(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes ")?.trim();
    let total_part = rest.strip_prefix("*/")?;
    total_part.trim().parse().ok()
}

pub struct ResumeInput<'a> {
    pub existing_part: Option<&'a Path>,
    pub expected_offset: u64,
    pub expected_total: Option<u64>,
    pub expected_etag: Option<&'a str>,
    /// Verified over the whole staged file before it is published.
    pub expected_checksum: Option<&'a ExpectedChecksum>,
    /// Sees the publish intent just before the stage is linked.
    pub publish_recorder:
        Option<&'a (dyn Fn(PublishIntent) -> Result<(), PublishError> + Send + Sync)>,
}

pub async fn run_resumable_download<F>(
    client: &reqwest::Client,
    source: &Source,
    destination: &Path,
    resume: ResumeInput<'_>,
    control: Arc<TransferControl>,
    on_progress: F,
) -> EngineOutcome
where
    F: FnMut(u64, Option<u64>),
{
    run_download(
        client,
        source,
        destination,
        resume,
        control,
        None,
        Instant::now() + DEFAULT_TOTAL_TIMEOUT,
        on_progress,
    )
    .await
}

pub(crate) async fn download_exact_to_stage(
    client: &reqwest::Client,
    source: &Source,
    destination: &Path,
    bytes: u64,
    deadline: Instant,
    on_progress: impl FnMut(u64, Option<u64>),
) -> EngineOutcome {
    let fresh = ResumeInput {
        existing_part: None,
        expected_offset: 0,
        expected_total: None,
        expected_etag: None,
        expected_checksum: None,
        publish_recorder: None,
    };
    run_download(
        client,
        source,
        destination,
        fresh,
        Arc::new(TransferControl::new()),
        Some(bytes),
        deadline,
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_download(
    client: &reqwest::Client,
    source: &Source,
    destination: &Path,
    resume: ResumeInput<'_>,
    control: Arc<TransferControl>,
    exact_bytes: Option<u64>,
    deadline: Instant,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> EngineOutcome {
    match fs::symlink_metadata(destination) {
        Ok(_) => {
            return EngineOutcome::Failed {
                code: "destination_exists",
                message: "destination exists".to_owned(),
            };
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return EngineOutcome::Failed {
                code: "file",
                message: error.to_string(),
            };
        }
    }

    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut resume_mode = false;
    let mut offset = 0u64;
    let mut part_path: Option<PathBuf> = None;
    let strong_etag = resume
        .expected_etag
        .filter(|tag| is_strong_etag(tag))
        .map(str::to_owned);

    if let (Some(existing), Some(tag)) = (resume.existing_part, strong_etag.as_deref()) {
        if resume.expected_offset > 0 {
            if let Ok(meta) = fs::metadata(existing) {
                if meta.len() == resume.expected_offset {
                    resume_mode = true;
                    offset = resume.expected_offset;
                    part_path = Some(existing.to_path_buf());
                    let _ = tag;
                }
            }
        }
    }

    if !resume_mode {
        if let Some(existing) = resume.existing_part {
            let _ = fs::remove_file(existing);
        }
        let temp_file = match Builder::new()
            .prefix(".auto-get-")
            .suffix(".part")
            .tempfile_in(parent)
        {
            Ok(file) => file,
            Err(error) => {
                return EngineOutcome::Failed {
                    code: "file",
                    message: error.to_string(),
                };
            }
        };
        let kept = match temp_file.into_temp_path().keep() {
            Ok(path) => path,
            Err(error) => {
                return EngineOutcome::Failed {
                    code: "file",
                    message: error.error.to_string(),
                };
            }
        };
        part_path = Some(kept);
    }

    let part_path = part_path.expect("part_path initialized");
    let mut request = client
        .get(source.as_str())
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    if resume_mode {
        let etag = strong_etag.as_deref().expect("strong_etag in resume_mode");
        request = request
            .header(reqwest::header::RANGE, format!("bytes={offset}-"))
            .header(reqwest::header::IF_RANGE, etag);
    }

    let response = tokio::select! {
        res = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), request.send()) => {
            match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(_)) => {
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: "transport",
                        message: "download failed (transport)".to_owned(),
                    };
                }
                Err(_) => {
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: "timeout",
                        message: "download failed (timeout)".to_owned(),
                    };
                }
            }
        }
        _ = control.notify.notified() => {
            if control.is_canceled() {
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Canceled;
            }
            if control.is_paused() && resume_mode {
                return EngineOutcome::Paused(Checkpoint {
                    part_path,
                    bytes_written: offset,
                    total_bytes: resume.expected_total,
                    etag: strong_etag,
                });
            }
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Paused(Checkpoint {
                part_path,
                bytes_written: 0,
                total_bytes: None,
                etag: None,
            });
        }
    };

    let status = response.status();
    let mut bytes_written;
    let total_bytes;
    let mut active_etag: Option<String> = None;
    let mut file: Option<File> = None;
    let mut skip_streaming = false;

    if status == StatusCode::PARTIAL_CONTENT {
        if !resume_mode {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "http_status",
                message: "unexpected HTTP 206 (expected 200)".to_owned(),
            };
        }
        let cr = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        let Some((start, end, total)) = cr else {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "invalid_partial_response",
                message: "invalid Content-Range on 206 response".to_owned(),
            };
        };
        if start != offset || resume.expected_total.is_some_and(|exp| exp != total) {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "invalid_partial_response",
                message: "Content-Range offset or total mismatch".to_owned(),
            };
        }
        if let Some(resp_etag) = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
        {
            if !is_strong_etag(resp_etag)
                || strong_etag
                    .as_deref()
                    .is_some_and(|e| e != resp_etag.trim())
            {
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "invalid_partial_response",
                    message: "ETag mismatch on 206 response".to_owned(),
                };
            }
        }
        let _ = end;
        match OpenOptions::new().write(true).append(true).open(&part_path) {
            Ok(opened) => file = Some(opened),
            Err(error) => {
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "file",
                    message: error.to_string(),
                };
            }
        }
        bytes_written = offset;
        total_bytes = Some(total);
        active_etag = strong_etag;
    } else if status == StatusCode::OK {
        if !resume_mode
            && response
                .headers()
                .contains_key(reqwest::header::CONTENT_RANGE)
        {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "partial_response",
                message: "response was not a complete file".to_owned(),
            };
        }
        match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
        {
            Ok(opened) => file = Some(opened),
            Err(error) => {
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "file",
                    message: error.to_string(),
                };
            }
        }
        bytes_written = 0;
        let declared_bytes = response.content_length();
        if let Some(expected) = exact_bytes {
            if declared_bytes.is_some_and(|declared| declared != expected) {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "length_mismatch",
                    message: "response length does not match the expected length".to_owned(),
                };
            }
        }
        total_bytes = exact_bytes.or(declared_bytes);
        active_etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .filter(|v| is_strong_etag(v))
            .map(|v| v.trim().to_owned());
    } else if status == StatusCode::RANGE_NOT_SATISFIABLE && resume_mode {
        let cr_total = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_416_total);
        let disk_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        let proven_complete = disk_len == offset
            && offset > 0
            && (resume.expected_total == Some(offset) || cr_total == Some(offset));
        if !proven_complete {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "range_not_satisfiable",
                message: "HTTP 416 without complete local file".to_owned(),
            };
        }
        bytes_written = offset;
        total_bytes = Some(offset);
        skip_streaming = true;
    } else {
        let _ = fs::remove_file(&part_path);
        return EngineOutcome::Failed {
            code: "http_status",
            message: format!("unexpected HTTP {}", status.as_u16()),
        };
    }

    if let Some(total) = total_bytes.filter(|total| *total > bytes_written) {
        // The staged file still has to hold the rest of the resource.
        if available_bytes(parent).is_some_and(|free| free < total - bytes_written) {
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "insufficient_space",
                message: "not enough free space for the remaining bytes".to_owned(),
            };
        }
    }

    if !skip_streaming {
        let mut resp = response;
        let mut out_file = file.expect("file opened for streaming");
        on_progress(bytes_written, total_bytes);

        loop {
            if control.is_canceled() {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Canceled;
            }
            if control.is_paused() {
                if let Err(error) = out_file.flush().and_then(|_| out_file.sync_data()) {
                    drop(out_file);
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: "file",
                        message: error.to_string(),
                    };
                }
                return EngineOutcome::Paused(Checkpoint {
                    part_path,
                    bytes_written,
                    total_bytes,
                    etag: active_etag,
                });
            }

            let now = Instant::now();
            if now >= deadline {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "timeout",
                    message: "download failed (timeout)".to_owned(),
                };
            }
            let step_timeout = (deadline - now).min(DEFAULT_IDLE_TIMEOUT);

            let chunk_res = tokio::select! {
                res = tokio::time::timeout(step_timeout, resp.chunk()) => res,
                _ = control.notify.notified() => {
                    continue;
                }
            };

            let chunk = match chunk_res {
                Ok(Ok(Some(bytes))) => bytes,
                Ok(Ok(None)) => break,
                Ok(Err(_)) => {
                    drop(out_file);
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: "transport",
                        message: "download failed (transport)".to_owned(),
                    };
                }
                Err(_) => {
                    drop(out_file);
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: "timeout",
                        message: "download failed (idle timeout)".to_owned(),
                    };
                }
            };

            let next_bytes = match bytes_written.checked_add(chunk.len() as u64) {
                Some(v) if v <= exact_bytes.unwrap_or(DEFAULT_MAX_BYTES) => v,
                _ => {
                    drop(out_file);
                    let _ = fs::remove_file(&part_path);
                    return EngineOutcome::Failed {
                        code: if exact_bytes.is_some() {
                            "length_mismatch"
                        } else {
                            "budget"
                        },
                        message: if exact_bytes.is_some() {
                            "download exceeded the expected length".to_owned()
                        } else {
                            "download exceeded 1 GiB limit".to_owned()
                        },
                    };
                }
            };

            if let Err(error) = out_file.write_all(&chunk) {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return EngineOutcome::Failed {
                    code: "file",
                    message: error.to_string(),
                };
            }
            bytes_written = next_bytes;
            on_progress(bytes_written, total_bytes);
        }

        if total_bytes.is_some_and(|total| total != bytes_written) {
            drop(out_file);
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "truncated_response",
                message: "download failed (truncated)".to_owned(),
            };
        }

        if let Err(error) = out_file.flush().and_then(|_| out_file.sync_all()) {
            drop(out_file);
            let _ = fs::remove_file(&part_path);
            return EngineOutcome::Failed {
                code: "file",
                message: error.to_string(),
            };
        }
    }

    if control.is_canceled() {
        let _ = fs::remove_file(&part_path);
        return EngineOutcome::Canceled;
    }

    if exact_bytes.is_some() {
        // The embedded caller owns this private staging directory and verifies the
        // completed file before making it visible at its external destination.
        return match fs::rename(&part_path, destination) {
            Ok(()) => EngineOutcome::Completed {
                bytes_written,
                total_bytes,
            },
            Err(error) => EngineOutcome::Failed {
                code: "file",
                message: error.to_string(),
            },
        };
    }

    let recorder = resume.publish_recorder;
    match publish_staged(
        destination,
        &part_path,
        resume.expected_checksum,
        |intent| match recorder {
            Some(record) => record(intent),
            None => Ok(()),
        },
    ) {
        PublishOutcome::Published { .. } => EngineOutcome::Completed {
            bytes_written,
            total_bytes,
        },
        PublishOutcome::DestinationExists => {
            let _ = fs::remove_file(&part_path);
            EngineOutcome::Failed {
                code: "destination_exists",
                message: "destination exists".to_owned(),
            }
        }
        PublishOutcome::Failed((code, message)) => {
            let _ = fs::remove_file(&part_path);
            EngineOutcome::Failed { code, message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strong_etag_rejects_weak_and_unquoted() {
        assert!(is_strong_etag("\"abc-123\""));
        assert!(is_strong_etag(" \"xyz\" "));
        assert!(!is_strong_etag("W/\"abc-123\""));
        assert!(!is_strong_etag("w/\"abc-123\""));
        assert!(!is_strong_etag("abc"));
        assert!(!is_strong_etag("\""));
    }

    #[test]
    fn content_range_parsers_validate_bounds() {
        assert_eq!(parse_content_range("bytes 0-99/200"), Some((0, 99, 200)));
        assert_eq!(parse_content_range("bytes 10-5/20"), None);
        assert_eq!(parse_content_range("bytes 0-20/20"), None);
        assert_eq!(parse_content_range("bytes */200"), None);
        assert_eq!(parse_416_total("bytes */200"), Some(200));
        assert_eq!(parse_416_total("bytes 0-1/200"), None);
    }
}
