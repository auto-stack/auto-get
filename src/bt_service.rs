// src/bt_service.rs — BitTorrent task flow on top of the shared task record.
//
// A BitTorrent task reuses the HTTP task identity, owner, slot accounting and
// state machine. What differs is the activation: instead of one HTTP request it
// runs a managed engine worker against task-owned staging, parks in
// `awaiting_selection` until the user confirms a file selection, then verifies
// the staged pieces itself before publishing selected files only.

use crate::bittorrent::{self, Worker, WorkerSpec};
use crate::bt_publish::{self, BtPublishPlan, BtPublishError};
use crate::policy::{validate_dir_in_scopes, AuthorizedCaller};
use crate::engine::EngineOutcome;
use crate::service::{DownloadService, ServiceError};
use crate::store::{NewTaskInput, TaskRecord, TaskState, TorrentTaskInput};
use crate::torrent::{self, MetaError, TorrentMeta};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

/// Verified manifest of one task, inside its own staging.
const META_DIR: &str = "meta";
/// The engine's payload directory inside the task staging.
pub const PAYLOAD_DIR: &str = "payload";
/// How often an activation polls the engine.
const POLL: Duration = Duration::from_millis(200);

/// Live limits for BitTorrent, independent of the HTTP per-origin budget.
#[derive(Debug, Clone)]
pub struct BtLimits {
    /// Path to the verified engine; `None` disables the capability.
    pub engine: Option<PathBuf>,
    /// Peer connections per task.
    pub max_peers: u32,
    /// Seconds the engine keeps a completed task; 0 stops it at once.
    pub seed_time: u64,
    /// Seconds without peer progress before the engine gives up.
    pub stop_timeout: u64,
    /// Ceiling on one task's selected payload.
    pub max_selection_bytes: u64,
    /// Seconds allowed for one metadata fetch.
    pub metadata_timeout: u64,
}

impl Default for BtLimits {
    fn default() -> Self {
        Self {
            engine: None,
            max_peers: 50,
            seed_time: 0,
            stop_timeout: 60,
            max_selection_bytes: torrent::MAX_SELECTION_BYTES,
            metadata_timeout: 90,
        }
    }
}

