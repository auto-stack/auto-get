//! HTTP transfer engine shared by AutoGet and embedded download consumers.

mod download;
pub mod engine;
pub mod publish;
pub mod segments;
mod source;

pub use download::{download_file, DownloadEvent, DownloadMode, DownloadRequest, TransferError};
pub use source::{is_windows_device_name, Source};
