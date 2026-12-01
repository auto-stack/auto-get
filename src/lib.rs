pub mod bittorrent;
pub mod bt_publish;
pub mod bt_service;
pub mod engine;
pub mod hosting;
pub mod hls;
pub mod hls_service;
mod hls_net;
mod hls_mux;
pub mod http_api;
pub mod policy;
pub mod publish;
pub mod segments;
pub mod service;
pub mod store;
pub mod torrent;

use a2r_std::http::{transfer_download, transfer_wait_typed, TransferOutcome};
use percent_encoding::percent_decode_str;
use std::{fmt, fs, io, path::Path};
use url::Url;

/// A validated HTTP(S) source for a full-file download.
pub struct Source(Url);

impl Source {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn origin_key(&self) -> String {
        self.0.origin().ascii_serialization()
    }
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let mut url = Url::parse(input).map_err(|_| "expected an HTTP(S) URL")?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err("expected an HTTP(S) URL");
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("URL credentials are unsupported");
        }
        url.set_fragment(None);
        Ok(Self(url))
    }

    pub fn suggested_filename(&self) -> Result<String, &'static str> {
        const INVALID: &str = "URL has an invalid filename. Specify a path with -O";

        let segment = self.0.path().rsplit('/').next().unwrap_or_default();
        if segment.is_empty() {
            return Ok("index.html".to_owned());
        }
        let name = percent_decode_str(segment)
            .decode_utf8()
            .map_err(|_| INVALID)?;
        if name.ends_with(['.', ' '])
            || name.chars().any(|character| {
                character.is_control()
                    || matches!(
                        character,
                        '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                    )
            })
            || is_windows_device_name(&name)
        {
            return Err(INVALID);
        }
        Ok(name.into_owned())
    }
}

fn is_windows_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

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
    let transfer = transfer_download(source.0.as_str(), staging_path, "{}");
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