/// An import that is not a task yet. Exactly one of `torrent`/`magnet` is set.
pub struct ImportRequest {
    pub request_id: String,
    /// Existing directory the result is published into.
    pub target_dir: PathBuf,
    pub torrent: Option<Vec<u8>>,
    pub magnet: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentFileView {
    pub index: usize,
    pub path: String,
    pub length: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentManifestView {
    pub info_hash: String,
    pub name: String,
    pub piece_length: u64,
    pub single: bool,
    pub total_length: u64,
    pub files: Vec<TorrentFileView>,
    pub selected: Option<Vec<usize>>,
}

impl TorrentManifestView {
    pub fn of(meta: &TorrentMeta, selected: Option<Vec<usize>>) -> Self {
        Self {
            info_hash: meta.info_hash.clone(),
            name: meta.name.clone(),
            piece_length: meta.piece_length,
            single: meta.single,
            total_length: meta.total_length,
            files: meta
                .files
                .iter()
                .map(|file| TorrentFileView {
                    index: file.index,
                    path: file.path.clone(),
                    length: file.length,
                })
                .collect(),
            selected,
        }
    }
}

fn map_meta_error(error: MetaError) -> ServiceError {
    ServiceError::InvalidRequest(format!("{}: {}", error.code(), error.message()))
}

/// Task staging: `<target parent>/.auto-get-<task_id>/`.
pub fn task_staging(managed_target: &Path, task_id: &str) -> PathBuf {
    bt_publish::dir_root(managed_target, task_id)
}

pub fn payload_dir(managed_target: &Path, task_id: &str) -> PathBuf {
    task_staging(managed_target, task_id).join(PAYLOAD_DIR)
}

/// Where the admitted manifest lives for one task. It is bound to the service
/// data directory, so an import that is only awaiting selection leaves the
/// user's save directory untouched.
pub fn manifest_path(data_dir: &Path, task_id: &str) -> PathBuf {
    data_dir.join(META_DIR).join(format!("{task_id}.torrent"))
}

/// Same path, for modules that must clean up without a service instance.
pub fn manifest_path_for(data_dir: &Path, task_id: &str) -> PathBuf {
    manifest_path(data_dir, task_id)
}

fn fingerprint(info_hash: &str, dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"bittorrent\0");
    hasher.update(info_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(dir.to_string_lossy().as_bytes());
    format!("{:x}", hasher.finalize())
}

/// The final path inside a save directory: the single file, or the directory
/// named after the torrent. `managed_target` is always this final path.
pub fn destination_in(dir: &Path, meta: &TorrentMeta) -> PathBuf {
    if meta.single {
        dir.join(&meta.files[0].path)
    } else {
        dir.join(&meta.name)
    }
}

impl DownloadService {
    /// Whether the service can run BitTorrent at all.
    pub fn bt_available(&self) -> bool {
        self.bt.engine.as_ref().is_some_and(|path| path.is_file())
    }

    pub fn bt_limits(&self) -> &BtLimits {
        &self.bt
    }

    /// Absolute path of a task's admitted manifest, from the service root.
    pub fn meta_file(&self, task_id: &str) -> PathBuf {
        manifest_path(&self.data_dir, task_id)
    }

    pub(crate) fn store_lock(&self) -> std::sync::MutexGuard<'_, crate::store::TaskStore> {
        self.store.lock().expect("store lock")
    }

    /// Read an admitted manifest from a task's own staging only.
    pub fn read_manifest(&self, task: &TaskRecord) -> Result<TorrentMeta, ServiceError> {
        let staged = task
            .torrent_meta_path
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| ServiceError::Conflict("torrent_metadata_pending".to_owned()))?;
        let expected = self.meta_file(&task.task_id);
        if staged != expected {
            return Err(ServiceError::Conflict("torrent_manifest_missing".to_owned()));
        }
        let raw = fs::read(&staged)
            .map_err(|_| ServiceError::Conflict("torrent_manifest_missing".to_owned()))?;
        let meta = torrent::parse_torrent(&raw)
            .map_err(|error| ServiceError::Conflict(format!("torrent_manifest_invalid: {}", error.message())))?;
        if let Some(known) = task.torrent_info_hash.as_deref() {
            if known != meta.info_hash {
                return Err(ServiceError::Conflict(
                    "torrent_manifest_mismatch".to_owned(),
                ));
            }
        }
        Ok(meta)
    }

    /// Validate a selection against the manifest and the task's resource budget.
    pub fn validate_selection(
        &self,
        task: &TaskRecord,
        meta: &TorrentMeta,
        files: Vec<usize>,
    ) -> Result<(Vec<usize>, u64), ServiceError> {
        if files.is_empty() {
            return Err(ServiceError::InvalidRequest("select at least one file".to_owned()));
        }
        let mut unique = files;
        unique.sort_unstable();
        unique.dedup();
        for index in &unique {
            if !meta.files.iter().any(|file| file.index == *index) {
                return Err(ServiceError::InvalidRequest(format!(
                    "unknown file index {index}"
                )));
            }
        }
        let total = torrent::selected_total(meta, &unique).map_err(map_meta_error)?;
        if total > self.bt.max_selection_bytes {
            return Err(ServiceError::InvalidRequest(
                "torrent_selection_too_large".to_owned(),
            ));
        }
        // Staged payload plus the final copy must both fit.
        let destination = Path::new(&task.managed_target).to_path_buf();
        if !crate::segments::has_staging_space(&destination, total, 2) {
            return Err(ServiceError::InvalidRequest("insufficient_space".to_owned()));
        }
        Ok((unique, total))
    }

