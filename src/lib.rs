pub mod bittorrent;
pub mod bt_publish;
pub mod bt_service;

pub mod hls;
mod hls_mux;
mod hls_net;
pub mod hls_service;
pub mod hosting;
pub mod http_api;
pub mod policy;

pub mod service;
pub mod store;
pub mod torrent;

use a2r_std::http::{transfer_download, transfer_wait_typed, TransferOutcome};
pub(crate) use auto_get_download::is_windows_device_name;
pub use auto_get_download::{engine, publish, segments, Source};
use std::{fmt, fs, io, path::Path};

#[derive(Debug)]
pub enum DownloadError {
    File(io::Error),
    UnexpectedStatus(u16),
    PartialResponse,
    Transfer(&'static str),
}

impl fmt::Display for DownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(error) => write!(formatter, "{error}"),
            Self::UnexpectedStatus(status) => {
                write!(formatter, "unexpected HTTP {status} (expected 200)")
            }
            Self::PartialResponse => formatter.write_str("response was not a complete file"),
            Self::Transfer(kind) => write!(formatter, "download failed ({kind})"),
        }
    }
}

impl std::error::Error for DownloadError {}

impl From<io::Error> for DownloadError {
    fn from(error: io::Error) -> Self {
        Self::File(error)
    }
}

/// Stream a complete response to a new destination and return its byte count.
pub fn download(source: &Source, destination: &Path) -> Result<u64, DownloadError> {
    match fs::symlink_metadata(destination) {
        Ok(_) => {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "destination exists").into())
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
    let payload = tempfile::NamedTempFile::new_in(staging.path())?.into_temp_path();
    let staging_path = payload.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "staging path must be Unicode")
    })?;
    let transfer = transfer_download(source.as_str(), staging_path, "{}");
    let receipt = transfer_wait_typed(&transfer);

    if let Some(status) = receipt.status.filter(|&status| status != 200) {
        return Err(DownloadError::UnexpectedStatus(status));
    }
    if receipt.kind != TransferOutcome::Success {
        let kind = receipt.error.map_or("unknown", |error| error.kind.as_str());
        return Err(DownloadError::Transfer(kind));
    }
    if receipt.status != Some(200)
        || receipt.total.is_some_and(|total| total != receipt.bytes)
        || receipt
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-range"))
    {
        return Err(DownloadError::PartialResponse);
    }

    payload
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(receipt.bytes)
}
