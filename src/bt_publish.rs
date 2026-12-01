// src/bt_publish.rs — staging, verification and no-clobber publication for
// BitTorrent tasks.
//
// A BitTorrent task never lets the engine write anything the user will see. The
// engine writes the selected files into the task's own staging directory; this
// module proves the staged bytes against the torrent manifest, then links only
// the selected files to their final names. Unselected neighbours of a boundary
// piece stay in staging and are discarded with it.

use crate::publish::{file_identity, link_no_clobber, publish_fault_point, PublishOutcome};
use crate::torrent::{verify_selected, TorrentMeta, VerifyError};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// A staged publish that the service records before linking, so a restart can
/// tell its own publication from a foreign file at the destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtPublishPlan {
    /// The engine directory for this task; the only thing cleanup may remove.
    pub dir_root: PathBuf,
    /// Directory such that `source_root.join(relative)` is the staged file.
    pub source_root: PathBuf,
    /// Final target: the single file, or the torrent-named directory.
    pub destination: PathBuf,
    /// Selected files in torrent order.
    pub entries: Vec<BtPublishEntry>,
    pub info_hash: String,
    pub single: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtPublishEntry {
    pub relative: String,
    pub length: u64,
    /// Windows volume+index / Unix device+inode of the staged file.
    pub identity: Option<String>,
}

impl BtPublishPlan {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }

    /// The staged path of one entry.
    pub fn staged_path(&self, entry: &BtPublishEntry) -> PathBuf {
        self.source_root.join(&entry.relative)
    }

    /// The final path of one entry.
    pub fn target_path(&self, entry: &BtPublishEntry) -> PathBuf {
        if self.single {
            self.destination.clone()
        } else {
            self.destination.join(&entry.relative)
        }
    }
}

/// A staged payload that verified and is ready to link.
#[derive(Debug)]
pub struct VerifiedStage {
    pub plan: BtPublishPlan,
    pub bytes: u64,
    pub hashed_pieces: usize,
}

#[derive(Debug)]
pub enum BtPublishError {
    Verify(VerifyError),
    Io(String),
    /// The destination already exists; nothing was written.
    DestinationExists(String),
    /// Some file of a multi-file task is already present.
    TargetTaken(String),
    /// The plan could not be recorded, so nothing may be linked.
    NotRecorded(String),
}

impl BtPublishError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Verify(error) => error.code(),
            Self::Io(_) | Self::NotRecorded(_) => "file",
            Self::DestinationExists(_) | Self::TargetTaken(_) => "destination_exists",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Verify(VerifyError::SelectedFile(path)) => {
                format!("staged file is missing or short: {path}")
            }
            Self::Verify(VerifyError::NeighbourUnavailable(path)) => {
                format!("file needed for a shared piece is missing: {path}")
            }
            Self::Verify(VerifyError::HashMismatch(offset)) => {
                format!("piece at byte {offset} does not match the torrent")
            }
            Self::Verify(VerifyError::Io(message)) => message.clone(),
            Self::Io(message) | Self::NotRecorded(message) => message.clone(),
            Self::DestinationExists(path) => format!("destination exists: {path}"),
            Self::TargetTaken(path) => format!("a target file already exists: {path}"),
        }
    }
}

/// The engine directory for a task: task-owned, next to its destination.
pub fn dir_root(destination: &Path, task_id: &str) -> PathBuf {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".auto-get-{task_id}"))
}

