use crate::bt_service::BtLimits;
use crate::engine::{
    is_strong_etag, run_resumable_download, EngineOutcome, ResumeInput, TransferControl,
    DEFAULT_TOTAL_TIMEOUT,
};
use crate::policy::{validate_target_in_scopes, AuthorizedCaller, PolicyError, PolicyLoader};
use crate::publish::{publish_staged, ExpectedChecksum, PublishIntent, PublishOutcome};
use crate::segments::{self, staging_root, OriginBudget, Probe, SegmentSet, TransferLimits};
use crate::store::{
    HandoffInput, HandoffState, NewTaskInput, ReceiptRecord, SegmentRecord, SourceAppSummary,
    StoreError, TaskQueryFilter, TaskRecord, TaskState, TaskStore,
};
use crate::Source;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{Notify, Semaphore};

pub(crate) struct ActiveWorker {
    pub(crate) origin_key: String,
    pub(crate) control: Arc<TransferControl>,
    pub(crate) done_notify: Arc<Notify>,
    /// The engine process this activation started, if it is a BitTorrent task.
    pub(crate) engine_pid: Option<u32>,
}

#[derive(Debug)]
pub enum ServiceError {
    InvalidRequest(String),
    PermissionDenied(&'static str),
    NotFound,
    Conflict(String),
    Internal(String),
    Handoff(HandoffError),
    Hls(crate::hls::Error),
}

impl From<crate::hls::Error> for ServiceError {
    fn from(error: crate::hls::Error) -> Self {
        Self::Hls(error)
    }
}

impl From<PolicyError> for ServiceError {
    fn from(error: PolicyError) -> Self {
        match error {
            PolicyError::PermissionDenied(msg) => Self::PermissionDenied(msg),
            PolicyError::PolicyUnavailable(msg) => Self::Internal(msg),
        }
    }
}

impl From<StoreError> for ServiceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::IdempotencyConflict => {
                Self::Conflict("request_id already used with different parameters".to_owned())
            }
            StoreError::StaleVersion => Self::Conflict("stale task version".to_owned()),
            StoreError::HandoffClosed(reason) => {
                Self::Handoff(HandoffError::Closed(reason))
            }
            StoreError::HandoffConfirmed => Self::Handoff(HandoffError::AlreadyConfirmed),
            StoreError::HandoffKeyTaken => Self::Handoff(HandoffError::KeyTaken),
            StoreError::Db(e) => Self::Internal(e.to_string()),
        }
    }
}

/// The directory a store was opened from, for per-task side files.
fn data_dir_of(store: &mut TaskStore) -> PathBuf {
    store.data_dir()
}

pub struct SubmitParams {
    pub request_id: String,
    pub url: String,
    pub destination: PathBuf,
    pub checksum: Option<ExpectedChecksum>,
    /// Request headers the caller vouched for, sent with every attempt.
    pub headers: Vec<(String, String)>,
}

pub struct DownloadService {
    pub(crate) store: Mutex<TaskStore>,
    policy: PolicyLoader,
    client: reqwest::Client,
    max_global: usize,
    max_per_origin: usize,
    active: Mutex<HashMap<String, ActiveWorker>>,
    /// Per-task request headers. They hold cookies, so they stay in memory:
    /// a task resumed after a service restart runs without them.
    request_headers: Mutex<HashMap<String, Vec<(String, String)>>>,
    limits: TransferLimits,
    pub(crate) budget: Arc<OriginBudget>,
    pub(crate) hls: Option<crate::hls_service::Config>,
    handoff_ttl_ms: i64,
    /// BitTorrent limits; the engine is absent unless the host configured one.
    pub(crate) bt: BtLimits,
    /// Root the store was opened from; BitTorrent manifests live under it.
    pub(crate) data_dir: PathBuf,
}

enum Resumed {
    Set(SegmentSet),
    Fresh,
    Failed { code: &'static str, message: String },
}

enum Planned {
    Set(SegmentSet),
    Single,
    Failed { code: &'static str, message: String },
}

fn paused_with_set(set: &SegmentSet) -> EngineOutcome {
    EngineOutcome::Paused(crate::engine::Checkpoint {
        part_path: set.root.clone(),
        bytes_written: set.persisted(),
        total_bytes: Some(set.total),
        etag: Some(set.etag.clone()),
    })
}

pub(crate) fn record_intent(
    store: &Mutex<TaskStore>,
    task_id: &str,
    version: i64,
    intent: &PublishIntent,
) -> Result<(), (&'static str, String)> {
    store
        .lock()
        .expect("store lock")
        .record_publish_intent(task_id, version, intent)
        .map_err(|error| {
            (
                "internal",
                format!("publish intent not recorded: {error:?}"),
            )
        })
}

fn paused_without_checkpoint() -> EngineOutcome {
    EngineOutcome::Paused(crate::engine::Checkpoint {
        part_path: PathBuf::new(),
        bytes_written: 0,
        total_bytes: None,
        etag: None,
    })
}

impl DownloadService {
    pub fn new(
        store: TaskStore,
        policy: PolicyLoader,
        max_global: usize,
        max_per_origin: usize,
    ) -> Result<Arc<Self>, ServiceError> {
        Self::with_limits(
            store,
            policy,
            max_global,
            max_per_origin,
            TransferLimits::default(),
        )
    }

    pub fn with_limits(
        mut store: TaskStore,
        policy: PolicyLoader,
        max_global: usize,
        max_per_origin: usize,
        limits: TransferLimits,
    ) -> Result<Arc<Self>, ServiceError> {
        let data_dir = data_dir_of(&mut store);
        store.recover_on_startup()?;
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| ServiceError::Internal(e.to_string()))?;
        let limits = limits.normalized();
        let budget = Arc::new(OriginBudget::new(
            limits.max_requests_global,
            limits.max_requests_origin,
        ));
        let svc = Arc::new(Self {
            store: Mutex::new(store),
            policy,
            client,
            max_global: max_global.max(1),
            max_per_origin: max_per_origin.max(1),
            active: Mutex::new(HashMap::new()),
            request_headers: Mutex::new(HashMap::new()),
            limits,
            budget,
            handoff_ttl_ms: DEFAULT_HANDOFF_TTL_MS,
            bt: BtLimits::default(),
            hls: None,
            data_dir,
        });
        Ok(svc)
    }

