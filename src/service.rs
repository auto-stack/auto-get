use crate::engine::{run_resumable_download, EngineOutcome, ResumeInput, TransferControl};
use crate::policy::{validate_target_in_scopes, AuthorizedCaller, PolicyError, PolicyLoader};
use crate::store::{
    NewTaskInput, ReceiptRecord, SourceAppSummary, StoreError, TaskQueryFilter, TaskRecord,
    TaskState, TaskStore,
};
use crate::Source;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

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
}

pub struct DownloadService {
    store: Mutex<TaskStore>,
    policy: PolicyLoader,
    client: reqwest::Client,
    max_global: usize,
    max_per_origin: usize,
    active: Mutex<HashMap<String, ActiveWorker>>,
}

impl DownloadService {
    pub fn new(
        mut store: TaskStore,
        policy: PolicyLoader,
        max_global: usize,
        max_per_origin: usize,
    ) -> Result<Arc<Self>, ServiceError> {
        store.recover_on_startup()?;
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| ServiceError::Internal(e.to_string()))?;
        let svc = Arc::new(Self {
            store: Mutex::new(store),
            policy,
            client,
            max_global: max_global.max(1),
            max_per_origin: max_per_origin.max(1),
            active: Mutex::new(HashMap::new()),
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
        let outcome = match Source::parse(&task.source_ref) {
            Ok(source) => {
                let dest = PathBuf::from(&task.managed_target);
                let existing_part = task.part_path.as_deref().map(PathBuf::from);
                let mut last_persisted_bytes = task.bytes_written;
                let mut last_persisted_total = task.total_bytes;

                let resume = ResumeInput {
                    existing_part: existing_part.as_deref(),
                    expected_offset: task.bytes_written,
                    expected_total: task.total_bytes,
                    expected_etag: task.etag.as_deref(),
                };

                run_resumable_download(
                    &self.client,
                    &source,
                    &dest,
                    resume,
                    control,
                    |bytes, total| {
                        if bytes.saturating_sub(last_persisted_bytes) >= 256 * 1024
                            || total != last_persisted_total
                        {
                            let mut store = self.store.lock().expect("store lock");
                            if let Ok(next_v) =
                                store.update_progress(&task.task_id, task.version, bytes, total)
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
            Err(msg) => EngineOutcome::Failed {
                code: "invalid_url",
                message: msg.to_owned(),
            },
        };

        {
            let mut store = self.store.lock().expect("store lock");
            if let Ok(Some(latest)) = store.get_task_internal(&task.task_id) {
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
                        None,
                        None,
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

        let mut hasher = Sha256::new();
        hasher.update(source.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(managed_str.as_bytes());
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
                if let Some(part) = task.part_path.as_deref() {
                    let _ = fs::remove_file(part);
                }
                let mut store = self.store.lock().expect("store lock");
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
        if let Some(part) = task.part_path.as_deref() {
            let _ = fs::remove_file(Path::new(part));
        }
        let updated = {
            let mut store = self.store.lock().expect("store lock");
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
