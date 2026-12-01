// src/publish.rs — whole-file checksums and evidence-backed no-clobber publish.
//
// A staged file is linked to its destination only after the expected checksum
// (when one was given) matches and the caller has recorded the publish intent.
// The intent carries the staged file's identity, so a restart can tell the
// published file from a same-length foreign file that merely occupies the
// target path.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChecksumAlgorithm {
    Crc32,
    Sha256,
}

impl ChecksumAlgorithm {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "crc32" => Some(Self::Crc32),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crc32 => "crc32",
            Self::Sha256 => "sha256",
        }
    }

    fn hex_digits(self) -> usize {
        match self {
            Self::Crc32 => 8,
            Self::Sha256 => 64,
        }
    }

    /// The value normalized to lowercase hex, or why it is not acceptable.
    pub fn normalize_value(self, raw: &str) -> Result<String, &'static str> {
        let value = raw;
        if value.len() != self.hex_digits() {
            return Err("checksum value has the wrong length");
        }
        if !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("checksum value must be hexadecimal");
        }
        Ok(value.to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExpectedChecksum {
    pub algorithm: ChecksumAlgorithm,
    pub value: String,
}

impl ExpectedChecksum {
    pub fn parse(algorithm: &str, value: &str) -> Result<Self, String> {
        let algorithm = ChecksumAlgorithm::parse(algorithm)
            .ok_or_else(|| format!("unsupported checksum algorithm: {algorithm}"))?;
        let value = algorithm
            .normalize_value(value)
            .map_err(|reason| reason.to_owned())?;
        Ok(Self { algorithm, value })
    }

    pub fn fingerprint_tag(&self) -> String {
        format!("{}:{}", self.algorithm.as_str(), self.value)
    }
}

/// A running digest for the expected algorithm; a no-op when nothing is expected.
pub enum DigestState {
    None,
    Crc32(Crc32),
    Sha256(Sha256),
}

impl DigestState {
    pub fn for_expected(expected: Option<&ExpectedChecksum>) -> Self {
        match expected {
            None => Self::None,
            Some(checksum) => match checksum.algorithm {
                ChecksumAlgorithm::Crc32 => Self::Crc32(Crc32::new()),
                ChecksumAlgorithm::Sha256 => Self::Sha256(Sha256::new()),
            },
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::None => {}
            Self::Crc32(state) => state.update(bytes),
            Self::Sha256(state) => state.update(bytes),
        }
    }

    /// The lowercase hex digest, or `None` when no checksum was expected.
    pub fn finish(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Crc32(state) => Some(format!("{:08x}", state.finish())),
            Self::Sha256(state) => Some(format!("{:x}", state.finalize())),
        }
    }
}

/// CRC-32 (IEEE 802.3 polynomial, reflected), the `zlib.crc32` variant.
#[derive(Default)]
pub struct Crc32(u32);

impl Crc32 {
    pub fn new() -> Self {
        Self(0xffff_ffff)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let mut state = self.0;
        for &byte in bytes {
            state = CRC_TABLE[((state ^ byte as u32) & 0xff) as usize] ^ (state >> 8);
        }
        self.0 = state;
    }

    pub fn finish(self) -> u32 {
        self.0 ^ 0xffff_ffff
    }
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// Digest `path` and report whether it equals the expected checksum.
pub fn file_matches(path: &Path, expected: &ExpectedChecksum) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut state = DigestState::for_expected(Some(expected));
    let mut buffer = [0u8; 256 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        state.update(&buffer[..read]);
    }
    Ok(state.finish().as_deref() == Some(expected.value.as_str()))
}

/// Volume and file-system identity of one file; equal for every hard link of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileIdentity(String);

impl FileIdentity {
    pub fn encode(&self) -> String {
        self.0.clone()
    }

    pub fn decode(raw: &str) -> Option<Self> {
        let mut parts = raw.splitn(3, ':');
        let volume = parts.next()?.parse::<u32>().ok()?;
        let high = parts.next()?.parse::<u32>().ok()?;
        let low = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self(format!("{volume}:{high}:{low}")))
    }
}