    /// Admit an import and create its task.
    ///
    /// A `.torrent` is parsed before any task exists, so an inadmissible
    /// manifest never becomes one. A magnet creates its task immediately and
    /// fetches metadata in that task; a failed fetch is that task's named
    /// failure, and nothing is scheduled into the payload queue.
    pub fn import_torrent(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        request: ImportRequest,
    ) -> Result<(TaskRecord, bool), ServiceError> {
        if !self.bt_available() {
            return Err(ServiceError::Conflict("torrent_engine_unavailable".to_owned()));
        }
        if request.request_id.trim().is_empty() {
            return Err(ServiceError::InvalidRequest("request_id is required".to_owned()));
        }
        let dir = validate_dir_in_scopes(caller, &request.target_dir)?;
        let dir_str = dir.to_string_lossy().into_owned();

        let (source_type, source_ref, fingerprint_value, managed_target, admitted) =
            match (&request.torrent, &request.magnet) {
                (Some(raw), None) => {
                    let meta = torrent::parse_torrent(raw).map_err(map_meta_error)?;
                    let managed = destination_in(&dir, &meta);
                    (
                        "bittorrent".to_owned(),
                        format!("torrent:{}", meta.info_hash),
                        fingerprint(&meta.info_hash, &dir),
                        managed,
                        Some(meta),
                    )
                }
                (None, Some(magnet)) => {
                    let parsed = torrent::parse_magnet(magnet).map_err(map_meta_error)?;
                    (
                        "bittorrent".to_owned(),
                        magnet.clone(),
                        fingerprint(&parsed.info_hash, &dir),
                        dir.join(".auto-get-metadata-pending"),
                        None,
                    )
                }
                _ => {
                    return Err(ServiceError::InvalidRequest(
                        "exactly one of torrent or magnet is required".to_owned(),
                    ))
                }
            };

        let existing = {
            let store = self.store_lock();
            store.find_by_request(&caller.principal, &request.request_id)?
        };
        if let Some(task) = existing {
            if task.request_fingerprint != fingerprint_value {
                return Err(ServiceError::Conflict(
                    "request_id already used with different parameters".to_owned(),
                ));
            }
            return Ok((task, false));
        }

        let info_hash = admitted
            .as_ref()
            .map(|meta| meta.info_hash.clone())
            .or_else(|| torrent::parse_magnet(request.magnet.as_deref().unwrap_or_default()).ok().map(|m| m.info_hash));
        let (task, created) = {
            let mut store = self.store_lock();
            store.submit_task(NewTaskInput {
                owner_principal: caller.principal.clone(),
                source_app_id: caller.source_app_id.clone(),
                request_id: request.request_id.clone(),
                request_fingerprint: fingerprint_value,
                source_type,
                source_ref,
                origin_key: "bittorrent".to_owned(),
                managed_target: managed_target.to_string_lossy().into_owned(),
                checksum: None,
                torrent: Some(TorrentTaskInput {
                    info_hash: info_hash.clone().unwrap_or_default(),
                    name: admitted_ref_name(&request),
                    selected: None,
                    meta_path: None,
                }),
            })?
        };
        if !created {
            return Ok((task, false));
        }

        // A file import has its manifest already; record it inside staging and
        // park for selection. A magnet keeps `resolving` and fetches metadata.
        match admitted {
            Some(meta) => {
                let staged = self.meta_file(&task.task_id);
                if let Some(parent) = staged.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| ServiceError::Internal(error.to_string()))?;
                }
                fs::write(&staged, request.torrent.as_deref().unwrap_or_default())
                    .map_err(|error| ServiceError::Internal(error.to_string()))?;
                let parked = self.store_lock().await_torrent_selection(
                    &task.task_id,
                    task.version,
                    &meta.info_hash,
                    &meta.name,
                    &staged.to_string_lossy(),
                    meta.total_length,
                )?;
                let _ = dir_str;
                return Ok((parked, true));
            }
            None => {
                // Hold the task in `resolving`: the scheduler only lists
                // `queued`, so an activation cannot see a task whose manifest
                // does not exist yet.
                let resolving = self
                    .store_lock()
                    .begin_torrent_resolve(&task.task_id, task.version)?;
                let svc = Arc::clone(self);
                let task_id = resolving.task_id.clone();
                tokio::spawn(async move {
                    svc.fetch_magnet_metadata(task_id).await;
                });
                return Ok((resolving, true));
            }
        }
    }

    /// Resolve a magnet's metadata inside its own task, then park for selection.
    pub(crate) async fn fetch_magnet_metadata(self: Arc<Self>, task_id: String) {
        let task = match self.store_lock().get_task_internal(&task_id) {
            Ok(Some(task)) => task,
            _ => return,
        };
        if task.state != TaskState::Resolving {
            return;
        }
        let magnet = task.source_ref.clone();
        let engine = match self.bt.engine.clone() {
            Some(engine) => engine,
            None => return,
        };
        let dir = self.fetch_dir(&task_id);
        let spec = WorkerSpec {
            engine,
            payload_dir: dir.clone(),
            seed_time: 0,
            bt_stop_timeout: self.bt.stop_timeout,
            max_peers: self.bt.max_peers,
        };
        let outcome = async {
            let worker = Worker::start(&spec).await.map_err(|e| ("torrent_engine", e))?;
            let raw = worker
                .fetch_metadata(&magnet)
                .await
                .map_err(|e| ("torrent_metadata", e))?;
            worker.shutdown().await;
            Ok::<Vec<u8>, (&'static str, String)>(raw)
        };
        let fetched = tokio::time::timeout(Duration::from_secs(self.bt.metadata_timeout), outcome).await;
        // A cancel or pause that landed while the fetch ran ends it here; the
        // task keeps whatever state the user chose.
        if !self.still_resolving(&task_id) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let result = match fetched {
            Ok(Ok(raw)) => raw,
            Ok(Err((code, message))) => {
                self.fail_task(&task_id, code, &message);
                return;
            }
            Err(_) => {
                self.fail_task(&task_id, "torrent_metadata_timeout", "metadata request timed out");
                return;
            }
        };
        let meta = match torrent::parse_torrent(&result) {
            Ok(meta) => meta,
            Err(error) => {
                self.fail_task(&task_id, error.code(), error.message());
                return;
            }
        };
        // The fetched manifest must be the magnet's own torrent.
        if let Ok(parsed) = torrent::parse_magnet(&magnet) {
            if parsed.info_hash != meta.info_hash {
                self.fail_task(&task_id, "torrent_metadata_mismatch", "metadata does not match the magnet");
                return;
            }
        }
        let _ = fs::remove_dir_all(&dir);
        let staged = self.meta_file(&task_id);
        if let Some(parent) = staged.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                self.fail_task(&task_id, "file", &error.to_string());
                return;
            }
        }
        if let Err(error) = fs::write(&staged, &result) {
            self.fail_task(&task_id, "file", &error.to_string());
            return;
        }
        let latest = match self.store_lock().get_task_internal(&task_id) {
            Ok(Some(latest)) => latest,
            _ => return,
        };
        // The real destination is only known now: a magnet's task was created
        // against a placeholder target. Rewrite it before the task can run so
        // publication, recovery and the "open folder" entry all agree.
        let destination = dir_of_placeholder(&latest.managed_target)
            .map(|dir| destination_in(&dir, &meta))
            .unwrap_or_else(|| latest.managed_target.clone().into());
        if let Err(error) = self
            .store_lock()
            .set_torrent_target(&task_id, &destination.to_string_lossy())
        {
            self.fail_task(&task_id, "internal", &format!("{error:?}"));
            return;
        }
        let parked = self.store_lock().await_torrent_selection(
            &task_id,
            latest.version,
            &meta.info_hash,
            &meta.name,
            &staged.to_string_lossy(),
            meta.total_length,
        );
        if let Err(error) = parked {
            self.fail_task(&task_id, "internal", &format!("{error:?}"));
            return;
        }
    }

    /// The admitted manifest plus the confirmed selection, for the UI.
    pub fn torrent_manifest(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TorrentManifestView, ServiceError> {
        let task = self.get_for_op(caller, task_id, "get")?;
        if task.source_type != "bittorrent" {
            return Err(ServiceError::NotFound);
        }
        let meta = self.read_manifest(&task)?;
        Ok(TorrentManifestView::of(&meta, task.torrent_selected.clone()))
    }

    /// Confirm a selection: the only transition out of `awaiting_selection`.
    pub fn confirm_torrent_selection(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        task_id: &str,
        files: Vec<usize>,
    ) -> Result<TaskRecord, ServiceError> {
        let task = self.get_for_op(caller, task_id, "submit")?;
        if task.source_type != "bittorrent" {
            return Err(ServiceError::NotFound);
        }
        if task.state != TaskState::AwaitingSelection {
            return Err(ServiceError::Conflict(format!(
                "cannot select files for a task in state {}",
                task.state.as_str()
            )));
        }
        let meta = self.read_manifest(&task)?;
        let (unique, _total) = self.validate_selection(&task, &meta, files)?;
        let staged = task
            .torrent_meta_path
            .clone()
            .ok_or_else(|| ServiceError::Conflict("torrent_metadata_pending".to_owned()))?;
        let updated = self
            .store_lock()
            .confirm_torrent_selection(&task.task_id, task.version, &unique, &staged)?;
        self.schedule_pending();
        Ok(updated)
    }

    /// Settle a task as failed without a running worker.
    ///
    /// Only a task that can still run is failed: a cancelled one stays
    /// cancelled, and its staging is reclaimed separately.
    fn fail_task(&self, task_id: &str, code: &str, message: &str) {
        let Ok(Some(task)) = self.store_lock().get_task_internal(task_id) else {
            return;
        };
        let _ = self
            .store_lock()
            .fail_if_active(task_id, task.version, code, message);
        self.reclaim_if_terminal(task_id);
    }

    /// Whether the task is still the one this fetch belongs to.
    fn still_resolving(&self, task_id: &str) -> bool {
        self.store_lock()
            .get_task_internal(task_id)
            .ok()
            .flatten()
            .is_some_and(|task| task.state == TaskState::Resolving)
    }

    /// Remove the side files of a task that can no longer run.
    fn reclaim_if_terminal(&self, task_id: &str) {
        let Ok(Some(task)) = self.store_lock().get_task_internal(task_id) else {
            return;
        };
        if !task.state.is_terminal() {
            return;
        }
        let _ = fs::remove_file(self.meta_file(task_id));
        let _ = fs::remove_dir_all(self.fetch_dir(task_id));
        if let Some(staging) = task.owned_torrent_staging() {
            crate::bt_publish::remove_staging(&staging);
        }
    }

    /// Where a magnet's transient metadata download lives.
    pub fn fetch_dir(&self, task_id: &str) -> PathBuf {
        self.data_dir.join(META_DIR).join(format!("{task_id}-fetch"))
    }

    /// One activation of a BitTorrent task: worker → verify → publish.
    pub async fn run_torrent(
        self: &Arc<Self>,
        task: &mut TaskRecord,
        control: &Arc<crate::engine::TransferControl>,
    ) -> EngineOutcome {
        let meta = match self.read_manifest(task) {
            Ok(meta) => meta,
            Err(error) => {
                return self.bt_failure(error)
            }
        };
        let selected = match task.torrent_selected.clone() {
            Some(selected) if !selected.is_empty() => selected,
            _ => {
                return EngineOutcome::Failed {
                    code: "torrent_selection_missing",
                    message: "no file selection was confirmed".to_owned(),
                }
            }
        };
        let engine = match self.bt.engine.clone() {
            Some(engine) => engine,
            None => {
                return EngineOutcome::Failed {
                    code: "torrent_engine_unavailable",
                    message: "no BitTorrent engine is configured".to_owned(),
                }
            }
        };
        let destination_path = Path::new(&task.managed_target).to_path_buf();
        let engine_dir = payload_dir(Path::new(&task.managed_target), &task.task_id);
        if let Err(error) = fs::create_dir_all(&engine_dir) {
            return EngineOutcome::Failed {
                code: crate::segments::file_error_code(&error),
                message: error.to_string(),
            };
        }
        let torrent_bytes = match task.torrent_meta_path.as_deref().map(fs::read) {
            Some(Ok(bytes)) => bytes,
            _ => {
                return EngineOutcome::Failed {
                    code: "torrent_manifest_missing",
                    message: "the admitted manifest could not be read".to_owned(),
                }
            }
        };

        let spec = WorkerSpec {
            engine,
            payload_dir: engine_dir.clone(),
            seed_time: self.bt.seed_time,
            bt_stop_timeout: self.bt.stop_timeout,
            max_peers: self.bt.max_peers,
        };
        let worker = match Worker::start(&spec).await {
            Ok(worker) => worker,
            Err(message) => {
                return EngineOutcome::Failed {
                    code: "torrent_engine",
                    message,
                }
            }
        };
        {
            let mut active = self.active_lock();
            if let Some(slot) = active.get_mut(&task.task_id) {
                slot.engine_pid = Some(worker.pid);
            }
        }
        let gid = match worker.add_torrent(&torrent_bytes, &selected).await {
            Ok(gid) => gid,
            Err(message) => {
                worker.shutdown().await;
                return EngineOutcome::Failed {
                    code: "torrent_engine",
                    message,
                }
            }
        };

        let total_selected = torrent::selected_total(&meta, &selected).unwrap_or(meta.total_length);
        let task_id = task.task_id.clone();
        let store = &self.store;
        let mut last_persisted = 0u64;
        let mut last_status: Option<bittorrent::WorkerStatus> = None;
        let mut last_progress_version = task.version;
        let mut ended = None;
        loop {
            if control.is_canceled() {
                worker.force_remove(&gid).await.ok();
                ended = Some(EngineOutcome::Canceled);
                break;
            }
            if control.is_paused() {
                worker.force_pause(&gid).await.ok();
                ended = Some(EngineOutcome::Paused(crate::engine::Checkpoint {
                    part_path: engine_dir.clone(),
                    bytes_written: last_persisted,
                    total_bytes: Some(total_selected),
                    etag: None,
                }));
                break;
            }
            let status = match worker.status(&gid).await {
                Ok(status) => status,
                Err(message) => {
                    ended = Some(EngineOutcome::Failed {
                        code: "torrent_engine",
                        message,
                    });
                    break;
                }
            };
            if status.completed > last_persisted + 256 * 1024 || status.finished() {
                let mut store = store.lock().expect("store lock");
                if let Ok(next) = store.update_progress(
                    &task_id,
                    last_progress_version,
                    status.completed.min(total_selected),
                    Some(total_selected),
                ) {
                    last_progress_version = next;
                    last_persisted = status.completed;
                }
            }
            if status.finished() {
                last_status = Some(status);
                break;
            }
            last_status = Some(status);
            sleep(POLL).await;
        }

        let outcome = match ended {
            Some(outcome) => {
                worker.shutdown().await;
                outcome
            }
            None => {
                let status = last_status.expect("a finished status was recorded");
                // Stop the engine before publishing so no peer upload continues
                // and the staged bytes cannot change underneath the check.
                worker.shutdown().await;
                if status.status == "complete" {
                    self.finish_torrent(
                        task,
                        &meta,
                        &selected,
                        &status,
                        &engine_dir,
                        &destination_path,
                        control,
                    )
                } else {
                    let (code, message) = bittorrent::failure_code(&status);
                    EngineOutcome::Failed { code, message }
                }
            }
        };
        {
            let mut active = self.active_lock();
            if let Some(slot) = active.get_mut(&task.task_id) {
                slot.engine_pid = None;
            }
        }
        outcome
    }

    /// Verify the staged selection and publish it without clobbering anything.
    fn finish_torrent(
        &self,
        task: &mut TaskRecord,
        meta: &TorrentMeta,
        selected: &[usize],
        status: &bittorrent::WorkerStatus,
        engine_dir: &Path,
        destination: &Path,
        control: &Arc<crate::engine::TransferControl>,
    ) -> EngineOutcome {
        {
            // Progress updates advanced the stored version while this
            // activation ran, so the transition is issued against the latest.
            let latest = self
                .store_lock()
                .get_task_internal(&task.task_id)
                .ok()
                .flatten();
            let version = latest.as_ref().map(|latest| latest.version).unwrap_or(task.version);
            let mut store = self.store_lock();
            if let Ok(next) = store.transition_state(
                &task.task_id,
                version,
                TaskState::Verifying,
                status.completed,
                Some(torrent::selected_total(meta, selected).unwrap_or(meta.total_length)),
                None,
                Some(&engine_dir.to_string_lossy()),
                None,
                None,
                Some("verify"),
            ) {
                task.version = next.version;
            }
        }
        // A cancel that arrived during the verify window wins over publication.
        if control.is_canceled() {
            bt_publish::remove_staging(&bt_publish::dir_root(destination, &task.task_id));
            let _ = fs::remove_file(self.meta_file(&task.task_id));
            return EngineOutcome::Canceled;
        }
        let staged = match bt_publish::verify_and_plan(meta, engine_dir, selected, destination) {
            Ok(staged) => staged,
            Err(error) => {
                bt_publish::remove_staging(&bt_publish::dir_root(destination, &task.task_id));
                return EngineOutcome::Failed {
                    code: error.code(),
                    message: error.message(),
                };
            }
        };
        let task_id = task.task_id.clone();
        let store = &self.store;
        let recorded = publish_verified_with_store(&staged, store, &task_id);
        let staging_root = bt_publish::dir_root(destination, &task.task_id);
        match recorded {
            Ok(total) => {
                // Only a successful publication discards the staged payload
                // and settles the recorded plan.
                let _ = store.lock().expect("store lock").clear_bt_publish_plan(&task_id);
                bt_publish::remove_staging(&staging_root);
                EngineOutcome::Completed {
                    bytes_written: total,
                    total_bytes: Some(total),
                }
            }
            // The target is occupied by someone else's file: this task cannot
            // succeed and its payload is no longer useful.
            Err(error @ BtPublishError::DestinationExists(_))
            | Err(error @ BtPublishError::TargetTaken(_)) => {
                let _ = store.lock().expect("store lock").clear_bt_publish_plan(&task_id);
                bt_publish::remove_staging(&staging_root);
                EngineOutcome::Failed {
                    code: error.code(),
                    message: error.message(),
                }
            }
            // Verification, IO or recording failures keep the verified stage so
            // a retry can publish it without re-downloading.
            Err(error) => EngineOutcome::Failed {
                code: error.code(),
                message: error.message(),
            },
        }
    }

    fn bt_failure(&self, error: ServiceError) -> EngineOutcome {
        match error {
            ServiceError::Conflict(message) => EngineOutcome::Failed {
                code: "torrent_state",
                message,
            },
            ServiceError::InvalidRequest(message) => EngineOutcome::Failed {
                code: "torrent_rejected",
                message,
            },
            other => EngineOutcome::Failed {
                code: "internal",
                message: format!("{other:?}"),
            },
        }
    }
}