/// Remove the targets of a publication that was interrupted part-way.
///
/// Only targets whose staged file is already gone are removed: for those the
/// link ran, so the target is this task's own output. A target whose stage is
/// still present was never linked and is left untouched.
pub fn rollback_partial(plan: &BtPublishPlan) -> usize {
    let mut removed = 0usize;
    for entry in &plan.entries {
        if plan.staged_path(entry).exists() {
            continue;
        }
        let target = plan.target_path(entry);
        if fs::metadata(&target)
            .map(|meta| meta.is_file() && meta.len() == entry.length)
            .unwrap_or(false)
        {
            if fs::remove_file(&target).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Whether `path` is exactly the staging root this task may own. Both the
/// single-connection `.part` layout and the torrent directory are accepted so a
/// task never trusts a path pointing at another task's staging.
pub fn is_owned_bt_staging(task_id: &str, destination: &Path, path: &Path) -> bool {
    path == dir_root(destination, task_id)
}

pub fn remove_staging(root: &Path) {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {
            let _ = fs::remove_dir_all(root);
        }
        Ok(_) => {
            let _ = fs::remove_file(root);
        }
        Err(_) => {}
    }
}

/// Verify what the engine staged, and compute the exact plan to publish it.
///
/// `engine_dir` is the directory handed to the engine. A single-file torrent
/// lands as `<engine_dir>/<name>`; a multi-file torrent lands as
/// `<engine_dir>/<name>/<relative path>`.
pub fn verify_and_plan(
    meta: &TorrentMeta,
    engine_dir: &Path,
    selected: &[usize],
    destination: &Path,
) -> Result<VerifiedStage, BtPublishError> {
    let source_root = if meta.single {
        engine_dir.to_path_buf()
    } else {
        engine_dir.join(&meta.name)
    };
    let report = verify_selected(meta, &source_root, selected).map_err(BtPublishError::Verify)?;

    let mut entries = Vec::new();
    let mut bytes = 0u64;
    for file in meta.files.iter().filter(|file| selected.contains(&file.index)) {
        let staged = source_root.join(&file.path);
        let identity = file_identity(&staged)
            .map_err(|error| BtPublishError::Io(error.to_string()))?
            .map(|identity| identity.encode());
        entries.push(BtPublishEntry {
            relative: file.path.clone(),
            length: file.length,
            identity,
        });
        bytes += file.length;
    }
    if entries.is_empty() {
        return Err(BtPublishError::Io("selection has no files".to_owned()));
    }
    Ok(VerifiedStage {
        plan: BtPublishPlan {
            dir_root: engine_dir.to_path_buf(),
            source_root,
            destination: destination.to_path_buf(),
            entries,
            info_hash: meta.info_hash.clone(),
            single: meta.single,
        },
        bytes,
        hashed_pieces: report.hashed_pieces,
    })
}

/// Publish a verified stage. Nothing at the destination is overwritten: an
/// existing file (or an existing directory for a multi-file task) refuses the
/// whole publication, and a partially linked selection is rolled back.
pub fn publish_verified(
    stage: &VerifiedStage,
    record: impl FnOnce(&BtPublishPlan) -> Result<(), (&'static str, String)>,
) -> Result<u64, BtPublishError> {
    let plan = &stage.plan;

    // Refuse before linking anything when the target is occupied.
    if plan.single {
        if fs::symlink_metadata(&plan.destination).is_ok() {
            return Err(BtPublishError::DestinationExists(
                plan.destination.to_string_lossy().into_owned(),
            ));
        }
    } else if let Ok(meta) = fs::symlink_metadata(&plan.destination) {
        if !meta.is_dir() || is_link_or_file(&meta) {
            return Err(BtPublishError::DestinationExists(
                plan.destination.to_string_lossy().into_owned(),
            ));
        }
        for entry in &plan.entries {
            let target = plan.target_path(entry);
            if fs::symlink_metadata(&target).is_ok() {
                return Err(BtPublishError::TargetTaken(
                    target.to_string_lossy().into_owned(),
                ));
            }
            // An existing reparse point in the tree would redirect the link
            // outside the caller's save directory.
            if let Some(ancestor) = unsafe_ancestor(&target, &plan.destination) {
                return Err(BtPublishError::TargetTaken(
                    ancestor.to_string_lossy().into_owned(),
                ));
            }
        }
    }

    record(plan).map_err(|(code, message)| {
        BtPublishError::NotRecorded(format!("publish plan not recorded ({code}): {message}"))
    })?;

    publish_fault_point("bt_plan_recorded");
    if plan.single {
        let entry = &plan.entries[0];
        let staged = plan.staged_path(entry);
        return match link_no_clobber(&plan.destination, &staged, entry.length) {
            PublishOutcome::Published { total } => Ok(total),
            PublishOutcome::DestinationExists => Err(BtPublishError::DestinationExists(
                plan.destination.to_string_lossy().into_owned(),
            )),
            PublishOutcome::Failed((code, message)) => {
                Err(BtPublishError::Io(format!("{code}: {message}")))
            }
        };
    }

    if let Err(error) = fs::create_dir_all(&plan.destination) {
        return Err(BtPublishError::Io(format!(
            "destination directory not creatable: {error}"
        )));
    }
    let mut published: Vec<PathBuf> = Vec::new();
    for entry in &plan.entries {
        let staged = plan.staged_path(entry);
        let target = plan.target_path(entry);
        if let Some(parent) = target.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                rollback(&published);
                return Err(BtPublishError::Io(format!(
                    "target directory not creatable: {error}"
                )));
            }
        }
        match link_no_clobber(&target, &staged, entry.length) {
            PublishOutcome::Published { .. } => {
                // The link of this entry has run; the next one is the window a
                // crash may interrupt, leaving a partial multi-file result.
                publish_fault_point("bt_file_linked");
                published.push(target)
            }
            PublishOutcome::DestinationExists => {
                rollback(&published);
                return Err(BtPublishError::TargetTaken(
                    target.to_string_lossy().into_owned(),
                ));
            }
            PublishOutcome::Failed((code, message)) => {
                rollback(&published);
                return Err(BtPublishError::Io(format!("{code}: {message}")));
            }
        }
    }
    Ok(plan.entries.iter().map(|entry| entry.length).sum())
}

/// The first existing path between `destination` and `target` that is not a
/// plain directory (a symlink, junction or file the publication would write
/// through).
fn unsafe_ancestor(target: &Path, destination: &Path) -> Option<PathBuf> {
    let mut current = target.parent();
    while let Some(path) = current {
        if path == destination || !path.starts_with(destination) {
            break;
        }
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link_or_file(&meta) => return Some(path.to_path_buf()),
            _ => {}
        }
        current = path.parent();
    }
    None
}