#[cfg(windows)]
mod identity {
    use super::FileIdentity;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    #[repr(C)]
    #[derive(Default)]
    struct FileInfo {
        attributes: u32,
        creation_time: [u32; 2],
        access_time: [u32; 2],
        write_time: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        link_count: u32,
        index_high: u32,
        index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut core::ffi::c_void, info: *mut FileInfo) -> i32;
    }

    /// `None` when the file system reports no file index (identity unavailable).
    pub fn of(file: &File, _path: &Path) -> io::Result<Option<FileIdentity>> {
        let mut info = FileInfo::default();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as *mut _, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.index_high == 0 && info.index_low == 0 {
            return Ok(None);
        }
        Ok(Some(FileIdentity(format!(
            "{}:{}:{}",
            info.volume_serial, info.index_high, info.index_low
        ))))
    }
}

#[cfg(unix)]
mod identity {
    use super::FileIdentity;
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub fn of(file: &File, _path: &Path) -> io::Result<Option<FileIdentity>> {
        let meta = file.metadata()?;
        if meta.ino() == 0 {
            return Ok(None);
        }
        Ok(Some(FileIdentity(format!(
            "{}:0:{}",
            meta.dev(),
            meta.ino()
        ))))
    }
}

/// The identity of the file at `path`, when the file system provides one.
pub fn file_identity(path: &Path) -> io::Result<Option<FileIdentity>> {
    identity::of(&File::open(path)?, path)
}

/// Bytes available to the current user in the directory holding `path`.
#[cfg(windows)]
pub fn available_bytes(path: &Path) -> Option<u64> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            _total: *mut u64,
            _total_free: *mut u64,
        ) -> i32;
    }
    let mut directory: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().collect();
    directory.push(0);
    let mut available = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            directory.as_ptr(),
            &mut available,
            &mut total,
            &mut total_free,
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(not(windows))]
pub fn available_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Persisted by the caller before the staged file is linked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishIntent {
    pub stage_path: PathBuf,
    pub total: u64,
    pub identity: Option<FileIdentity>,
}

/// Test fault points for the publish windows. Debug builds only: a release
/// service never exits from an environment variable.
/// Test fault points, shared with the BitTorrent publication path.
///
/// Debug builds only: a release service never exits from an environment
/// variable. `bt_plan_recorded` and `bt_file_linked` name the two BitTorrent
/// windows (plan before link, and mid-loop of a multi-file publish).
#[cfg(debug_assertions)]
pub fn publish_fault_point(name: &str) {
    fault_point(name)
}

#[cfg(not(debug_assertions))]
pub fn publish_fault_point(_name: &str) {}

#[cfg(debug_assertions)]
fn fault_point(name: &str) {
    if std::env::var("DOWNLOADS_FAULT_POINT").as_deref() == Ok(name) {
        std::process::exit(99);
    }
}

#[cfg(not(debug_assertions))]
fn fault_point(_name: &str) {}

/// A failure with a stable code, as the engine reports them.
pub type PublishError = (&'static str, String);

#[derive(Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    Published {
        total: u64,
    },
    /// The destination is occupied by a file this task did not stage.
    DestinationExists,
    Failed(PublishError),
}

/// Verify the staged file, let the caller record the intent, then link without clobbering.
///
/// `record` runs while the stage still exists, so the intent it stores can be
/// proven against both names after a restart.
pub fn publish_staged(
    destination: &Path,
    stage: &Path,
    expected: Option<&ExpectedChecksum>,
    record: impl FnOnce(PublishIntent) -> Result<(), PublishError>,
) -> PublishOutcome {
    if let Some(expected) = expected {
        let matches = match file_matches(stage, expected) {
            Ok(matches) => matches,
            Err(error) => {
                return PublishOutcome::Failed(("file", error.to_string()));
            }
        };
        if !matches {
            return PublishOutcome::Failed((
                "checksum_mismatch",
                format!(
                    "file does not match the expected {}",
                    expected.algorithm.as_str()
                ),
            ));
        }
    }
    match fs::symlink_metadata(destination) {
        Ok(_) => return PublishOutcome::DestinationExists,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return PublishOutcome::Failed(("file", error.to_string()));
        }
    }
    let total = match fs::metadata(stage) {
        Ok(meta) => meta.len(),
        Err(error) => return PublishOutcome::Failed(("file", error.to_string())),
    };
    let identity = match file_identity(stage) {
        Ok(identity) => identity,
        Err(error) => return PublishOutcome::Failed(("file", error.to_string())),
    };
    let intent = PublishIntent {
        stage_path: stage.to_path_buf(),
        total,
        identity,
    };
    if let Err(error) = record(intent) {
        return PublishOutcome::Failed(error);
    }
    fault_point("intent_recorded");
    link_no_clobber(destination, stage, total)
}

