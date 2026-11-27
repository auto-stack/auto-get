use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

pub struct InstanceLock {
    _file: File,
    _path: PathBuf,
}

impl InstanceLock {
    pub fn acquire(data_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        let lock_path = data_dir.join("service.lock");
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(windows)]
        {
            // Exclusive access on Windows; OS releases lock automatically on process exit.
            opts.share_mode(0);
        }
        let file = opts.open(&lock_path)?;
        Ok(Self {
            _file: file,
            _path: lock_path,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Resolving,
    Running,
    Verifying,
    Completed,
    Paused,
    Failed,
    Canceled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Resolving => "resolving",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Paused => "paused",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "resolving" => Some(Self::Resolving),
            "running" => Some(Self::Running),
            "verifying" => Some(Self::Verifying),
            "completed" => Some(Self::Completed),
            "paused" => Some(Self::Paused),
            "failed" => Some(Self::Failed),
            "canceled" => Some(Self::Canceled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskRecord {
    pub seq: i64,
    pub task_id: String,
    pub owner_principal: String,
    pub source_app_id: String,
    pub request_id: String,
    #[serde(skip_serializing)]
    pub request_fingerprint: String,
    pub source_type: String,
    pub source_ref: String,
    pub origin_key: String,
    pub managed_target: String,
    pub state: TaskState,
    pub bytes_written: u64,
    pub total_bytes: Option<u64>,
    pub etag: Option<String>,
    pub part_path: Option<String>,
    pub version: i64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReceiptRecord {
    pub receipt_id: String,
    pub task_id: String,
    pub owner_principal: String,
    pub action: String,
    pub state: TaskState,
    pub bytes_written: u64,
    pub total_bytes: Option<u64>,
    pub managed_target: String,
    pub error_code: Option<String>,
    pub version: i64,
    pub created_at: i64,
}

#[derive(Debug)]
pub enum StoreError {
    Db(rusqlite::Error),
    NotFound,
    StaleVersion,
    IdempotencyConflict,
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 12];
    let _ = getrandom::getrandom(&mut bytes);
    let mut out = String::with_capacity(prefix.len() + 24);
    out.push_str(prefix);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub struct NewTaskInput {
    pub owner_principal: String,
    pub source_app_id: String,
    pub request_id: String,
    pub request_fingerprint: String,
    pub source_type: String,
    pub source_ref: String,
    pub origin_key: String,
    pub managed_target: String,
}

#[derive(Debug, Default, Clone)]
pub struct TaskQueryFilter {
    pub owner_principal: Option<String>,
    pub states: Option<Vec<TaskState>>,
    pub source_app_id: Option<String>,
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceAppSummary {
    pub source_app_id: String,
    pub total_count: i64,
    pub active_count: i64,
    pub queued_count: i64,
    pub paused_count: i64,
    pub completed_count: i64,
    pub failed_count: i64,
    pub canceled_count: i64,
}

pub struct TaskStore {
    conn: Connection,
}

impl TaskStore {
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = db_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL UNIQUE,
                owner_principal TEXT NOT NULL,
                source_app_id TEXT NOT NULL,
                request_id TEXT NOT NULL,
                request_fingerprint TEXT NOT NULL,
                source_type TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                origin_key TEXT NOT NULL,
                managed_target TEXT NOT NULL,
                state TEXT NOT NULL,
                bytes_written INTEGER NOT NULL DEFAULT 0,
                total_bytes INTEGER NULL,
                etag TEXT NULL,
                part_path TEXT NULL,
                version INTEGER NOT NULL DEFAULT 1,
                error_code TEXT NULL,
                error_message TEXT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                UNIQUE(owner_principal, request_id)
            );
            CREATE TABLE IF NOT EXISTS receipts (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                receipt_id TEXT NOT NULL UNIQUE,
                task_id TEXT NOT NULL,
                owner_principal TEXT NOT NULL,
                action TEXT NOT NULL,
                state TEXT NOT NULL,
                bytes_written INTEGER NOT NULL,
                total_bytes INTEGER NULL,
                managed_target TEXT NOT NULL,
                error_code TEXT NULL,
                version INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );",
        )?;
        Ok(Self { conn })
    }

    fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
        let state_str: String = row.get(10)?;
        let state = TaskState::parse(&state_str).unwrap_or(TaskState::Failed);
        Ok(TaskRecord {
            seq: row.get(0)?,
            task_id: row.get(1)?,
            owner_principal: row.get(2)?,
            source_app_id: row.get(3)?,
            request_id: row.get(4)?,
            request_fingerprint: row.get(5)?,
            source_type: row.get(6)?,
            source_ref: row.get(7)?,
            origin_key: row.get(8)?,
            managed_target: row.get(9)?,
            state,
            bytes_written: row.get::<_, i64>(11)? as u64,
            total_bytes: row.get::<_, Option<i64>>(12)?.map(|v| v as u64),
            etag: row.get(13)?,
            part_path: row.get(14)?,
            version: row.get(15)?,
            error_code: row.get(16)?,
            error_message: row.get(17)?,
            created_at: row.get(18)?,
            updated_at: row.get(19)?,
        })
    }

    pub fn submit_task(&mut self, input: NewTaskInput) -> Result<(TaskRecord, bool), StoreError> {
        let existing: Option<TaskRecord> = self
            .conn
            .query_row(
                "SELECT seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                        source_type, source_ref, origin_key, managed_target, state, bytes_written,
                        total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at
                 FROM tasks WHERE owner_principal = ?1 AND request_id = ?2",
                params![input.owner_principal, input.request_id],
                Self::row_to_task,
            )
            .optional()?;

        if let Some(task) = existing {
            if task.request_fingerprint == input.request_fingerprint {
                return Ok((task, false));
            }
            return Err(StoreError::IdempotencyConflict);
        }

        let task_id = random_id("tsk_");
        let now = now_unix_ms();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO tasks (
                task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                source_type, source_ref, origin_key, managed_target, state,
                bytes_written, total_bytes, etag, part_path, version, error_code, error_message,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', 0, NULL, NULL, NULL, 1, NULL, NULL, ?10, ?10)",
            params![
                task_id,
                input.owner_principal,
                input.source_app_id,
                input.request_id,
                input.request_fingerprint,
                input.source_type,
                input.source_ref,
                input.origin_key,
                input.managed_target,
                now
            ],
        )?;
        let receipt_id = random_id("rcp_");
        tx.execute(
            "INSERT INTO receipts (
                receipt_id, task_id, owner_principal, action, state,
                bytes_written, total_bytes, managed_target, error_code, version, created_at
            ) VALUES (?1, ?2, ?3, 'submit', 'queued', 0, NULL, ?4, NULL, 1, ?5)",
            params![
                receipt_id,
                task_id,
                input.owner_principal,
                input.managed_target,
                now
            ],
        )?;
        tx.commit()?;
        let task = self
            .get_task_internal(&task_id)?
            .ok_or(StoreError::NotFound)?;
        Ok((task, true))
    }

    pub fn get_task_internal(&self, task_id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let task = self
            .conn
            .query_row(
                "SELECT seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                        source_type, source_ref, origin_key, managed_target, state, bytes_written,
                        total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at
                 FROM tasks WHERE task_id = ?1",
                params![task_id],
                Self::row_to_task,
            )
            .optional()?;
        Ok(task)
    }

    pub fn list_tasks(
        &self,
        owner_principal: &str,
        state_filter: Option<TaskState>,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<TaskRecord>, Option<i64>), StoreError> {
        let filter = TaskQueryFilter {
            owner_principal: Some(owner_principal.to_owned()),
            states: state_filter.map(|s| vec![s]),
            source_app_id: None,
            query: None,
        };
        self.list_tasks_filtered(&filter, after_seq, limit)
    }

    pub fn list_tasks_filtered(
        &self,
        filter: &TaskQueryFilter,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<TaskRecord>, Option<i64>), StoreError> {
        if let Some(states) = &filter.states {
            if states.is_empty() {
                return Ok((Vec::new(), None));
            }
        }

        let limit_i64 = (limit.clamp(1, 200)) as i64;
        let fetch_limit = limit_i64 + 1;

        let mut clauses: Vec<String> = Vec::new();
        let mut bind_values: Vec<SqlValue> = Vec::new();

        if let Some(owner) = &filter.owner_principal {
            clauses.push("owner_principal = ?".to_owned());
            bind_values.push(SqlValue::Text(owner.clone()));
        }

        if let Some(states) = &filter.states {
            let placeholders = vec!["?"; states.len()].join(", ");
            clauses.push(format!("state IN ({placeholders})"));
            for st in states {
                bind_values.push(SqlValue::Text(st.as_str().to_owned()));
            }
        }

        if let Some(app_id) = &filter.source_app_id {
            let trimmed = app_id.trim();
            if !trimmed.is_empty() {
                clauses.push("source_app_id = ?".to_owned());
                bind_values.push(SqlValue::Text(trimmed.to_owned()));
            }
        }

        if let Some(raw_q) = &filter.query {
            let trimmed = raw_q.trim();
            if !trimmed.is_empty() {
                let escaped = trimmed
                    .to_lowercase()
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_");
                let pattern = format!("%{escaped}%");
                clauses.push(
                    "(LOWER(managed_target) LIKE ? ESCAPE '\\' \
                     OR LOWER(source_ref) LIKE ? ESCAPE '\\' \
                     OR LOWER(source_app_id) LIKE ? ESCAPE '\\' \
                     OR LOWER(task_id) LIKE ? ESCAPE '\\')"
                        .to_owned(),
                );
                for _ in 0..4 {
                    bind_values.push(SqlValue::Text(pattern.clone()));
                }
            }
        }

        clauses.push("seq > ?".to_owned());
        bind_values.push(SqlValue::Integer(after_seq));
        bind_values.push(SqlValue::Integer(fetch_limit));

        let sql = format!(
            "SELECT seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                    source_type, source_ref, origin_key, managed_target, state, bytes_written,
                    total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at
             FROM tasks
             WHERE {}
             ORDER BY seq ASC
             LIMIT ?",
            clauses.join(" AND ")
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind_values), Self::row_to_task)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }

        let next_cursor = if out.len() > limit_i64 as usize {
            out.pop();
            out.last().map(|t| t.seq)
        } else {
            None
        };
        Ok((out, next_cursor))
    }

    pub fn list_source_apps(
        &self,
        owner_principal: Option<&str>,
    ) -> Result<Vec<SourceAppSummary>, StoreError> {
        let mut out = Vec::new();
        let sql_all = "SELECT source_app_id,
                COUNT(*) AS total_count,
                SUM(CASE WHEN state IN ('resolving', 'running', 'verifying') THEN 1 ELSE 0 END) AS active_count,
                SUM(CASE WHEN state = 'queued' THEN 1 ELSE 0 END) AS queued_count,
                SUM(CASE WHEN state = 'paused' THEN 1 ELSE 0 END) AS paused_count,
                SUM(CASE WHEN state = 'completed' THEN 1 ELSE 0 END) AS completed_count,
                SUM(CASE WHEN state = 'failed' THEN 1 ELSE 0 END) AS failed_count,
                SUM(CASE WHEN state = 'canceled' THEN 1 ELSE 0 END) AS canceled_count
            FROM tasks";
        if let Some(owner) = owner_principal {
            let sql = format!(
                "{sql_all} WHERE owner_principal = ?1 GROUP BY source_app_id ORDER BY MIN(seq) ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![owner], Self::row_to_source_summary)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let sql = format!("{sql_all} GROUP BY source_app_id ORDER BY MIN(seq) ASC");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], Self::row_to_source_summary)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    fn row_to_source_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<SourceAppSummary> {
        Ok(SourceAppSummary {
            source_app_id: row.get(0)?,
            total_count: row.get(1)?,
            active_count: row.get(2)?,
            queued_count: row.get(3)?,
            paused_count: row.get(4)?,
            completed_count: row.get(5)?,
            failed_count: row.get(6)?,
            canceled_count: row.get(7)?,
        })
    }

    pub fn list_queued(&self) -> Result<Vec<TaskRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                    source_type, source_ref, origin_key, managed_target, state, bytes_written,
                    total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at
             FROM tasks WHERE state = 'queued' ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], Self::row_to_task)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn transition_state(
        &mut self,
        task_id: &str,
        expected_version: i64,
        new_state: TaskState,
        bytes_written: u64,
        total_bytes: Option<u64>,
        etag: Option<&str>,
        part_path: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        receipt_action: Option<&str>,
    ) -> Result<TaskRecord, StoreError> {
        let now = now_unix_ms();
        let next_version = expected_version + 1;
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            "UPDATE tasks
             SET state = ?1,
                 bytes_written = ?2,
                 total_bytes = ?3,
                 etag = ?4,
                 part_path = ?5,
                 version = ?6,
                 error_code = ?7,
                 error_message = ?8,
                 updated_at = ?9
             WHERE task_id = ?10 AND version = ?11",
            params![
                new_state.as_str(),
                bytes_written as i64,
                total_bytes.map(|v| v as i64),
                etag,
                part_path,
                next_version,
                error_code,
                error_message,
                now,
                task_id,
                expected_version
            ],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        if let Some(action) = receipt_action {
            let (owner, target): (String, String) = tx.query_row(
                "SELECT owner_principal, managed_target FROM tasks WHERE task_id = ?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let receipt_id = random_id("rcp_");
            tx.execute(
                "INSERT INTO receipts (
                    receipt_id, task_id, owner_principal, action, state,
                    bytes_written, total_bytes, managed_target, error_code, version, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    receipt_id,
                    task_id,
                    owner,
                    action,
                    new_state.as_str(),
                    bytes_written as i64,
                    total_bytes.map(|v| v as i64),
                    target,
                    error_code,
                    next_version,
                    now
                ],
            )?;
        }
        tx.commit()?;
        self.get_task_internal(task_id)?.ok_or(StoreError::NotFound)
    }

    pub fn update_progress(
        &mut self,
        task_id: &str,
        expected_version: i64,
        bytes_written: u64,
        total_bytes: Option<u64>,
    ) -> Result<i64, StoreError> {
        let now = now_unix_ms();
        let next_version = expected_version + 1;
        let affected = self.conn.execute(
            "UPDATE tasks
             SET bytes_written = ?1,
                 total_bytes = ?2,
                 version = ?3,
                 updated_at = ?4
             WHERE task_id = ?5 AND version = ?6 AND state = 'running'",
            params![
                bytes_written as i64,
                total_bytes.map(|v| v as i64),
                next_version,
                now,
                task_id,
                expected_version
            ],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        Ok(next_version)
    }

    pub fn get_latest_receipt(
        &self,
        task_id: &str,
        owner_principal: &str,
    ) -> Result<Option<ReceiptRecord>, StoreError> {
        self.get_latest_receipt_by_task(task_id, Some(owner_principal))
    }

    pub fn get_latest_receipt_by_task(
        &self,
        task_id: &str,
        owner_principal: Option<&str>,
    ) -> Result<Option<ReceiptRecord>, StoreError> {
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ReceiptRecord> {
            let state_str: String = row.get(4)?;
            Ok(ReceiptRecord {
                receipt_id: row.get(0)?,
                task_id: row.get(1)?,
                owner_principal: row.get(2)?,
                action: row.get(3)?,
                state: TaskState::parse(&state_str).unwrap_or(TaskState::Failed),
                bytes_written: row.get::<_, i64>(5)? as u64,
                total_bytes: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                managed_target: row.get(7)?,
                error_code: row.get(8)?,
                version: row.get(9)?,
                created_at: row.get(10)?,
            })
        };
        let rec = if let Some(owner) = owner_principal {
            self.conn
                .query_row(
                    "SELECT receipt_id, task_id, owner_principal, action, state,
                            bytes_written, total_bytes, managed_target, error_code, version, created_at
                     FROM receipts
                     WHERE task_id = ?1 AND owner_principal = ?2
                     ORDER BY seq DESC LIMIT 1",
                    params![task_id, owner],
                    map_row,
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT receipt_id, task_id, owner_principal, action, state,
                            bytes_written, total_bytes, managed_target, error_code, version, created_at
                     FROM receipts
                     WHERE task_id = ?1
                     ORDER BY seq DESC LIMIT 1",
                    params![task_id],
                    map_row,
                )
                .optional()?
        };
        Ok(rec)
    }

    pub fn recover_on_startup(&mut self) -> Result<usize, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                    source_type, source_ref, origin_key, managed_target, state, bytes_written,
                    total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at
             FROM tasks WHERE state IN ('queued', 'resolving', 'running', 'verifying')
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], Self::row_to_task)?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        drop(stmt);

        let mut recovered = 0usize;
        for task in candidates {
            let target_path = Path::new(&task.managed_target);
            let target_meta = fs::metadata(target_path).ok();
            let part_exists = task
                .part_path
                .as_deref()
                .is_some_and(|p| Path::new(p).exists());

            if let Some(meta) = target_meta {
                if !part_exists && task.total_bytes.is_none_or(|t| t == meta.len()) {
                    let _ = self.transition_state(
                        &task.task_id,
                        task.version,
                        TaskState::Completed,
                        meta.len(),
                        Some(meta.len()),
                        task.etag.as_deref(),
                        None,
                        None,
                        None,
                        Some("recover_completed"),
                    )?;
                    recovered += 1;
                    continue;
                }
            }

            if let (Some(part), Some(etag)) = (task.part_path.as_deref(), task.etag.as_deref()) {
                if crate::engine::is_strong_etag(etag) {
                    if let Ok(meta) = fs::metadata(part) {
                        if meta.len() > 0 {
                            let _ = self.transition_state(
                                &task.task_id,
                                task.version,
                                TaskState::Queued,
                                meta.len(),
                                task.total_bytes,
                                Some(etag),
                                Some(part),
                                None,
                                None,
                                Some("recover_resumable"),
                            )?;
                            recovered += 1;
                            continue;
                        }
                    }
                }
            }

            if let Some(part) = task.part_path.as_deref() {
                let _ = fs::remove_file(part);
            }
            if task.state != TaskState::Queued
                || task.bytes_written != 0
                || task.part_path.is_some()
            {
                let _ = self.transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Queued,
                    0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("recover_requeue"),
                )?;
                recovered += 1;
            }
        }
        Ok(recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_input(req_id: &str, url: &str) -> NewTaskInput {
        NewTaskInput {
            owner_principal: "app-a".to_owned(),
            source_app_id: "auto-get".to_owned(),
            request_id: req_id.to_owned(),
            request_fingerprint: format!("fp:{url}"),
            source_type: "http".to_owned(),
            source_ref: url.to_owned(),
            origin_key: "http://127.0.0.1:8080".to_owned(),
            managed_target: "C:/tmp/file.bin".to_owned(),
        }
    }

    #[test]
    fn idempotency_and_optimistic_version_enforced() {
        let dir = tempdir().unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();

        let (t1, created) = store
            .submit_task(sample_input("r1", "http://127.0.0.1:8080/a.bin"))
            .unwrap();
        assert!(created);

        let (t2, created2) = store
            .submit_task(sample_input("r1", "http://127.0.0.1:8080/a.bin"))
            .unwrap();
        assert!(!created2);
        assert_eq!(t1.task_id, t2.task_id);

        let conflict = store.submit_task(sample_input("r1", "http://127.0.0.1:8080/b.bin"));
        assert!(matches!(conflict, Err(StoreError::IdempotencyConflict)));

        let running = store
            .transition_state(
                &t1.task_id,
                t1.version,
                TaskState::Running,
                0,
                None,
                None,
                None,
                None,
                None,
                Some("start"),
            )
            .unwrap();
        assert_eq!(running.version, 2);

        let stale = store.update_progress(&t1.task_id, 1, 100, Some(1000));
        assert!(matches!(stale, Err(StoreError::StaleVersion)));
    }

    #[test]
    fn startup_recovery_handles_published_and_resumable_part() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tasks.db");
        let target_done = dir.path().join("done.bin");
        fs::write(&target_done, b"hello").unwrap();

        let part_file = dir.path().join(".auto-get-1.part");
        fs::write(&part_file, b"abc").unwrap();

        let mut store = TaskStore::open(&db_path).unwrap();
        let mut inp1 = sample_input("r1", "http://127.0.0.1/done.bin");
        inp1.managed_target = target_done.to_string_lossy().into_owned();
        let (t1, _) = store.submit_task(inp1).unwrap();
        store
            .transition_state(
                &t1.task_id,
                t1.version,
                TaskState::Verifying,
                5,
                Some(5),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let mut inp2 = sample_input("r2", "http://127.0.0.1/part.bin");
        inp2.managed_target = dir.path().join("part.bin").to_string_lossy().into_owned();
        let (t2, _) = store.submit_task(inp2).unwrap();
        store
            .transition_state(
                &t2.task_id,
                t2.version,
                TaskState::Running,
                3,
                Some(10),
                Some("\"v1\""),
                Some(part_file.to_string_lossy().as_ref()),
                None,
                None,
                None,
            )
            .unwrap();

        let recovered = store.recover_on_startup().unwrap();
        assert_eq!(recovered, 2);

        let r1 = store.get_task_internal(&t1.task_id).unwrap().unwrap();
        assert_eq!(r1.state, TaskState::Completed);

        let r2 = store.get_task_internal(&t2.task_id).unwrap().unwrap();
        assert_eq!(r2.state, TaskState::Queued);
        assert_eq!(r2.bytes_written, 3);
    }

    #[test]
    fn filtered_list_pagination_and_source_summaries() {
        let dir = tempdir().unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();

        let make = |owner: &str, app: &str, req: &str, url: &str, target: &str| NewTaskInput {
            owner_principal: owner.to_owned(),
            source_app_id: app.to_owned(),
            request_id: req.to_owned(),
            request_fingerprint: format!("fp:{req}"),
            source_type: "http".to_owned(),
            source_ref: url.to_owned(),
            origin_key: "http://127.0.0.1:8080".to_owned(),
            managed_target: target.to_owned(),
        };

        let (t1, _) = store
            .submit_task(make(
                "p1",
                "explorer",
                "r1",
                "http://127.0.0.1:8080/Alpha.zip",
                "C:/dl/Alpha.zip",
            ))
            .unwrap();
        let (t2, _) = store
            .submit_task(make(
                "p1",
                "explorer",
                "r2",
                "http://127.0.0.1:8080/Beta.tar",
                "C:/dl/Beta.tar",
            ))
            .unwrap();
        let (t3, _) = store
            .submit_task(make(
                "p2",
                "reader",
                "r3",
                "http://127.0.0.1:8080/Book_100%.epub",
                "C:/dl/Book_100%.epub",
            ))
            .unwrap();

        store
            .transition_state(
                &t1.task_id,
                t1.version,
                TaskState::Running,
                10,
                Some(100),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .transition_state(
                &t2.task_id,
                t2.version,
                TaskState::Completed,
                20,
                Some(20),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        store
            .transition_state(
                &t3.task_id,
                t3.version,
                TaskState::Failed,
                0,
                None,
                None,
                None,
                Some("http_404"),
                Some("missing"),
                None,
            )
            .unwrap();

        let (page1, cur1) = store
            .list_tasks_filtered(
                &TaskQueryFilter {
                    owner_principal: None,
                    states: None,
                    source_app_id: None,
                    query: None,
                },
                0,
                2,
            )
            .unwrap();
        assert_eq!(page1.len(), 2);
        assert!(cur1.is_some());
        let (page2, cur2) = store
            .list_tasks_filtered(&TaskQueryFilter::default(), cur1.unwrap(), 2)
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].task_id, t3.task_id);
        assert!(cur2.is_none());

        // Case-insensitive search + LIKE wildcards escaped
        let (matched, _) = store
            .list_tasks_filtered(
                &TaskQueryFilter {
                    query: Some("100%".to_owned()),
                    ..TaskQueryFilter::default()
                },
                0,
                50,
            )
            .unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].task_id, t3.task_id);

        // Combined state + source_app_id filter
        let (exp_active, _) = store
            .list_tasks_filtered(
                &TaskQueryFilter {
                    source_app_id: Some("explorer".to_owned()),
                    states: Some(vec![TaskState::Running]),
                    ..TaskQueryFilter::default()
                },
                0,
                50,
            )
            .unwrap();
        assert_eq!(exp_active.len(), 1);
        assert_eq!(exp_active[0].task_id, t1.task_id);

        let sources = store.list_source_apps(None).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_app_id, "explorer");
        assert_eq!(sources[0].total_count, 2);
        assert_eq!(sources[0].active_count, 1);
        assert_eq!(sources[0].completed_count, 1);
        assert_eq!(sources[1].source_app_id, "reader");
        assert_eq!(sources[1].failed_count, 1);
    }
}
