use crate::engine::{
    is_strong_etag, run_resumable_download, EngineOutcome, ResumeInput, TransferControl,
    DEFAULT_TOTAL_TIMEOUT,
};
use crate::policy::{validate_target_in_scopes, AuthorizedCaller, PolicyError, PolicyLoader};
use crate::publish::{publish_staged, ExpectedChecksum, PublishIntent, PublishOutcome};
use crate::segments::{self, staging_root, OriginBudget, Probe, SegmentSet, TransferLimits};
use crate::store::{
    NewTaskInput, ReceiptRecord, SegmentRecord, SourceAppSummary, StoreError, TaskQueryFilter,
    TaskRecord, TaskState, TaskStore,
};
use crate::Source;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{Notify, Semaphore};

struct ActiveWorker {
    origin_key: String,
    control: Arc<TransferControl>,
    done_notify: Arc<Notify>,
}

#[derive(Debug)]
pub enum ServiceError {
    InvalidRequest(String),
    PermissionDenied(&'static str),
    NotFound,
    Conflict(String),
    Internal(String),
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
            StoreError::Db(e) => Self::Internal(e.to_string()),
        }
    }
}

pub struct SubmitParams {
    pub request_id: String,
    pub url: String,
    pub destination: PathBuf,
    pub checksum: Option<ExpectedChecksum>,
}

pub struct DownloadService {
    store: Mutex<TaskStore>,
    policy: PolicyLoader,
    client: reqwest::Client,
    max_global: usize,
    max_per_origin: usize,
    active: Mutex<HashMap<String, ActiveWorker>>,
    limits: TransferLimits,
    budget: Arc<OriginBudget>,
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

fn record_intent(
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
            limits,
            budget,
        });
        Ok(svc)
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
        let outcome = self.execute(&mut task, &control).await;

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
            &self.client,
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
            &self.client,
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
        let probe =
            segments::probe(&self.client, source, None, &permits, &self.budget, deadline).await;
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
            &self.client,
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
            })?
        };
        if created {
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
            TaskState::Queued => {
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
            TaskState::Running | TaskState::Resolving => {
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
        let updated = {
            let mut store = self.store.lock().expect("store lock");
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
                Some("resume"),
            )?
        };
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
            return Ok(task);
        }
        match task.state {
            TaskState::Queued | TaskState::Paused => {
                let mut store = self.store.lock().expect("store lock");
                let _ = store.clear_segments(&task.task_id);
                if let Some(part) = task.part_path.as_deref() {
                    segments::remove_staging(Path::new(part));
                }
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
            TaskState::Running | TaskState::Resolving | TaskState::Verifying => {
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
                self.get_for_op(caller, task_id, "cancel")
            }
            TaskState::Failed => Err(ServiceError::Conflict(
                "cannot cancel failed task".to_owned(),
            )),
            TaskState::Completed | TaskState::Canceled => Ok(task),
        }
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