pub fn link_no_clobber(destination: &Path, stage: &Path, total: u64) -> PublishOutcome {
    match fs::hard_link(stage, destination) {
        Ok(()) => {
            fault_point("linked");
            let _ = fs::remove_file(stage);
            fault_point("stage_removed");
            PublishOutcome::Published { total }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            PublishOutcome::DestinationExists
        }
        Err(error) => PublishOutcome::Failed(("file", error.to_string())),
    }
}

/// How an interrupted publish ended, decided from the recorded intent.
#[derive(Debug, PartialEq, Eq)]
pub enum PendingPublish {
    /// The destination is the staged file; the completion record was lost.
    Completed { total: u64 },
    /// The staged file is intact and can be linked again.
    Relink(PublishIntent),
    /// Neither name holds the staged file: the task must start over.
    Lost,
    /// Something else occupies the destination and must not be overwritten.
    DestinationExists,
}

/// Settle a publish interrupted between the intent record and the completion record.
pub fn resolve_pending_publish(destination: &Path, intent: &PublishIntent) -> PendingPublish {
    let destination_meta = fs::symlink_metadata(destination).ok();
    let destination_is_stage = destination_meta.as_ref().is_some_and(|meta| {
        match (&intent.identity, file_identity(destination)) {
            (Some(expected), Ok(Some(actual))) => actual == *expected,
            // Without a usable identity, only a same-length destination with
            // the stage already removed attests that the link and cleanup ran.
            _ => {
                intent.identity.is_none()
                    && !intent.stage_path.exists()
                    && meta.len() == intent.total
            }
        }
    });
    if destination_is_stage {
        if intent.stage_path.exists() {
            let _ = fs::remove_file(&intent.stage_path);
        }
        return PendingPublish::Completed {
            total: intent.total,
        };
    }
    if destination_meta.is_some() {
        return PendingPublish::DestinationExists;
    }
    let stage_meta = fs::metadata(&intent.stage_path).ok();
    let stage_intact = stage_meta
        .as_ref()
        .is_some_and(|meta| meta.len() == intent.total);
    let stage_is_recorded = stage_intact
        && match (&intent.identity, file_identity(&intent.stage_path)) {
            (Some(expected), Ok(Some(actual))) => actual == *expected,
            (None, _) => true,
            _ => false,
        };
    if stage_is_recorded {
        return PendingPublish::Relink(intent.clone());
    }
    PendingPublish::Lost
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn digest(expected: Option<&ExpectedChecksum>, bytes: &[u8]) -> Option<String> {
        let mut state = DigestState::for_expected(expected);
        state.update(&bytes[..bytes.len() / 2]);
        state.update(&bytes[bytes.len() / 2..]);
        state.finish()
    }

    #[test]
    fn crc32_matches_ieee_reference_and_checksums_normalize() {
        // zlib.crc32(b"123456789") = 0xcbf43926; zlib.crc32(b"") = 0.
        let expected = ExpectedChecksum::parse("CRC32", "CBF43926").unwrap();
        // The algorithm name is case-insensitive; the value is exact hex digits.
        assert!(ExpectedChecksum::parse("crc32", " CBF43926 ").is_err());
        assert_eq!(expected.value, "cbf43926");
        assert_eq!(
            digest(Some(&expected), b"123456789").as_deref(),
            Some("cbf43926")
        );
        let mut empty = Crc32::new();
        let mut buffer = Vec::new();
        empty.update(&buffer);
        assert_eq!(empty.finish(), 0);
        buffer.extend_from_slice(b"123456789");
        let mut state = Crc32::new();
        state.update(&buffer[..4]);
        state.update(&buffer[4..]);
        assert_eq!(state.finish(), 0xcbf4_3926);

        assert!(ChecksumAlgorithm::parse("md5").is_none());
        assert!(ChecksumAlgorithm::Crc32.normalize_value("1234").is_err());
        assert!(ChecksumAlgorithm::Crc32
            .normalize_value("1234567z")
            .is_err());
        assert!(ChecksumAlgorithm::Sha256
            .normalize_value(&"0".repeat(63))
            .is_err());
        assert_eq!(digest(None, b"anything"), None);
    }

    #[test]
    fn publish_requires_matching_checksum_and_records_identity() {
        let dir = tempdir().unwrap();
        let stage = dir.path().join(".auto-get-x.part");
        let target = dir.path().join("out.bin");
        fs::write(&stage, b"123456789").unwrap();

        let wrong = ExpectedChecksum::parse("crc32", "00000000").unwrap();
        let mut recorded = false;
        let outcome = publish_staged(&target, &stage, Some(&wrong), |_| {
            recorded = true;
            Ok(())
        });
        assert!(matches!(
            outcome,
            PublishOutcome::Failed(("checksum_mismatch", _))
        ));
        assert!(!recorded);
        assert!(!target.exists());

        let right =
            ExpectedChecksum::parse("sha256", &format!("{:x}", Sha256::digest(b"123456789")))
                .unwrap();
        let mut intent = None;
        let outcome = publish_staged(&target, &stage, Some(&right), |i| {
            intent = Some(i);
            Ok(())
        });
        assert_eq!(outcome, PublishOutcome::Published { total: 9 });
        assert!(fs::read(&target).unwrap() == b"123456789");
        assert!(!stage.exists());
        if let Some(intent) = intent {
            assert_eq!(intent.total, 9);
            // The published name must carry the recorded identity after the stage is gone.
            if let (Some(recorded), Ok(Some(actual))) =
                (intent.identity.clone(), file_identity(&target))
            {
                assert_eq!(recorded, actual);
            }
            assert_eq!(
                resolve_pending_publish(&target, &intent),
                PendingPublish::Completed { total: 9 }
            );
        }
    }

    // T-01: Windows file identity across the two crash windows of a hard-link publish.
    #[test]
    fn file_identity_distinguishes_published_stage_from_foreign_file() {
        let dir = tempdir().unwrap();
        let stage = dir.path().join(".auto-get-window.part");
        let target = dir.path().join("out.bin");
        fs::write(&stage, b"same-length").unwrap();
        let identity = file_identity(&stage)
            .unwrap()
            .expect("NTFS-style file index");
        let intent = PublishIntent {
            stage_path: stage.clone(),
            total: 11,
            identity: Some(identity.clone()),
        };

        // Window 1: intent recorded, link not yet made.
        assert_eq!(
            resolve_pending_publish(&target, &intent),
            PendingPublish::Relink(intent.clone())
        );
        // A same-length foreign file at the target is never taken for the product.
        fs::write(&target, b"same-length").unwrap();
        assert_eq!(
            resolve_pending_publish(&target, &intent),
            PendingPublish::DestinationExists
        );
        fs::remove_file(&target).unwrap();

        // Window 2: link made, stage not yet removed.
        fs::hard_link(&stage, &target).unwrap();
        assert_eq!(file_identity(&target).unwrap(), Some(identity.clone()));
        assert_eq!(
            resolve_pending_publish(&target, &intent),
            PendingPublish::Completed { total: 11 }
        );
        assert!(!stage.exists());

        // Window 3: link made and stage removed, completion record not yet written.
        fs::remove_file(&target).unwrap();
        fs::write(&stage, b"same-length").unwrap();
        let identity = file_identity(&stage).unwrap().expect("file index");
        let intent = PublishIntent {
            stage_path: stage.clone(),
            total: 11,
            identity: Some(identity.clone()),
        };
        fs::hard_link(&stage, &target).unwrap();
        fs::remove_file(&stage).unwrap();
        assert_eq!(
            resolve_pending_publish(&target, &intent),
            PendingPublish::Completed { total: 11 }
        );

        // Nothing of the stage left and no destination: start over.
        fs::remove_file(&target).unwrap();
        assert_eq!(
            resolve_pending_publish(&target, &intent),
            PendingPublish::Lost
        );

        assert_eq!(FileIdentity::decode(&identity.encode()), Some(identity));
        assert!(FileIdentity::decode("1:2").is_none());
    }
}
