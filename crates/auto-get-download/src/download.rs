use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;

use crate::engine::{self, EngineOutcome, TransferControl, DEFAULT_TOTAL_TIMEOUT};
use crate::publish::{self, ExpectedChecksum};
use crate::segments::{
    self, OriginBudget, SegmentRecord, SegmentSet, SegmentedOutcome, TransferLimits,
};
use crate::Source;

/// A whole file whose length and digest are known before transfer.
pub struct DownloadRequest<'a> {
    pub source: &'a Source,
    pub destination: &'a Path,
    pub bytes: u64,
    pub checksum: &'a ExpectedChecksum,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DownloadEvent {
    /// Bytes staged for the current attempt. Zero starts a fresh single-stream fallback.
    Downloading(u64),
    Verifying,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DownloadMode {
    Single,
    Parallel { parts: usize },
}

#[derive(Debug)]
pub struct TransferError {
    pub code: &'static str,
    pub message: String,
}

impl TransferError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransferError {}

impl From<io::Error> for TransferError {
    fn from(error: io::Error) -> Self {
        let code = if error.kind() == io::ErrorKind::AlreadyExists {
            "destination_exists"
        } else {
            segments::file_error_code(&error)
        };
        Self::new(code, error.to_string())
    }
}

/// Fetch, verify and publish a whole file without clobbering an existing destination.
///
/// The caller configures the client's proxy, TLS, redirect and timeout policy.
/// All partial files belong to this call. No download service or task store is required.
pub async fn download_file(
    client: &reqwest::Client,
    request: DownloadRequest<'_>,
    mut progress: impl FnMut(DownloadEvent),
) -> Result<DownloadMode, TransferError> {
    let DownloadRequest {
        source,
        destination,
        bytes,
        checksum,
    } = request;
    match std::fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(TransferError::new(
                "destination_exists",
                "destination exists",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".auto-get-")
        .tempdir_in(parent)?;
    let deadline = Instant::now() + DEFAULT_TOTAL_TIMEOUT;
    let limits = TransferLimits::default();
    let mut partitioned = None;
    if bytes >= limits.segment_threshold && segments::has_staging_space(destination, bytes, 2) {
        let budget = Arc::new(OriginBudget::new(
            limits.max_requests_global,
            limits.max_requests_origin,
        ));
        let permits = Arc::new(Semaphore::new(limits.max_segments));
        let probe = segments::probe_response(client, source, None, &permits, &budget, deadline)
            .await
            .map_err(|code| {
                TransferError::new(code, format!("could not probe download ({code})"))
            })?;
        if let Some((identity, final_source)) = probe {
            if identity.total != bytes {
                return Err(TransferError::new(
                    "length_mismatch",
                    "remote length does not match the expected length",
                ));
            }
            let segments = segments::plan_ranges(bytes, limits.max_segments)
                .into_iter()
                .enumerate()
                .map(|(idx, (start, end))| SegmentRecord {
                    idx,
                    gen: 0,
                    start,
                    end,
                    persisted: 0,
                })
                .collect::<Vec<_>>();
            let parts = segments.len();
            let set = SegmentSet {
                gen: 0,
                root: staging.path().join("ranges"),
                etag: identity.etag,
                total: bytes,
                segments,
            };
            std::fs::create_dir(&set.root)?;
            progress(DownloadEvent::Downloading(0));
            let outcome = segments::run_segmented(
                client,
                &final_source,
                &set,
                None,
                &limits,
                budget,
                Arc::new(TransferControl::new()),
                deadline,
                |_, _, written| progress(DownloadEvent::Downloading(written)),
            )
            .await;
            match outcome {
                SegmentedOutcome::Assembled { stage } => {
                    partitioned = Some((stage, DownloadMode::Parallel { parts }));
                }
                SegmentedOutcome::Fallback { .. }
                | SegmentedOutcome::Failed {
                    code: "transport" | "timeout",
                    resumable: true,
                    ..
                } if Instant::now() < deadline => std::fs::remove_dir_all(&set.root)?,
                SegmentedOutcome::Fallback { reason } => {
                    return Err(TransferError::new(
                        "timeout",
                        format!("could not restart the download ({reason})"),
                    ));
                }
                SegmentedOutcome::Failed { code, message, .. } => {
                    return Err(TransferError::new(code, message))
                }
                SegmentedOutcome::Canceled | SegmentedOutcome::Paused { .. } => {
                    return Err(TransferError::new("canceled", "download interrupted"));
                }
            }
        }
    }
    let (stage, mode) = match partitioned {
        Some(download) => download,
        None => {
            let stage = staging.path().join("whole-file");
            let outcome = engine::download_exact_to_stage(
                client,
                source,
                &stage,
                bytes,
                deadline,
                |written, _| progress(DownloadEvent::Downloading(written)),
            )
            .await;
            match outcome {
                EngineOutcome::Completed { .. } => (stage, DownloadMode::Single),
                EngineOutcome::Failed { code, message } => {
                    return Err(TransferError::new(code, message))
                }
                _ => return Err(TransferError::new("canceled", "download interrupted")),
            }
        }
    };
    progress(DownloadEvent::Verifying);
    if std::fs::metadata(&stage)?.len() != bytes {
        return Err(TransferError::new(
            "length_mismatch",
            "staged file does not match the expected length",
        ));
    }
    if !publish::file_matches(&stage, checksum)? {
        return Err(TransferError::new(
            "checksum_mismatch",
            "staged file does not match the expected checksum",
        ));
    }
    tempfile::TempPath::try_from_path(stage)?
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(mode)
}