/// The save directory a magnet's placeholder target lives in.
fn dir_of_placeholder(managed_target: &str) -> Option<PathBuf> {
    let path = Path::new(managed_target);
    if path.file_name().and_then(|name| name.to_str()) == Some(".auto-get-metadata-pending") {
        return path.parent().map(Path::to_path_buf);
    }
    None
}

fn admitted_ref_name(request: &ImportRequest) -> String {
    request
        .torrent
        .as_deref()
        .and_then(|raw| torrent::parse_torrent(raw).ok())
        .map(|meta| meta.name)
        .unwrap_or_default()
}

/// Record the plan, then link the selected files.
fn publish_verified_with_store(
    staged: &crate::bt_publish::VerifiedStage,
    store: &std::sync::Mutex<crate::store::TaskStore>,
    task_id: &str,
) -> Result<u64, BtPublishError> {
    bt_publish::publish_verified(staged, |plan: &BtPublishPlan| {
        let store = store.lock().expect("store lock");
        let latest = store
            .get_task_internal(task_id)
            .ok()
            .flatten()
            .ok_or(("internal", "task vanished".to_owned()))?;
        let encoded = plan
            .encode()
            .map_err(|message| ("internal", message))?;
        store
            .record_bt_publish_plan(task_id, latest.version, &encoded)
            .map_err(|error| ("internal", format!("{error:?}")))
    })
}