    /// The service's client, or one that also sends the task's request headers
    /// on every request it makes: the plain fetch, the range probe and each
    /// segment. Built with the default builder, like the service's own.
    fn transfer_client(&self, task_id: &str) -> reqwest::Client {
        let headers = self
            .request_headers
            .lock()
            .expect("request headers lock")
            .get(task_id)
            .cloned()
            .unwrap_or_default();
        if headers.is_empty() {
            return self.client.clone();
        }
        let mut defaults = reqwest::header::HeaderMap::new();
        for (name, value) in &headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                defaults.append(name, value);
            }
        }
        reqwest::Client::builder()
            .default_headers(defaults)
            .build()
            .unwrap_or_else(|_| self.client.clone())
    }

    pub(crate) fn active_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, ActiveWorker>> {
        self.active.lock().expect("active lock")
    }

    pub fn set_bt_limits(&mut self, bt: BtLimits) {
        self.bt = bt;
    }

    pub fn authorize(&self, cred: &str, op: &str) -> Result<AuthorizedCaller, ServiceError> {
        Ok(self.policy.authorize(cred, op)?)
    }

    pub fn authorize_any(
        &self,
        cred: &str,
        ops: &[&str],
    ) -> Result<AuthorizedCaller, ServiceError> {
        Ok(self.policy.authorize_any(cred, ops)?)
    }

    pub fn schedule_pending(self: &Arc<Self>) {
        let queued = {
            let store = self.store.lock().expect("store lock");
            store.list_queued().unwrap_or_default()
        };
        if queued.is_empty() {
            return;
        }

        let mut to_spawn = Vec::new();
        {
            let mut active = self.active.lock().expect("active lock");
            let mut store = self.store.lock().expect("store lock");

            for task in queued {
                if active.len() >= self.max_global {
                    break;
                }
                let origin_count = active
                    .values()
                    .filter(|w| w.origin_key == task.origin_key)
                    .count();
                if origin_count >= self.max_per_origin {
                    continue;
                }
                let Ok(running_task) = store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Running,
                    task.bytes_written,
                    task.total_bytes,
                    task.etag.as_deref(),
                    task.part_path.as_deref(),
                    None,
                    None,
                    Some("start"),
                ) else {
                    continue;
                };
                let control = Arc::new(TransferControl::new());
                let done_notify = Arc::new(Notify::new());
                active.insert(
                    running_task.task_id.clone(),
                    ActiveWorker {
                        origin_key: running_task.origin_key.clone(),
                        control: control.clone(),
                        done_notify: done_notify.clone(),
                        engine_pid: None,
                    },
                );
                to_spawn.push((running_task, control, done_notify));
            }
        }

        for (task, control, done_notify) in to_spawn {
            let svc = Arc::clone(self);
            tokio::spawn(async move {
                svc.run_task(task, control, done_notify).await;
            });
        }
    }

    async fn run_task(
        self: Arc<Self>,
        mut task: TaskRecord,
        control: Arc<TransferControl>,
        done_notify: Arc<Notify>,
    ) {
        let outcome = if task.source_type == "bittorrent" {
            self.run_torrent(&mut task, &control).await
        } else if task.source_type == "hls" {
            self.run_hls(&mut task, &control).await
        } else {
            self.execute(&mut task, &control).await
        };

        // A finished transfer never fetches again: its cookies go with it.
        if matches!(outcome, EngineOutcome::Completed { .. } | EngineOutcome::Canceled) {
            self.request_headers
                .lock()
                .expect("request headers lock")
                .remove(&task.task_id);
        }

        {
            let mut store = self.store.lock().expect("store lock");
            if let Ok(Some(latest)) = store.get_task_internal(&task.task_id) {
                // A failure that kept its segment checkpoint stays resumable.
                let keeps_checkpoint = matches!(outcome, EngineOutcome::Failed { .. })
                    && store
                        .list_segments(&task.task_id)
                        .map(|segments| !segments.is_empty())
                        .unwrap_or(false);
                let _ = match outcome {
                    EngineOutcome::Completed {
                        bytes_written,
                        total_bytes,
                    } => store.transition_state(
                        &latest.task_id,
                        latest.version,
                        TaskState::Completed,
                        bytes_written,
                        total_bytes.or(Some(bytes_written)),
                        latest.etag.as_deref(),
                        None,
                        None,
                        None,
                        Some("complete"),
                    ),
                    EngineOutcome::Paused(cp) => {
                        let part_str = cp.part_path.to_string_lossy().into_owned();
                        store.transition_state(
                            &latest.task_id,
                            latest.version,
                            TaskState::Paused,
                            cp.bytes_written,
                            cp.total_bytes,
                            cp.etag.as_deref(),
                            Some(&part_str),
                            None,
                            None,
                            Some("pause"),
                        )
                    }
                    EngineOutcome::Canceled => store.transition_state(
                        &latest.task_id,
                        latest.version,
                        TaskState::Canceled,
                        latest.bytes_written,
                        latest.total_bytes,
                        None,
                        None,
                        None,
                        None,
                        Some("cancel"),
                    ),
                    EngineOutcome::Failed { code, message } => store.transition_state(
                        &latest.task_id,
                        latest.version,
                        TaskState::Failed,
                        latest.bytes_written,
                        latest.total_bytes,
                        if keeps_checkpoint {
                            latest.etag.as_deref()
                        } else {
                            None
                        },
                        if keeps_checkpoint {
                            latest.part_path.as_deref()
                        } else {
                            None
                        },
                        Some(code),
                        Some(&message),
                        Some("fail"),
                    ),
                };
            }
        }

        {
            let mut active = self.active.lock().expect("active lock");
            active.remove(&task.task_id);
        }
        // A BitTorrent task keeps its staging only while it can still resume or
        // publish; a cancelled or failed one leaves nothing behind.
        if task.source_type == "bittorrent" {
            if let Ok(Some(latest)) = self.store.lock().expect("store lock").get_task_internal(&task.task_id) {
                if matches!(latest.state, TaskState::Canceled) {
                    if let Some(staging) = latest.owned_torrent_staging() {
                        crate::bt_publish::remove_staging(&staging);
                    }
                }
            }
        }
        if task.source_type == "hls" {
            let store = self.store_lock();
            if store.get_task_internal(&task.task_id).ok().flatten().is_some_and(|latest| {
                matches!(latest.state, TaskState::Completed | TaskState::Canceled)
            }) {
                crate::hls_service::cleanup(&store, &task);
            }
        }
        done_notify.notify_waiters();
        self.schedule_pending();
    }

    /// Run one activation of a task: a resumed single-connection transfer, a
    /// new or resumed segmented transfer, or the single connection the segmented
    /// path falls back to. Falls back at most once per activation.
    async fn execute(
        self: &Arc<Self>,
        task: &mut TaskRecord,
        control: &Arc<TransferControl>,
    ) -> EngineOutcome {
        let source = match Source::parse(&task.source_ref) {
            Ok(source) => source,
            Err(msg) => {
                return EngineOutcome::Failed {
                    code: "invalid_url",
                    message: msg.to_owned(),
                }
            }
        };
        let destination = PathBuf::from(&task.managed_target);
        let expected = task.checksum.clone();

        // A single-connection `.part` with a strong ETag resumes on its own path.
        let task_id_for_staging = task.task_id.clone();
        let single_part = task
            .part_path
            .clone()
            .map(PathBuf::from)
            .filter(|part| segments::is_owned_staging(&task_id_for_staging, &destination, part))
            .filter(|part| !part.is_dir());
        if let Some(part) = single_part.as_deref() {
            if task.bytes_written > 0 && task.etag.as_deref().is_some_and(is_strong_etag) {
                return self
                    .run_single(
                        task,
                        control,
                        &source,
                        &destination,
                        Some(Path::new(part)),
                        &expected,
                    )
                    .await;
            }
        }

        let deadline = Instant::now() + DEFAULT_TOTAL_TIMEOUT;
        let resumed = match self.resume_set(task, &source, deadline).await {
            Resumed::Set(set) => Some(set),
            Resumed::Fresh => None,
            Resumed::Failed { code, message } => {
                return EngineOutcome::Failed { code, message };
            }
        };
        // A pause or cancel that arrived during the probe ends the activation.
        if let Some(set) = &resumed {
            if control.is_canceled() {
                self.discard_segments(task);
                return EngineOutcome::Canceled;
            }
            if control.is_paused() {
                return paused_with_set(set);
            }
        } else if control.is_canceled() {
            return EngineOutcome::Canceled;
        } else if control.is_paused() {
            return paused_without_checkpoint();
        }
        let set = match resumed {
            Some(set) => set,
            None => match self
                .plan_segments(task, &source, &destination, deadline)
                .await
            {
                Planned::Set(set) => {
                    if control.is_canceled() {
                        self.discard_segments(task);
                        return EngineOutcome::Canceled;
                    }
                    if control.is_paused() {
                        return paused_with_set(&set);
                    }
                    set
                }
                Planned::Single => {
                    return self
                        .run_single(
                            task,
                            control,
                            &source,
                            &destination,
                            single_part.as_deref().map(Path::new),
                            &expected,
                        )
                        .await
                }
                Planned::Failed { code, message } => {
                    return EngineOutcome::Failed { code, message }
                }
            },
        };

        let task_id = task.task_id.clone();
        let total = set.total;
        let outcome = segments::run_segmented(
            &self.transfer_client(&task.task_id),
            &source,
            &set,
            expected.as_ref(),
            &self.limits,
            Arc::clone(&self.budget),
            Arc::clone(control),
            deadline,
            |idx, persisted, sum| {
                let mut store = self.store.lock().expect("store lock");
                if let Ok(()) = store.update_segment_progress(&task_id, idx, persisted) {
                    if let Ok(next_version) =
                        store.update_progress(&task_id, task.version, sum, Some(total))
                    {
                        task.version = next_version;
                    }
                }
            },
        )
        .await;
        match outcome {
            segments::SegmentedOutcome::Assembled { stage } => {
                self.publish(task, &destination, &set, &stage, expected.as_ref(), control)
            }
            segments::SegmentedOutcome::Paused { persisted } => {
                EngineOutcome::Paused(crate::engine::Checkpoint {
                    part_path: set.root.clone(),
                    bytes_written: persisted,
                    total_bytes: Some(set.total),
                    etag: Some(set.etag.clone()),
                })
            }
            segments::SegmentedOutcome::Canceled => {
                self.discard_segments(task);
                EngineOutcome::Canceled
            }
            segments::SegmentedOutcome::Failed {
                code,
                message,
                resumable,
            } => {
                if !resumable {
                    self.discard_segments(task);
                }
                EngineOutcome::Failed { code, message }
            }
            segments::SegmentedOutcome::Fallback { .. } => {
                // The planned identity no longer holds: void this generation,
                // then start one connection from byte zero on the same task.
                self.discard_segments(task);
                let next = {
                    let mut store = self.store.lock().expect("store lock");
                    store.advance_transfer_gen(&task.task_id, task.version, 0)
                };
                match next {
                    Ok(next) => {
                        task.version = next.version;
                        task.transfer_gen = next.transfer_gen;
                    }
                    Err(error) => {
                        return EngineOutcome::Failed {
                            code: "internal",
                            message: format!("fallback record failed: {error:?}"),
                        }
                    }
                }
                task.bytes_written = 0;
                task.total_bytes = None;
                task.etag = None;
                self.run_single(task, control, &source, &destination, None, &expected)
                    .await
            }
        }
    }

    /// Re-prove a stored segment checkpoint against the remote before reusing it.
    async fn resume_set(
        self: &Arc<Self>,
        task: &TaskRecord,
        source: &Source,
        deadline: Instant,
    ) -> Resumed {
        let records = {
            let store = self.store.lock().expect("store lock");
            match store.list_segments(&task.task_id) {
                Ok(records) => records,
                Err(error) => {
                    return Resumed::Failed {
                        code: "internal",
                        message: format!("segment checkpoint unreadable: {error:?}"),
                    }
                }
            }
        };
        if records.is_empty() {
            return Resumed::Fresh;
        }
        let Some(total) = task.total_bytes else {
            self.discard_segments(task);
            return Resumed::Fresh;
        };
        let Some(etag) = task.etag.clone().filter(|etag| is_strong_etag(etag)) else {
            self.discard_segments(task);
            return Resumed::Fresh;
        };
        let Some(root) = task
            .part_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|root| {
                segments::is_owned_staging(&task.task_id, Path::new(&task.managed_target), root)
            })
            .filter(|root| root.is_dir())
        else {
            self.discard_segments(task);
            return Resumed::Fresh;
        };
        let permits = Arc::new(Semaphore::new(self.limits.max_segments));
        match segments::probe(
            &self.transfer_client(&task.task_id),
            source,
            Some(etag.as_str()),
            &permits,
            &self.budget,
            deadline,
        )
        .await
        {
            // `If-Range` answered for the same version and length.
            Probe::Range(identity) if identity.etag == etag && identity.total == total => {
                let mut reconciled = Vec::with_capacity(records.len());
                for record in records {
                    let path = segments::segment_path(&root, record.idx);
                    let trusted = segments::open_segment(&path, record.persisted)
                        .map(|(_file, trusted)| trusted)
                        .unwrap_or(0);
                    reconciled.push(SegmentRecord {
                        persisted: trusted,
                        ..record
                    });
                }
                Resumed::Set(SegmentSet {
                    gen: task.transfer_gen,
                    root,
                    etag,
                    total,
                    segments: reconciled,
                })
            }
            // Changed or no longer range-capable: the checkpoint cannot be trusted.
            Probe::Range(_) | Probe::Plain => {
                self.discard_segments(task);
                Resumed::Fresh
            }
            Probe::Failed(code) => Resumed::Failed {
                code,
                message: format!("download failed ({code})"),
            },
        }
    }

    /// Probe the remote and plan segments when it qualifies; `Single` otherwise.
    async fn plan_segments(
        self: &Arc<Self>,
        task: &mut TaskRecord,
        source: &Source,
        destination: &Path,
        deadline: Instant,
    ) -> Planned {
        let permits = Arc::new(Semaphore::new(self.limits.max_segments));
        let probe = segments::probe(
            &self.transfer_client(&task.task_id),
            source,
            None,
            &permits,
            &self.budget,
            deadline,
        )
        .await;
        let Probe::Range(identity) = probe else {
            return match probe {
                Probe::Failed(code) => Planned::Failed {
                    code,
                    message: format!("download failed ({code})"),
                },
                _ => Planned::Single,
            };
        };
        if identity.total < self.limits.segment_threshold
            || !segments::has_staging_space(destination, identity.total, 2)
        {
            return Planned::Single;
        }
        let ranges = segments::plan_ranges(identity.total, self.limits.max_segments);
        let root = staging_root(destination, &task.task_id);
        if let Err(error) = fs::create_dir_all(&root) {
            return Planned::Failed {
                code: segments::file_error_code(&error),
                message: error.to_string(),
            };
        }
        let gen = task.transfer_gen + 1;
        let records = {
            let mut store = self.store.lock().expect("store lock");
            let recorded = store
                .replace_segments(&task.task_id, gen, &ranges)
                .and_then(|()| {
                    store.set_segment_plan(
                        &task.task_id,
                        &root.to_string_lossy(),
                        &identity.etag,
                        identity.total,
                    )
                })
                .and_then(|()| {
                    store.update_progress(&task.task_id, task.version, 0, Some(identity.total))
                });
            let not_stored = |message: String| Planned::Failed {
                code: "internal",
                message,
            };
            match recorded {
                Ok(next_version) => {
                    task.version = next_version;
                    task.total_bytes = Some(identity.total);
                    task.etag = Some(identity.etag.clone());
                    match store.list_segments(&task.task_id) {
                        Ok(records) => records,
                        Err(error) => {
                            drop(store);
                            segments::remove_staging(&root);
                            return not_stored(format!("segment plan not stored: {error:?}"));
                        }
                    }
                }
                Err(error) => {
                    let _ = store.clear_segments(&task.task_id);
                    drop(store);
                    segments::remove_staging(&root);
                    return not_stored(format!("segment plan not stored: {error:?}"));
                }
            }
        };
        task.part_path = Some(root.to_string_lossy().into_owned());
        Planned::Set(SegmentSet {
            gen,
            root,
            etag: identity.etag,
            total: identity.total,
            segments: records,
        })
    }

    fn discard_segments(&self, task: &TaskRecord) {
        if let Some(root) = task.owned_staging() {
            segments::remove_staging(&root);
        }
        if let Ok(store) = self.store.lock() {
            let _ = store.clear_segments(&task.task_id);
        }
    }

    /// Publish an assembled file after recording the intent, as the engine does.
    fn publish(
        &self,
        task: &mut TaskRecord,
        destination: &Path,
        set: &SegmentSet,
        stage: &Path,
        expected: Option<&ExpectedChecksum>,
        control: &TransferControl,
    ) -> EngineOutcome {
        {
            let root_str = set.root.to_string_lossy().into_owned();
            let mut store = self.store.lock().expect("store lock");
            if let Ok(next) = store.transition_state(
                &task.task_id,
                task.version,
                TaskState::Verifying,
                set.total,
                Some(set.total),
                Some(set.etag.as_str()),
                Some(root_str.as_str()),
                None,
                None,
                Some("verify"),
            ) {
                task.version = next.version;
            }
        }
        // A cancel that arrives before the hard link wins; after it the file is published.
        if control.is_canceled() {
            segments::remove_staging(&set.root);
            self.discard_segments(task);
            return EngineOutcome::Canceled;
        }
        let outcome = publish_staged(destination, stage, expected, |intent| {
            record_intent(&self.store, &task.task_id, task.version, &intent)
        });
        segments::remove_staging(&set.root);
        self.discard_segments(task);
        match outcome {
            PublishOutcome::Published { total } => EngineOutcome::Completed {
                bytes_written: total,
                total_bytes: Some(total),
            },
            PublishOutcome::DestinationExists => EngineOutcome::Failed {
                code: "destination_exists",
                message: "destination exists".to_owned(),
            },
            PublishOutcome::Failed((code, message)) => EngineOutcome::Failed { code, message },
        }
    }

    async fn run_single(
        self: &Arc<Self>,
        task: &mut TaskRecord,
        control: &Arc<TransferControl>,
        source: &Source,
        destination: &Path,
        existing_part: Option<&Path>,
        expected: &Option<ExpectedChecksum>,
    ) -> EngineOutcome {
        let resuming = existing_part.is_some() && task.bytes_written > 0;
        let mut last_persisted_bytes = if resuming { task.bytes_written } else { 0 };
        let mut last_persisted_total = if resuming { task.total_bytes } else { None };
        let task_id = task.task_id.clone();
        let store = &self.store;
        let recorder = |intent: PublishIntent| {
            // Progress updates move the version, so the current one is read back.
            let store = store.lock().expect("store lock");
            let current = store
                .get_task_internal(&task_id)
                .ok()
                .flatten()
                .map(|latest| latest.version);
            let version = current.unwrap_or(i64::MIN);
            store
                .record_publish_intent(&task_id, version, &intent)
                .map_err(|error| {
                    (
                        "internal",
                        format!("publish intent not recorded: {error:?}"),
                    )
                })
        };
        run_resumable_download(
            &self.transfer_client(&task.task_id),
            source,
            destination,
            ResumeInput {
                existing_part,
                expected_offset: if resuming { task.bytes_written } else { 0 },
                expected_total: if resuming { task.total_bytes } else { None },
                expected_etag: if resuming { task.etag.as_deref() } else { None },
                expected_checksum: expected.as_ref(),
                publish_recorder: Some(&recorder),
            },
            Arc::clone(control),
            |bytes, total| {
                if bytes.saturating_sub(last_persisted_bytes) >= 256 * 1024
                    || total != last_persisted_total
                {
                    let mut store = self.store.lock().expect("store lock");
                    if let Ok(next_v) = store.update_progress(&task_id, task.version, bytes, total)
                    {
                        task.version = next_v;
                        last_persisted_bytes = bytes;
                        last_persisted_total = total;
                    }
                }
            },
        )
        .await
    }

    pub fn submit(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        params: SubmitParams,
    ) -> Result<(TaskRecord, bool), ServiceError> {
        if params.request_id.trim().is_empty() {
            return Err(ServiceError::InvalidRequest(
                "request_id is required".to_owned(),
            ));
        }
        let source =
            Source::parse(&params.url).map_err(|e| ServiceError::InvalidRequest(e.to_owned()))?;
        let managed = validate_target_in_scopes(caller, &params.destination)?;
        let managed_str = managed.to_string_lossy().into_owned();

        // Requests without a checksum keep the fingerprint of earlier versions.
        let mut hasher = Sha256::new();
        hasher.update(source.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(managed_str.as_bytes());
        if let Some(checksum) = &params.checksum {
            hasher.update(b"\0");
            hasher.update(checksum.fingerprint_tag().as_bytes());
        }
        let fingerprint = format!("{:x}", hasher.finalize());

        let (task, created) = {
            let mut store = self.store.lock().expect("store lock");
            store.submit_task(NewTaskInput {
                owner_principal: caller.principal.clone(),
                source_app_id: caller.source_app_id.clone(),
                request_id: params.request_id,
                request_fingerprint: fingerprint,
                source_type: "http".to_owned(),
                source_ref: source.as_str().to_owned(),
                origin_key: source.origin_key(),
                managed_target: managed_str,
                checksum: params.checksum,
                torrent: None,
            })?
        };
        if created {
            if !params.headers.is_empty() {
                self.request_headers
                    .lock()
                    .expect("request headers lock")
                    .insert(task.task_id.clone(), params.headers);
            }
            self.schedule_pending();
        }
        let latest = self
            .store
            .lock()
            .expect("store lock")
            .get_task_internal(&task.task_id)?
            .unwrap_or(task);
        Ok((latest, created))
    }

    fn ensure_task_access(
        caller: &AuthorizedCaller,
        task: &TaskRecord,
        op: &str,
    ) -> Result<(), ServiceError> {
        if task.owner_principal == caller.principal || caller.can_global(op) {
            Ok(())
        } else {
            Err(ServiceError::PermissionDenied(
                "task belongs to another principal",
            ))
        }
    }

    pub fn get_for_op(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
        op: &str,
    ) -> Result<TaskRecord, ServiceError> {
        let store = self.store.lock().expect("store lock");
        let task = store
            .get_task_internal(task_id)?
            .ok_or(ServiceError::NotFound)?;
        Self::ensure_task_access(caller, &task, op)?;
        Ok(task)
    }

    pub fn get(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TaskRecord, ServiceError> {
        self.get_for_op(caller, task_id, "get")
    }

    pub fn list(
        &self,
        caller: &AuthorizedCaller,
        state_filter: Option<TaskState>,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<TaskRecord>, Option<i64>), ServiceError> {
        let store = self.store.lock().expect("store lock");
        Ok(store.list_tasks(&caller.principal, state_filter, after_seq, limit)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_filtered(
        &self,
        caller: &AuthorizedCaller,
        global: bool,
        states: Option<Vec<TaskState>>,
        source_app_id: Option<String>,
        query: Option<String>,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<TaskRecord>, Option<i64>), ServiceError> {
        if global && !caller.can_global("list") {
            return Err(ServiceError::PermissionDenied("global list not permitted"));
        }
        let filter = TaskQueryFilter {
            owner_principal: if global {
                None
            } else {
                Some(caller.principal.clone())
            },
            states,
            source_app_id,
            query,
        };
        let store = self.store.lock().expect("store lock");
        Ok(store.list_tasks_filtered(&filter, after_seq, limit)?)
    }

    pub fn list_sources(
        &self,
        caller: &AuthorizedCaller,
        global: bool,
    ) -> Result<Vec<SourceAppSummary>, ServiceError> {
        if global && !(caller.can_global("list") || caller.can_global("sources")) {
            return Err(ServiceError::PermissionDenied(
                "global sources not permitted",
            ));
        }
        let store = self.store.lock().expect("store lock");
        Ok(store.list_source_apps(if global {
            None
        } else {
            Some(caller.principal.as_str())
        })?)
    }

    pub async fn pause(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TaskRecord, ServiceError> {
        let task = self.get_for_op(caller, task_id, "pause")?;
        match task.state {
            TaskState::Paused => return Ok(task),
            // A magnet resolving its metadata has no worker to wait for; its
            // fetch notices the new state and stops.
            TaskState::Queued | TaskState::AwaitingSelection | TaskState::Resolving => {
                let mut store = self.store.lock().expect("store lock");
                return Ok(store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Paused,
                    task.bytes_written,
                    task.total_bytes,
                    task.etag.as_deref(),
                    task.part_path.as_deref(),
                    None,
                    None,
                    Some("pause"),
                )?);
            }
            TaskState::Running | TaskState::Verifying if task.source_type == "hls" || task.state == TaskState::Running => {
                let worker_info = {
                    let active = self.active.lock().expect("active lock");
                    active
                        .get(task_id)
                        .map(|w| (w.control.clone(), w.done_notify.clone()))
                };
                if let Some((control, done_notify)) = worker_info {
                    let notified = done_notify.notified();
                    control.request_pause();
                    notified.await;
                }
                return self.get_for_op(caller, task_id, "pause");
            }
            _ => Err(ServiceError::Conflict(format!(
                "cannot pause task in state {}",
                task.state.as_str()
            ))),
        }
    }

    pub fn resume(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TaskRecord, ServiceError> {
        let task = self.get_for_op(caller, task_id, "resume")?;
        if task.state != TaskState::Paused {
            return Err(ServiceError::Conflict(format!(
                "cannot resume task in state {}",
                task.state.as_str()
            )));
        }
        // A BitTorrent task with no manifest yet resumes into `resolving`, not
        // the schedulable queue: its metadata fetch has to run again first.
        let resumable_without_manifest =
            task.source_type == "bittorrent" && task.torrent_meta_path.is_none();
        let (updated, restart_fetch) = {
            let mut store = self.store.lock().expect("store lock");
            if resumable_without_manifest {
                let resolving = store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Resolving,
                    task.bytes_written,
                    task.total_bytes,
                    task.etag.as_deref(),
                    task.part_path.as_deref(),
                    None,
                    None,
                    Some("resume"),
                )?;
                (resolving, true)
            } else {
                let queued = store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Queued,
                    task.bytes_written,
                    task.total_bytes,
                    task.etag.as_deref(),
                    task.part_path.as_deref(),
                    None,
                    None,
                    Some("resume"),
                )?;
                (queued, false)
            }
        };
        if restart_fetch {
            let svc = Arc::clone(self);
            let task_id = updated.task_id.clone();
            tokio::spawn(async move {
                svc.fetch_magnet_metadata(task_id).await;
            });
        }
        self.schedule_pending();
        Ok(self
            .store
            .lock()
            .expect("store lock")
            .get_task_internal(&updated.task_id)?
            .unwrap_or(updated))
    }

    pub async fn cancel(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TaskRecord, ServiceError> {
        let task = self.get_for_op(caller, task_id, "cancel")?;
        if task.state == TaskState::Completed || task.state == TaskState::Canceled {
            self.request_headers
                .lock()
                .expect("request headers lock")
                .remove(&task.task_id);
            return Ok(task);
        }
        let result = match task.state {
            // A magnet waiting for its metadata is cancellable on the same
            // terms as a queued task: nothing has been transferred.
            TaskState::Queued | TaskState::Paused | TaskState::Resolving => {
                let mut store = self.store.lock().expect("store lock");
                let _ = store.clear_segments(&task.task_id);
                if let Some(part) = task.part_path.as_deref() {
                    segments::remove_staging(Path::new(part));
                }
                if let Some(staging) = task.owned_torrent_staging() {
                    crate::bt_publish::remove_staging(&staging);
                }
                let _ = fs::remove_file(self.meta_file(&task.task_id));
                let _ = fs::remove_dir_all(self.fetch_dir(&task.task_id));
                let outcome = store.transition_state(
                    &task.task_id, task.version, TaskState::Canceled, task.bytes_written,
                    task.total_bytes, None, None, None, None, Some("cancel"),
                )?;
                if task.source_type == "hls" {
                    crate::hls_service::cleanup(&store, &task);
                }
                Ok(outcome)
            }
            TaskState::Running | TaskState::Verifying => {
                let worker_info = {
                    let active = self.active.lock().expect("active lock");
                    active
                        .get(task_id)
                        .map(|w| (w.control.clone(), w.done_notify.clone()))
                };
                if let Some((control, done_notify)) = worker_info {
                    let notified = done_notify.notified();
                    control.request_cancel();
                    notified.await;
                }
                if let Ok(latest) = self.get_for_op(caller, task_id, "cancel") {
                    if latest.state == TaskState::Canceled {
                        if let Some(staging) = latest.owned_torrent_staging() {
                            crate::bt_publish::remove_staging(&staging);
                        }
                        let _ = fs::remove_file(self.meta_file(&latest.task_id));
                    }
                }
                self.get_for_op(caller, task_id, "cancel")
            }
            TaskState::Failed if task.source_type == "hls" => {
                let mut store = self.store_lock();
                let outcome = store.transition_state(
                    &task.task_id, task.version, TaskState::Canceled, task.bytes_written,
                    task.total_bytes, None, None, None, None, Some("cancel"),
                )?;
                crate::hls_service::cleanup(&store, &task);
                Ok(outcome)
            }
            TaskState::Failed if task.source_type == "bittorrent" => {
                let mut store = self.store_lock();
                if let Some(staging) = task.owned_torrent_staging() {
                    crate::bt_publish::remove_staging(&staging);
                }
                let _ = fs::remove_file(self.meta_file(&task.task_id));
                let _ = fs::remove_dir_all(self.fetch_dir(&task.task_id));
                let _ = store.clear_segments(&task.task_id);
                Ok(store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Canceled,
                    task.bytes_written,
                    task.total_bytes,
                    None,
                    None,
                    None,
                    None,
                    Some("cancel"),
                )?)
            }
            TaskState::Failed => Err(ServiceError::Conflict(
                "cannot cancel failed task".to_owned(),
            )),
            TaskState::AwaitingSelection => {
                let mut store = self.store_lock();
                if let Some(part) = task.owned_staging() {
                    segments::remove_staging(&part);
                }
                if let Some(staging) = task.owned_torrent_staging() {
                    crate::bt_publish::remove_staging(&staging);
                }
                let _ = fs::remove_file(self.meta_file(&task.task_id));
                let _ = fs::remove_dir_all(self.fetch_dir(&task.task_id));
                let _ = store.clear_segments(&task.task_id);
                Ok(store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Canceled,
                    task.bytes_written,
                    task.total_bytes,
                    None,
                    None,
                    None,
                    None,
                    Some("cancel"),
                )?)
            }
            TaskState::Completed | TaskState::Canceled => Ok(task),
        };
        if let Ok(ref record) = result {
            if matches!(record.state, TaskState::Completed | TaskState::Canceled) {
                self.request_headers
                    .lock()
                    .expect("request headers lock")
                    .remove(&record.task_id);
            }
        }
        result
    }

    pub fn retry(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<TaskRecord, ServiceError> {
        let task = self.get_for_op(caller, task_id, "retry")?;
        if !matches!(task.state, TaskState::Failed | TaskState::Canceled) {
            return Err(ServiceError::Conflict(format!(
                "cannot retry task in state {}",
                task.state.as_str()
            )));
        }
        let updated = {
            let mut store = self.store.lock().expect("store lock");
            // An interrupted segmented transfer resumes from its checkpoint; the
            // remote identity is re-proved before any of it is reused.
            let keeps_checkpoint = store
                .list_segments(&task.task_id)
                .map(|segments| !segments.is_empty())
                .unwrap_or(false);
            if keeps_checkpoint {
                store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Queued,
                    task.bytes_written,
                    task.total_bytes,
                    task.etag.as_deref(),
                    task.part_path.as_deref(),
                    None,
                    None,
                    Some("retry"),
                )?
            } else {
                if let Some(part) = task.owned_staging() {
                    segments::remove_staging(&part);
                }
                store.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Queued,
                    0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("retry"),
                )?
            }
        };
        self.schedule_pending();
        Ok(self
            .store
            .lock()
            .expect("store lock")
            .get_task_internal(&updated.task_id)?
            .unwrap_or(updated))
    }

    pub fn receipt(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<ReceiptRecord, ServiceError> {
        let store = self.store.lock().expect("store lock");
        let task = store
            .get_task_internal(task_id)?
            .ok_or(ServiceError::NotFound)?;
        Self::ensure_task_access(caller, &task, "receipt")?;
        store
            .get_latest_receipt_by_task(task_id, Some(&task.owner_principal))?
            .ok_or(ServiceError::NotFound)
    }
}

/// Browser handoff protocol (PLAN-007), advertised on `/api/health` and
/// repeated in every handoff reply so a host can tell which contract answered.
pub const HANDOFF_PROTOCOL: &str = "autoscape.handoff/1";
/// A prepared intent may be confirmed within this window, counted from its prepare.
pub const DEFAULT_HANDOFF_TTL_MS: i64 = 10 * 60 * 1000;
/// Longest handoff id a host may mint.
const MAX_HANDOFF_ID_CHARS: usize = 128;

pub struct HandoffParams {
    pub handoff_id: String,
    pub url: String,
    pub destination: PathBuf,
    /// Size the browser reported for the candidate, when it knew one.
    pub known_size: Option<u64>,
}

/// Named rejections of the handoff calls. A closed intent is never reopened.
#[derive(Debug)]
pub enum HandoffError {
    /// Unknown id, or one that belongs to another principal.
    NotFound,
    /// Same id prepared with different url or target.
    Conflict,
    /// The confirmation window elapsed or the caller abandoned it.
    Closed(String),
    /// `abandon` on an intent that already produced its task.
    AlreadyConfirmed,
    /// A task already exists under the intent's task key.
    KeyTaken,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffView {
    pub protocol: &'static str,
    pub handoff_id: String,
    pub state: HandoffState,
    pub abandon_reason: Option<String>,
    pub task_id: Option<String>,
    pub known_size: Option<u64>,
    /// Set while prepared: the wall-clock instant after which confirm is refused.
    pub expires_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskRecord>,
}

/// A host-minted id: printable, unpadded, bounded. The service never parses it.
fn validate_handoff_id(handoff_id: &str) -> Result<(), ServiceError> {
    let valid = !handoff_id.is_empty()
        && handoff_id.len() <= MAX_HANDOFF_ID_CHARS
        && handoff_id.trim() == handoff_id
        && handoff_id.chars().all(|c| c.is_ascii_graphic());
    if valid {
        Ok(())
    } else {
        Err(ServiceError::InvalidRequest(format!(
            "handoff_id must be 1..={MAX_HANDOFF_ID_CHARS} printable ASCII characters without padding"
        )))
    }
}

/// Same bytes as the submit fingerprint of a request without a checksum.
fn handoff_fingerprint(url: &str, managed_target: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    hasher.update(b"\0");
    hasher.update(managed_target.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Second `impl DownloadService` block: browser handoff intents.
impl DownloadService {
    pub fn set_handoff_ttl_ms(&mut self, ttl_ms: i64) {
        self.handoff_ttl_ms = ttl_ms.max(0);
    }

    /// The window `/api/health` advertises; equals the default in production.
    pub fn handoff_ttl_ms(&self) -> i64 {
        self.handoff_ttl_ms
    }

    /// Close an intent whose confirmation window elapsed. Callers hold the
    /// store lock, so this cannot race a confirm of the same id.
    fn settle_expiry(
        store: &mut TaskStore,
        record: crate::store::HandoffRecord,
        ttl_ms: i64,
    ) -> Result<crate::store::HandoffRecord, ServiceError> {
        let expired = record.state == HandoffState::Prepared
            && crate::store::now_unix_ms().saturating_sub(record.created_at) > ttl_ms;
        if !expired {
            return Ok(record);
        }
        store
            .abandon_handoff(&record.owner_principal, &record.handoff_id, "expired")
            .map_err(handoff_store_error)
    }

    fn handoff_view(
        store: &TaskStore,
        record: crate::store::HandoffRecord,
        ttl_ms: i64,
    ) -> Result<HandoffView, ServiceError> {
        let task = match &record.task_id {
            Some(task_id) => Some(
                store
                    .get_task_internal(task_id)
                    .map_err(ServiceError::from)?
                    .ok_or(ServiceError::NotFound)?,
            ),
            None => None,
        };
        Ok(HandoffView {
            protocol: HANDOFF_PROTOCOL,
            handoff_id: record.handoff_id.clone(),
            state: record.state,
            abandon_reason: record.abandon_reason.clone(),
            task_id: record.task_id.clone(),
            known_size: record.known_size,
            expires_at_ms: (record.state == HandoffState::Prepared)
                .then(|| record.created_at + ttl_ms),
            task,
        })
    }

    fn load_handoff(
        store: &mut TaskStore,
        caller: &AuthorizedCaller,
        handoff_id: &str,
        ttl_ms: i64,
    ) -> Result<crate::store::HandoffRecord, ServiceError> {
        let record = store
            .get_handoff(&caller.principal, handoff_id)
            .map_err(ServiceError::from)?
            .ok_or(ServiceError::Handoff(HandoffError::NotFound))?;
        Self::settle_expiry(store, record, ttl_ms)
    }

    /// Validate and persist an intent. Nothing is scheduled and no byte moves
    /// until the host confirms.
    pub fn handoff_prepare(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        params: HandoffParams,
    ) -> Result<(HandoffView, bool), ServiceError> {
        validate_handoff_id(&params.handoff_id)?;
        let source =
            Source::parse(&params.url).map_err(|e| ServiceError::InvalidRequest(e.to_owned()))?;
        let managed = validate_target_in_scopes(caller, &params.destination)?;
        let managed_str = managed.to_string_lossy().into_owned();
        let mut store = self.store.lock().expect("store lock");
        let (record, created) = store
            .prepare_handoff(
                &caller.principal,
                &params.handoff_id,
                &handoff_fingerprint(source.as_str(), &managed_str),
                params.known_size,
                HandoffInput {
                    source_app_id: caller.source_app_id.clone(),
                    request_fingerprint: handoff_fingerprint(source.as_str(), &managed_str),
                    source_ref: source.as_str().to_owned(),
                    origin_key: source.origin_key(),
                    managed_target: managed_str,
                    checksum_algo: None,
                    checksum_value: None,
                },
            )
            .map_err(|e| match e {
                StoreError::IdempotencyConflict => ServiceError::Handoff(HandoffError::Conflict),
                other => ServiceError::from(other),
            })?;
        let ttl = self.handoff_ttl_ms;
        let record = Self::settle_expiry(&mut store, record, ttl)?;
        let view = Self::handoff_view(&store, record, ttl)?;
        Ok((view, created))
    }

    /// Create the intent's single task. Replays return that task.
    pub fn handoff_confirm(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        handoff_id: &str,
    ) -> Result<(HandoffView, bool), ServiceError> {
        let ttl = self.handoff_ttl_ms;
        let (view, created) = {
            let mut store = self.store.lock().expect("store lock");
            let before = Self::load_handoff(&mut store, caller, handoff_id, ttl)?;
            if before.state == HandoffState::Prepared {
                // The policy may have narrowed since prepare: the target must
                // still be inside what the caller may write now.
                if let Some(target) = store.handoff_target(&caller.principal, handoff_id)? {
                    validate_target_in_scopes(caller, &target)?;
                }
            }
            let (record, _task) = store
                .confirm_handoff(&caller.principal, handoff_id)
                .map_err(handoff_store_error)?;
            let created = before.state == HandoffState::Prepared;
            (Self::handoff_view(&store, record, ttl)?, created)
        };
        if created {
            self.schedule_pending();
        }
        Ok((view, created))
    }

    pub fn handoff_get(
        &self,
        caller: &AuthorizedCaller,
        handoff_id: &str,
    ) -> Result<HandoffView, ServiceError> {
        let ttl = self.handoff_ttl_ms;
        let mut store = self.store.lock().expect("store lock");
        let record = Self::load_handoff(&mut store, caller, handoff_id, ttl)?;
        Self::handoff_view(&store, record, ttl)
    }

    pub fn handoff_abandon(
        &self,
        caller: &AuthorizedCaller,
        handoff_id: &str,
    ) -> Result<HandoffView, ServiceError> {
        let ttl = self.handoff_ttl_ms;
        let mut store = self.store.lock().expect("store lock");
        Self::load_handoff(&mut store, caller, handoff_id, ttl)?;
        let record = store
            .abandon_handoff(&caller.principal, handoff_id, "caller")
            .map_err(handoff_store_error)?;
        Self::handoff_view(&store, record, ttl)
    }
}

fn handoff_store_error(error: StoreError) -> ServiceError {
    match error {
        StoreError::NotFound => ServiceError::Handoff(HandoffError::NotFound),
        StoreError::HandoffClosed(reason) => ServiceError::Handoff(HandoffError::Closed(reason)),
        StoreError::HandoffConfirmed => ServiceError::Handoff(HandoffError::AlreadyConfirmed),
        StoreError::HandoffKeyTaken => ServiceError::Handoff(HandoffError::KeyTaken),
        other => ServiceError::from(other),
    }
}

#[cfg(test)]
mod handoff_defaults_tests {
    use super::*;

    #[test]
    fn production_handoff_window_and_protocol_name_are_fixed() {
        assert_eq!(HANDOFF_PROTOCOL, "autoscape.handoff/1");
        assert_eq!(DEFAULT_HANDOFF_TTL_MS, 10 * 60 * 1000);
        // The health reply and the service agree on what a host may expect.
        let dir = tempfile::tempdir().unwrap();
        let store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, br#"{"entries":[]}"#).unwrap();
        let service = DownloadService::new(store, PolicyLoader::new(policy), 1, 1).unwrap();
        let mut service = service;
        let inner = Arc::get_mut(&mut service).unwrap();
        assert_eq!(inner.handoff_ttl_ms, DEFAULT_HANDOFF_TTL_MS);
        inner.set_handoff_ttl_ms(-5);
        assert_eq!(inner.handoff_ttl_ms, 0);
    }

    #[tokio::test]
    async fn canceling_a_paused_or_queued_task_drops_in_memory_request_headers() {
        let dir = tempfile::tempdir().unwrap();
        let store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();
        let target_dir = dir.path().join("out");
        std::fs::create_dir_all(&target_dir).unwrap();
        let target_dir = std::fs::canonicalize(&target_dir).unwrap();
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, br#"{"entries":[]}"#).unwrap();
        let service = DownloadService::new(store, PolicyLoader::new(policy), 1, 1).unwrap();
        let caller = AuthorizedCaller {
            principal: "auto-scape".to_owned(),
            source_app_id: "auto-scape".to_owned(),
            global_operations: Vec::new(),
            dir_scopes: vec![target_dir.clone()],
        };
        let (task, created) = service
            .submit(
                &caller,
                SubmitParams {
                    request_id: "req-cancel-hdr".to_owned(),
                    url: "http://127.0.0.1:9/file.bin".to_owned(),
                    destination: target_dir.join("file.bin"),
                    checksum: None,
                    headers: vec![("cookie".to_owned(), "session=secret".to_owned())],
                },
            )
            .unwrap();
        assert!(created);
        // Move directly to Paused so cancel() hits the non-running branch.
        {
            let mut store = service.store.lock().unwrap();
            let _ = store.transition_state(
                &task.task_id,
                task.version,
                TaskState::Paused,
                0,
                None,
                None,
                None,
                None,
                None,
                Some("pause"),
            );
        }
        assert!(service
            .request_headers
            .lock()
            .unwrap()
            .contains_key(&task.task_id));
        let canceled = service.cancel(&caller, &task.task_id).await.unwrap();
        assert_eq!(canceled.state, TaskState::Canceled);
        assert!(
            !service
                .request_headers
                .lock()
                .unwrap()
                .contains_key(&task.task_id),
            "canceling a paused task must drop its in-memory request headers"
        );
    }
}