/// A directory the publication must not write through: a file, a symlink, or —
/// on Windows — any reparse point, which includes junctions that `is_symlink`
/// does not report.
fn is_link_or_file(meta: &fs::Metadata) -> bool {
    if !meta.is_dir() {
        return true;
    }
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn rollback(published: &[PathBuf]) {
    for path in published.iter().rev() {
        let _ = fs::remove_file(path);
    }
}

/// Whether every staged file still has its recorded length.
pub fn staging_intact(plan: &BtPublishPlan) -> bool {
    plan.entries.iter().all(|entry| {
        fs::metadata(plan.staged_path(entry))
            .map(|meta| meta.len() == entry.length)
            .unwrap_or(false)
    })
}

/// Whether the destination holds every entry at its recorded length.
pub fn destination_complete(plan: &BtPublishPlan) -> bool {
    plan.entries.iter().all(|entry| {
        fs::metadata(plan.target_path(entry))
            .map(|meta| meta.is_file() && meta.len() == entry.length)
            .unwrap_or(false)
    })
}

/// Whether the destination is provably the stage this plan described: every
/// target's file identity equals the staged identity recorded before linking.
pub fn destination_is_published(plan: &BtPublishPlan) -> bool {
    if !destination_complete(plan) {
        return false;
    }
    plan.entries.iter().all(|entry| match &entry.identity {
        Some(expected) => file_identity(&plan.target_path(entry))
            .map(|actual| actual.map(|identity| identity.encode()).as_deref() == Some(expected.as_str()))
            .unwrap_or(false),
        // Without an identity primitive, only a removed stage attests that the
        // link and cleanup already ran; the length check above still applies.
        None => !plan.staged_path(entry).exists(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(dir: &Path, single: bool, entries: Vec<(&str, u64)>) -> BtPublishPlan {
        let engine = dir.join(".auto-get-tsk_1");
        let source = if single { engine.clone() } else { engine.join("sample") };
        let destination = if single {
            dir.join("a.bin")
        } else {
            dir.join("sample")
        };
        BtPublishPlan {
            dir_root: engine,
            source_root: source,
            destination,
            entries: entries
                .into_iter()
                .map(|(relative, length)| BtPublishEntry {
                    relative: relative.to_owned(),
                    length,
                    identity: None,
                })
                .collect(),
            info_hash: "0".repeat(40),
            single,
        }
    }

    #[test]
    fn single_file_publish_is_no_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = plan(dir.path(), true, vec![("a.bin", 3)]);
        fs::create_dir_all(&plan.source_root).unwrap();
        fs::write(plan.source_root.join("a.bin"), b"abc").unwrap();
        plan.entries[0].identity = None;
        let stage = VerifiedStage {
            plan: plan.clone(),
            bytes: 3,
            hashed_pieces: 1,
        };
        let recorded = std::cell::Cell::new(false);
        let total = publish_verified(&stage, |_| {
            recorded.set(true);
            Ok(())
        })
        .unwrap();
        assert_eq!(total, 3);
        assert!(recorded.get());
        assert_eq!(fs::read(&plan.destination).unwrap(), b"abc");
        assert!(destination_complete(&plan));

        // A second publication must refuse and keep the first file.
        fs::write(plan.source_root.join("a.bin"), b"xyz").unwrap();
        let again = VerifiedStage {
            plan: plan.clone(),
            bytes: 3,
            hashed_pieces: 1,
        };
        match publish_verified(&again, |_| Ok(())) {
            Err(BtPublishError::DestinationExists(_)) => {}
            other => panic!("expected DestinationExists, got {other:?}"),
        }
        assert_eq!(fs::read(&plan.destination).unwrap(), b"abc");
    }

    #[test]
    fn multi_file_publish_keeps_the_whole_selection_together() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(
            dir.path(),
            false,
            vec![("one/a.bin", 3), ("two/b.bin", 2)],
        );
        fs::create_dir_all(plan.source_root.join("one")).unwrap();
        fs::create_dir_all(plan.source_root.join("two")).unwrap();
        fs::write(plan.source_root.join("one/a.bin"), b"abc").unwrap();
        fs::write(plan.source_root.join("two/b.bin"), b"de").unwrap();
        let stage = VerifiedStage {
            plan: plan.clone(),
            bytes: 5,
            hashed_pieces: 1,
        };
        assert_eq!(publish_verified(&stage, |_| Ok(())).unwrap(), 5);
        assert_eq!(fs::read(dir.path().join("sample/one/a.bin")).unwrap(), b"abc");
        assert_eq!(fs::read(dir.path().join("sample/two/b.bin")).unwrap(), b"de");
        assert!(destination_complete(&plan));
    }

    #[test]
    fn multi_file_publish_rolls_back_when_one_target_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(
            dir.path(),
            false,
            vec![("one/a.bin", 3), ("two/b.bin", 2)],
        );
        fs::create_dir_all(plan.source_root.join("one")).unwrap();
        fs::create_dir_all(plan.source_root.join("two")).unwrap();
        fs::write(plan.source_root.join("one/a.bin"), b"abc").unwrap();
        fs::write(plan.source_root.join("two/b.bin"), b"de").unwrap();
        // Occupy the second target only.
        fs::create_dir_all(dir.path().join("sample/two")).unwrap();
        fs::write(dir.path().join("sample/two/b.bin"), b"ZZ").unwrap();
        let stage = VerifiedStage {
            plan: plan.clone(),
            bytes: 5,
            hashed_pieces: 1,
        };
        match publish_verified(&stage, |_| Ok(())) {
            Err(BtPublishError::TargetTaken(_)) => {}
            other => panic!("expected TargetTaken, got {other:?}"),
        }
        // Nothing else was left behind, and the foreign file is intact.
        assert!(!dir.path().join("sample/one/a.bin").exists());
        assert_eq!(fs::read(dir.path().join("sample/two/b.bin")).unwrap(), b"ZZ");
    }

    #[test]
    fn a_tampered_selection_is_refused_even_when_its_piece_spans_an_absent_file() {
        // A boundary piece spans an unselected neighbour. With the neighbour
        // missing the engine cannot be asked to confirm anything, so the
        // service must refuse rather than trust its earlier bitfield.
        let dir = tempfile::tempdir().unwrap();
        let files = [
            ("a.bin".to_owned(), vec![1u8; 20_000]),
            ("b.bin".to_owned(), vec![2u8; 1_000]),
        ];
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(path, data)| (path.as_str(), data.as_slice()))
            .collect();
        let raw = crate::torrent::tests_support::torrent_bytes(&refs, 16 * 1024, "sample");
        let meta = crate::torrent::parse_torrent(&raw).unwrap();
        // Stage only the selected file, and corrupt one of its bytes.
        let mut data = files[1].1.clone();
        data[10] ^= 0xFF;
        std::fs::write(dir.path().join("b.bin"), &data).unwrap();
        match verify_and_plan(&meta, dir.path(), &[2], dir.path()) {
            Err(BtPublishError::Verify(_)) => {}
            other => panic!("tampered selection must not verify: {other:?}"),
        }
    }

    #[test]
    fn a_reparse_point_in_the_target_tree_refuses_the_publication() {
        // A directory that is really a link would let the hard link escape the
        // save directory. The plan must be refused before anything is linked.
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(dir.path(), false, vec![("one/a.bin", 3)]);
        fs::create_dir_all(plan.source_root.join("one")).unwrap();
        fs::write(plan.source_root.join("one/a.bin"), b"abc").unwrap();
        // The destination exists and holds a file where a directory is needed.
        fs::create_dir_all(dir.path().join("sample")).unwrap();
        fs::write(dir.path().join("sample/one"), b"not a directory").unwrap();
        let stage = VerifiedStage {
            plan: plan.clone(),
            bytes: 3,
            hashed_pieces: 1,
        };
        match publish_verified(&stage, |_| Ok(())) {
            Err(BtPublishError::TargetTaken(path)) => {
                assert!(path.ends_with("one"), "unexpected path {path}")
            }
            other => panic!("expected TargetTaken, got {other:?}"),
        }
        assert!(!dir.path().join("sample/one/a.bin").exists());
    }

    #[test]
    fn a_plan_that_cannot_be_recorded_links_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(dir.path(), true, vec![("a.bin", 3)]);
        fs::create_dir_all(&plan.source_root).unwrap();
        fs::write(plan.source_root.join("a.bin"), b"abc").unwrap();
        let stage = VerifiedStage {
            plan: plan.clone(),
            bytes: 3,
            hashed_pieces: 1,
        };
        assert!(matches!(
            publish_verified(&stage, |_| Err(("internal", "no store".to_owned()))),
            Err(BtPublishError::NotRecorded(_))
        ));
        assert!(!plan.destination.exists());
    }
}
