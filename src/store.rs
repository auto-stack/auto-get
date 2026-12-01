use crate::publish::{link_no_clobber, resolve_pending_publish, PublishOutcome};
use crate::publish::{ExpectedChecksum, FileIdentity, PublishIntent};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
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
    /// BitTorrent only: metadata is known and the user must confirm a selection.
    AwaitingSelection,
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
            Self::AwaitingSelection => "awaiting_selection",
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
            "awaiting_selection" => Some(Self::AwaitingSelection),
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
    /// The expected whole-file checksum, when the submit supplied one.
    pub checksum: Option<ExpectedChecksum>,
    pub transfer_gen: i64,
    /// BitTorrent: the v1 info hash of the imported manifest.
    pub torrent_info_hash: Option<String>,
    /// BitTorrent: the confirmed 1-based file selection.
    pub torrent_selected: Option<Vec<usize>>,
    /// BitTorrent: torrent name (single file name or multi-file directory name).
    pub torrent_name: Option<String>,
    /// BitTorrent: verified torrent bytes live in this task's own staging.
    #[serde(skip_serializing)]
    pub torrent_meta_path: Option<String>,
    /// BitTorrent: the recorded publication plan, while a publish is in flight.
    #[serde(skip_serializing)]
    pub bt_publish_plan: Option<String>,
    /// Publishes of this task must leave evidence before they count as complete.
    #[serde(skip_serializing)]
    pub evidence: bool,
    #[serde(skip_serializing)]
    pub publish_intent: Option<PublishIntent>,
}

/// One planned byte range of a segmented transfer and its durable progress.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::len_without_is_empty)]
pub struct SegmentRecord {
    pub idx: usize,
    pub gen: i64,
    /// Inclusive byte offsets of the range within the remote resource.
    pub start: u64,
    pub end: u64,
    /// Bytes flushed to disk and recorded here; the only bytes a resume trusts.
    pub persisted: u64,
}

impl SegmentRecord {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// Column list shared by every task read; keep `row_to_task` in the same order.
const TASK_COLUMNS: &str = "seq, task_id, owner_principal, source_app_id, request_id, request_fingerprint,
        source_type, source_ref, origin_key, managed_target, state, bytes_written,
        total_bytes, etag, part_path, version, error_code, error_message, created_at, updated_at,
        checksum_algo, checksum_value, transfer_gen, evidence, publish_part, publish_total, publish_identity,
        torrent_info_hash, torrent_selected, torrent_name, torrent_meta_path, bt_publish_plan";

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
    /// The intent exists but can no longer be taken over; the string is why
    /// (`expired` or `caller`).
    HandoffClosed(String),
    /// The intent already produced its task; it ends through that task instead.
    HandoffConfirmed,
    /// A task already exists under the intent's task key `handoff:<id>`.
    HandoffKeyTaken,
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
    pub checksum: Option<ExpectedChecksum>,
    /// BitTorrent imports carry the manifest identity at creation time.
    pub torrent: Option<TorrentTaskInput>,
}

/// What a BitTorrent task knows when it is first created.
#[derive(Debug, Clone)]
pub struct TorrentTaskInput {
    pub info_hash: String,
    pub name: String,
    pub selected: Option<Vec<usize>>,
    pub meta_path: Option<String>,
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
    data_dir: PathBuf,
}

impl TaskRecord {
    /// The stored staging path, only when it is one this task may own.
    pub fn owned_staging(&self) -> Option<PathBuf> {
        let path = self.part_path.as_deref().map(Path::new)?;
        let destination = Path::new(&self.managed_target);
        (crate::segments::is_owned_staging(&self.task_id, destination, path)
            || crate::bt_publish::is_owned_bt_staging(&self.task_id, destination, path))
        .then(|| path.to_path_buf())
    }

    /// The task's BitTorrent staging root, when it is the one this task may own.
    pub fn owned_torrent_staging(&self) -> Option<PathBuf> {
        if self.source_type != "bittorrent" {
            return None;
        }
        Some(crate::bt_publish::dir_root(
            Path::new(&self.managed_target),
            &self.task_id,
        ))
    }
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
            );
            CREATE TABLE IF NOT EXISTS handoffs (
                owner_principal TEXT NOT NULL,
                handoff_id TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                input TEXT NOT NULL,
                state TEXT NOT NULL,
                abandon_reason TEXT NULL,
                task_id TEXT NULL,
                known_size INTEGER NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (owner_principal, handoff_id)
            );
            CREATE TABLE IF NOT EXISTS hls_plans (
                task_id TEXT PRIMARY KEY,
                plan TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS hls_parts (
                task_id TEXT NOT NULL,
                idx INTEGER NOT NULL,
                checkpoint TEXT NOT NULL,
                PRIMARY KEY (task_id, idx)
            );
            CREATE TABLE IF NOT EXISTS segments (
                task_id TEXT NOT NULL,
                gen INTEGER NOT NULL,
                idx INTEGER NOT NULL,
                start_byte INTEGER NOT NULL,
                end_byte INTEGER NOT NULL,
                persisted INTEGER NOT NULL,
                PRIMARY KEY (task_id, idx)
            );",
        )?;
        // Repeatable upgrade: a database from an earlier plan lacks these columns.
        let mut present = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for name in names {
                present.push(name?);
            }
        }
        for (column, declaration) in [
            ("checksum_algo", "TEXT"),
            ("checksum_value", "TEXT"),
            ("transfer_gen", "INTEGER NOT NULL DEFAULT 0"),
            ("evidence", "INTEGER NOT NULL DEFAULT 0"),
            ("publish_part", "TEXT"),
            ("publish_total", "INTEGER"),
            ("publish_identity", "TEXT"),
            ("torrent_info_hash", "TEXT"),
            ("torrent_selected", "TEXT"),
            ("torrent_name", "TEXT"),
            ("torrent_meta_path", "TEXT"),
            ("bt_publish_plan", "TEXT"),
        ] {
            if !present.iter().any(|name| name == column) {
                conn.execute_batch(&format!(
                    "ALTER TABLE tasks ADD COLUMN {column} {declaration}"
                ))?;
            }
        }
        Ok(Self {
            conn,
            data_dir: db_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(".")),
        })
    }

    /// The directory the database was opened from.
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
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
            checksum: match row.get::<_, Option<String>>(20)? {
                Some(algorithm) => {
                    let value: Option<String> = row.get(21)?;
                    value.and_then(|value| ExpectedChecksum::parse(&algorithm, &value).ok())
                }
                None => None,
            },
            transfer_gen: row.get(22)?,
            torrent_info_hash: row.get(27)?,
            torrent_selected: row
                .get::<_, Option<String>>(28)?
                .map(|raw| raw.split(',').filter_map(|v| v.parse::<usize>().ok()).collect()),
            torrent_name: row.get(29)?,
            torrent_meta_path: row.get(30)?,
            bt_publish_plan: row.get(31)?,
            evidence: row.get::<_, i64>(23)? != 0,
            publish_intent: match (
                row.get::<_, Option<String>>(24)?,
                row.get::<_, Option<i64>>(25)?,
                row.get::<_, Option<String>>(26)?,
            ) {
                (Some(stage_path), Some(total), identity) => Some(PublishIntent {
                    stage_path: PathBuf::from(stage_path),
                    total: total as u64,
                    identity: identity.and_then(|raw| FileIdentity::decode(&raw)),
                }),
                _ => None,
            },
        })
    }

    pub fn submit_task(&mut self, input: NewTaskInput) -> Result<(TaskRecord, bool), StoreError> {
        self.submit_with_hls(input, None)
    }

    pub(crate) fn submit_with_hls(&mut self, input: NewTaskInput, hls: Option<&str>) -> Result<(TaskRecord, bool), StoreError> {
        let existing: Option<TaskRecord> = self
            .conn
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS}
                 FROM tasks WHERE owner_principal = ?1 AND request_id = ?2"
                ),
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
        let tx = self.conn.transaction()?;
        Self::insert_new_task(&tx, &input, &task_id)?;
        if let Some(plan) = hls {
            tx.execute("INSERT INTO hls_plans (task_id, plan) VALUES (?1, ?2)", params![task_id, plan])?;
        }
        tx.commit()?;
        let task = self
            .get_task_internal(&task_id)?
            .ok_or(StoreError::NotFound)?;
        Ok((task, true))
    }

    pub(crate) fn hls_plan(&self, id: &str) -> Result<String, StoreError> {
        Ok(self.conn.query_row("SELECT plan FROM hls_plans WHERE task_id = ?1", [id], |row| row.get(0))?)
    }

    pub(crate) fn hls_parts(&self, id: &str) -> Result<Vec<(usize, String)>, StoreError> {
        let mut stmt = self.conn.prepare("SELECT idx, checkpoint FROM hls_parts WHERE task_id = ?1 ORDER BY idx")?;
        let rows = stmt.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn save_hls_part(&self, id: &str, idx: usize, checkpoint: &str) -> Result<(), StoreError> {
        self.conn.execute("INSERT OR REPLACE INTO hls_parts (task_id, idx, checkpoint) VALUES (?1, ?2, ?3)", params![id, idx, checkpoint])?;
        Ok(())
    }

    pub(crate) fn clear_hls_parts(&self, id: &str) -> Result<(), StoreError> {
        self.conn.execute("DELETE FROM hls_parts WHERE task_id = ?1", [id])?;
        Ok(())
    }

    /// Insert a queued task and its `submit` receipt inside `tx`.
    fn insert_new_task(
        tx: &rusqlite::Transaction<'_>,
        input: &NewTaskInput,
        task_id: &str,
    ) -> Result<(), StoreError> {
        let now = now_unix_ms();
        tx.execute(
            "INSERT INTO tasks (
                task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                source_type, source_ref, origin_key, managed_target, state,
                bytes_written, total_bytes, etag, part_path, version, error_code, error_message,
                created_at, updated_at, checksum_algo, checksum_value, evidence,
                torrent_info_hash, torrent_name, torrent_selected, torrent_meta_path
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', 0, NULL, NULL, NULL, 1, NULL, NULL, ?10, ?10, ?11, ?12, 1, ?13, ?14, ?15, ?16)",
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
                now,
                input.checksum.as_ref().map(|c| c.algorithm.as_str()),
                input.checksum.as_ref().map(|c| c.value.as_str()),
                input.torrent.as_ref().map(|torrent| torrent.info_hash.as_str()),
                input.torrent.as_ref().map(|torrent| torrent.name.as_str()),
                input.torrent.as_ref().and_then(|torrent| torrent.selected.as_ref()).map(
                    |selected| selected.iter().map(usize::to_string).collect::<Vec<_>>().join(","),
                ),
                input.torrent.as_ref().and_then(|torrent| torrent.meta_path.as_deref()),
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
        Ok(())
    }

    pub fn get_task_internal(&self, task_id: &str) -> Result<Option<TaskRecord>, StoreError> {
        let task = self
            .conn
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS}
                 FROM tasks WHERE task_id = ?1"
                ),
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
            "SELECT {TASK_COLUMNS}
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
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS}
             FROM tasks WHERE state = 'queued' ORDER BY seq ASC"
        ))?;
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
                 updated_at = ?9,
                 publish_part = NULL,
                 publish_total = NULL,
                 publish_identity = NULL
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

    /// The durable plan of a segmented transfer, in range order.
    pub fn list_segments(&self, task_id: &str) -> Result<Vec<SegmentRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT idx, gen, start_byte, end_byte, persisted FROM segments
             WHERE task_id = ?1 ORDER BY idx ASC",
        )?;
        let rows = stmt.query_map(params![task_id], |row| {
            Ok(SegmentRecord {
                idx: row.get::<_, i64>(0)? as usize,
                gen: row.get(1)?,
                start: row.get::<_, i64>(2)? as u64,
                end: row.get::<_, i64>(3)? as u64,
                persisted: row.get::<_, i64>(4)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Replace the plan; any earlier generation stops being resumable.
    pub fn replace_segments(
        &mut self,
        task_id: &str,
        gen: i64,
        ranges: &[(u64, u64)],
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM segments WHERE task_id = ?1", params![task_id])?;
        for (idx, (start, end)) in ranges.iter().enumerate() {
            tx.execute(
                "INSERT INTO segments (task_id, gen, idx, start_byte, end_byte, persisted)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                params![task_id, gen, idx as i64, *start as i64, *end as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Bind a segmented task to its staging root and remote identity so a
    /// restart can find and re-prove its checkpoint.
    pub fn set_segment_plan(
        &self,
        task_id: &str,
        root: &str,
        etag: &str,
        total_bytes: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE tasks
             SET part_path = ?2, etag = ?3, total_bytes = ?4
             WHERE task_id = ?1",
            params![task_id, root, etag, total_bytes as i64],
        )?;
        Ok(())
    }

    /// Record that `persisted` bytes of a segment are on disk.
    pub fn update_segment_progress(
        &self,
        task_id: &str,
        idx: usize,
        persisted: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE segments SET persisted = ?3 WHERE task_id = ?1 AND idx = ?2",
            params![task_id, idx as i64, persisted as i64],
        )?;
        Ok(())
    }

    pub fn clear_segments(&self, task_id: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM segments WHERE task_id = ?1", params![task_id])?;
        Ok(())
    }

    /// Persist the publish intent of the running task, before its stage is linked.
    pub fn record_publish_intent(
        &self,
        task_id: &str,
        version: i64,
        intent: &PublishIntent,
    ) -> Result<(), StoreError> {
        let affected = self.conn.execute(
            "UPDATE tasks
             SET publish_part = ?1,
                 publish_total = ?2,
                 publish_identity = ?3
             WHERE task_id = ?4 AND version = ?5 AND state IN ('running', 'verifying')",
            params![
                intent.stage_path.to_string_lossy(),
                intent.total as i64,
                intent.identity.as_ref().map(|identity| identity.encode()),
                task_id,
                version
            ],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        Ok(())
    }

    /// Record the user's confirmed BitTorrent selection and move the task into
    /// the queue. Only a task still awaiting selection may be confirmed.
    pub fn confirm_torrent_selection(
        &mut self,
        task_id: &str,
        version: i64,
        selected: &[usize],
        meta_path: &str,
    ) -> Result<TaskRecord, StoreError> {
        let joined = selected
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let now = now_unix_ms();
        let next_version = version + 1;
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            "UPDATE tasks
             SET torrent_selected = ?1,
                 torrent_meta_path = ?2,
                 state = 'queued',
                 version = ?3,
                 updated_at = ?4
             WHERE task_id = ?5 AND version = ?6 AND state = 'awaiting_selection'",
            params![joined, meta_path, next_version, now, task_id, version],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        let (owner, target): (String, String) = tx.query_row(
            "SELECT owner_principal, managed_target FROM tasks WHERE task_id = ?1",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let receipt_id = random_id("rcp_");
        tx.execute(
            "INSERT INTO receipts (
                receipt_id, task_id, owner_principal, action, state,
                bytes_written, total_bytes, managed_target, error_code, version, created_at
            ) VALUES (?1, ?2, ?3, 'select', 'queued', 0, NULL, ?4, NULL, ?5, ?6)",
            params![receipt_id, task_id, owner, target, next_version, now],
        )?;
        tx.commit()?;
        self.get_task_internal(task_id)?.ok_or(StoreError::NotFound)
    }

    /// Set the final target of a BitTorrent task once its manifest is known.
    ///
    /// A magnet task is created before the torrent name exists; publication,
    /// restart recovery and the folder-open entry all read this column, so it
    /// must be the real destination before the task may run.
    pub fn set_torrent_target(&self, task_id: &str, managed_target: &str) -> Result<(), StoreError> {
        let affected = self.conn.execute(
            "UPDATE tasks SET managed_target = ?1
             WHERE task_id = ?2 AND source_type = 'bittorrent'",
            params![managed_target, task_id],
        )?;
        if affected == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Hold a magnet task in `resolving` while its metadata is fetched. The
    /// scheduler only picks up `queued`, so this keeps the task out of
    /// `run_torrent` before its manifest exists.
    pub fn begin_torrent_resolve(
        &mut self,
        task_id: &str,
        version: i64,
    ) -> Result<TaskRecord, StoreError> {
        self.transition_conditional(
            task_id,
            version,
            TaskState::Resolving,
            0,
            None,
            None,
            None,
            None,
            None,
            Some("metadata"),
            &["queued"],
        )
    }

    /// A state transition that only applies from the named states.
    ///
    /// Unlike `transition_state` this refuses to move a task out of a terminal
    /// state, so a late asynchronous event (a metadata fetch that finishes
    /// after a cancel) cannot revive it.
    #[allow(clippy::too_many_arguments)]
    fn transition_conditional(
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
        from_states: &[&str],
    ) -> Result<TaskRecord, StoreError> {
        let now = now_unix_ms();
        let next_version = expected_version + 1;
        let placeholders = vec!["?"; from_states.len()].join(", ");
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            &format!(
                "UPDATE tasks
                 SET state = ?1,
                     bytes_written = ?2,
                     total_bytes = ?3,
                     etag = ?4,
                     part_path = ?5,
                     version = ?6,
                     error_code = ?7,
                     error_message = ?8,
                     updated_at = ?9,
                     publish_part = NULL,
                     publish_total = NULL,
                     publish_identity = NULL
                 WHERE task_id = ?10 AND version = ?11 AND state IN ({placeholders})"
            ),
            params_from_iter(
                [
                    SqlValue::Text(new_state.as_str().to_owned()),
                    SqlValue::Integer(bytes_written as i64),
                    total_bytes.map(|v| SqlValue::Integer(v as i64)).unwrap_or(SqlValue::Null),
                    etag.map(|v| SqlValue::Text(v.to_owned())).unwrap_or(SqlValue::Null),
                    part_path.map(|v| SqlValue::Text(v.to_owned())).unwrap_or(SqlValue::Null),
                    SqlValue::Integer(next_version),
                    error_code.map(|v| SqlValue::Text(v.to_owned())).unwrap_or(SqlValue::Null),
                    error_message
                        .map(|v| SqlValue::Text(v.to_owned()))
                        .unwrap_or(SqlValue::Null),
                    SqlValue::Integer(now),
                    SqlValue::Text(task_id.to_owned()),
                    SqlValue::Integer(expected_version),
                ]
                .into_iter()
                .chain(from_states.iter().map(|state| SqlValue::Text((*state).to_owned()))),
            ),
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

    /// Fail a task that is still able to run; a cancelled task is left alone.
    pub fn fail_if_active(
        &mut self,
        task_id: &str,
        version: i64,
        code: &str,
        message: &str,
    ) -> Result<bool, StoreError> {
        match self.transition_conditional(
            task_id,
            version,
            TaskState::Failed,
            0,
            None,
            None,
            None,
            Some(code),
            Some(message),
            Some("fail"),
            &["queued", "resolving", "running", "verifying"],
        ) {
            Ok(_) => Ok(true),
            Err(StoreError::StaleVersion) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Park a task in `awaiting_selection` with the manifest identity recorded.
    pub fn await_torrent_selection(
        &mut self,
        task_id: &str,
        version: i64,
        info_hash: &str,
        name: &str,
        meta_path: &str,
        total_bytes: u64,
    ) -> Result<TaskRecord, StoreError> {
        let now = now_unix_ms();
        let next_version = version + 1;
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            "UPDATE tasks
             SET state = 'awaiting_selection',
                 torrent_info_hash = ?1,
                 torrent_name = ?2,
                 torrent_meta_path = ?3,
                 total_bytes = ?4,
                 version = ?5,
                 updated_at = ?6
             WHERE task_id = ?7 AND version = ?8 AND state IN ('queued', 'resolving')",
            params![
                info_hash,
                name,
                meta_path,
                total_bytes as i64,
                next_version,
                now,
                task_id,
                version
            ],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        let (owner, target): (String, String) = tx.query_row(
            "SELECT owner_principal, managed_target FROM tasks WHERE task_id = ?1",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let receipt_id = random_id("rcp_");
        tx.execute(
            "INSERT INTO receipts (
                receipt_id, task_id, owner_principal, action, state,
                bytes_written, total_bytes, managed_target, error_code, version, created_at
            ) VALUES (?1, ?2, ?3, 'metadata', 'awaiting_selection', 0, ?4, ?5, NULL, ?6, ?7)",
            params![receipt_id, task_id, owner, total_bytes as i64, target, next_version, now],
        )?;
        tx.commit()?;
        self.get_task_internal(task_id)?.ok_or(StoreError::NotFound)
    }

    /// Look up a task by its idempotency key, for an import replay.
    pub fn find_by_request(
        &self,
        owner_principal: &str,
        request_id: &str,
    ) -> Result<Option<TaskRecord>, StoreError> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS} FROM tasks
                     WHERE owner_principal = ?1 AND request_id = ?2"
                ),
                params![owner_principal, request_id],
                Self::row_to_task,
            )
            .optional()?)
    }

    /// Record the planned BitTorrent publication before any file is linked.
    pub fn record_bt_publish_plan(
        &self,
        task_id: &str,
        version: i64,
        plan: &str,
    ) -> Result<(), StoreError> {
        let affected = self.conn.execute(
            "UPDATE tasks
             SET bt_publish_plan = ?1
             WHERE task_id = ?2 AND version = ?3 AND state IN ('running', 'verifying')",
            params![plan, task_id, version],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        Ok(())
    }

    /// The stored BitTorrent publication plan, if one was recorded.
    pub fn bt_publish_plan(&self, task_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT bt_publish_plan FROM tasks WHERE task_id = ?1",
                params![task_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Clear a settled BitTorrent plan.
    pub fn clear_bt_publish_plan(&self, task_id: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE tasks SET bt_publish_plan = NULL WHERE task_id = ?1",
            params![task_id],
        )?;
        Ok(())
    }

    /// Move to the next transfer generation: the previous plan is void.
    pub fn advance_transfer_gen(
        &mut self,
        task_id: &str,
        version: i64,
        bytes_written: u64,
    ) -> Result<TaskRecord, StoreError> {
        let now = now_unix_ms();
        let next_version = version + 1;
        let tx = self.conn.transaction()?;
        let affected = tx.execute(
            "UPDATE tasks
             SET transfer_gen = transfer_gen + 1,
                 version = ?1,
                 updated_at = ?2
             WHERE task_id = ?3 AND version = ?4",
            params![next_version, now, task_id, version],
        )?;
        if affected == 0 {
            return Err(StoreError::StaleVersion);
        }
        let receipt_id = random_id("rcp_");
        let (owner, target): (String, String) = tx.query_row(
            "SELECT owner_principal, managed_target FROM tasks WHERE task_id = ?1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "INSERT INTO receipts (
                receipt_id, task_id, owner_principal, action, state,
                bytes_written, total_bytes, managed_target, error_code, version, created_at
            ) VALUES (?1, ?2, ?3, 'fallback', 'running', ?4, NULL, ?5, NULL, ?6, ?7)",
            params![
                receipt_id,
                task_id,
                owner,
                bytes_written as i64,
                target,
                next_version,
                now
            ],
        )?;
        tx.commit()?;
        self.get_task_internal(task_id)?.ok_or(StoreError::NotFound)
    }

    #[allow(clippy::too_many_arguments)]
    fn settle(
        &mut self,
        task: &TaskRecord,
        state: TaskState,
        bytes_written: u64,
        total_bytes: Option<u64>,
        etag: Option<&str>,
        part_path: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
        action: &str,
    ) -> Result<bool, StoreError> {
        self.transition_state(
            &task.task_id,
            task.version,
            state,
            bytes_written,
            total_bytes,
            etag,
            part_path,
            error_code,
            error_message,
            Some(action),
        )?;
        Ok(true)
    }

    pub fn recover_on_startup(&mut self) -> Result<usize, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS}
             FROM tasks WHERE state IN ('queued', 'resolving', 'running', 'verifying')
             ORDER BY seq ASC"
        ))?;
        let rows = stmt.query_map([], Self::row_to_task)?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        drop(stmt);

        let mut recovered = 0usize;
        for task in candidates {
            let hls = (task.source_type == "hls").then(|| task.task_id.clone());
            if self.recover_task(task)? {
                recovered += 1;
            }
            if let Some(id) = hls {
                if let Some(task) = self.get_task_internal(&id)? {
                    if task.state == TaskState::Completed {
                        crate::hls_service::cleanup(self, &task);
                    }
                }
            }
        }
        Ok(recovered)
    }

    fn recover_task(&mut self, task: TaskRecord) -> Result<bool, StoreError> {
        use crate::publish::{file_matches, PendingPublish};
        if task.source_type == "bittorrent" {
            return self.recover_torrent_task(task);
        }
        let target_path = Path::new(&task.managed_target);
        let fresh = |store: &mut Self, task: &TaskRecord| -> Result<bool, StoreError> {
            if let Some(part) = task.owned_staging() {
                crate::segments::remove_staging(&part);
            }
            store.clear_segments(&task.task_id)?;
            if task.state != TaskState::Queued
                || task.bytes_written != 0
                || task.part_path.is_some()
            {
                return store.settle(
                    task,
                    TaskState::Queued,
                    0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "recover_requeue",
                );
            }
            Ok(false)
        };
        let destination_taken =
            |store: &mut Self, task: &TaskRecord, message: &str| -> Result<bool, StoreError> {
                if let Some(part) = task.owned_staging() {
                    crate::segments::remove_staging(&part);
                }
                store.settle(
                    task,
                    TaskState::Failed,
                    task.bytes_written,
                    task.total_bytes,
                    None,
                    None,
                    Some("destination_exists"),
                    Some(message),
                    "recover_destination_exists",
                )
            };

        // A publish that was interrupted is settled by the recorded identity.
        if let Some(intent) = task.publish_intent.clone() {
            let stage = intent.stage_path.clone();
            // A stage outside the task's own staging is neither linked nor removed.
            let hls_stage = task.source_type == "hls"
                && intent.stage_path == crate::hls_service::output_stage(target_path, &task.task_id)
                && crate::hls_service::safe_staging(&intent.stage_path, false).is_ok();
            let pending = if hls_stage || crate::segments::is_owned_staging(
                &task.task_id,
                target_path,
                &intent.stage_path,
            ) {
                resolve_pending_publish(target_path, &intent)
            } else {
                PendingPublish::Lost
            };
            return match pending {
                PendingPublish::Completed { total } => self.settle(
                    &task,
                    TaskState::Completed,
                    total,
                    Some(total),
                    task.etag.as_deref(),
                    None,
                    None,
                    None,
                    "recover_published",
                ),
                PendingPublish::Relink(intent) => {
                    match link_no_clobber(target_path, &intent.stage_path, intent.total) {
                        PublishOutcome::Published { total } => self.settle(
                            &task,
                            TaskState::Completed,
                            total,
                            Some(total),
                            task.etag.as_deref(),
                            None,
                            None,
                            None,
                            "recover_published",
                        ),
                        PublishOutcome::DestinationExists => {
                            destination_taken(self, &task, "destination exists")
                        }
                        PublishOutcome::Failed((code, message)) => {
                            crate::segments::remove_staging(&stage);
                            self.settle(
                                &task,
                                TaskState::Failed,
                                task.bytes_written,
                                task.total_bytes,
                                None,
                                None,
                                Some(code),
                                Some(&message),
                                "recover_publish_failed",
                            )
                        }
                    }
                }
                PendingPublish::DestinationExists => {
                    crate::segments::remove_staging(&stage);
                    destination_taken(self, &task, "destination exists")
                }
                PendingPublish::Lost => fresh(self, &task),
            };
        }

        if task.source_type == "hls" {
            return if fs::symlink_metadata(target_path).is_ok() {
                destination_taken(self, &task, "destination exists without publish evidence")
            } else if task.state == TaskState::Queued {
                Ok(false)
            } else {
                self.settle(&task, TaskState::Queued, task.bytes_written, None, None, None, None, None, "recover_hls")
            };
        }

        // A segmented checkpoint is reconciled file by file; one bad segment
        // never discards the others.
        let segments = self.list_segments(&task.task_id)?;
        if !segments.is_empty() {
            let owned_root =
                task.part_path.as_deref().map(PathBuf::from).filter(|root| {
                    crate::segments::is_owned_staging(&task.task_id, target_path, root)
                });
            let usable = task.total_bytes.is_some()
                && task
                    .etag
                    .as_deref()
                    .is_some_and(crate::engine::is_strong_etag)
                && owned_root.is_some_and(|root| root.is_dir());
            if !usable {
                return fresh(self, &task);
            }
            let root = PathBuf::from(task.part_path.as_deref().unwrap_or_default());
            let mut persisted = 0u64;
            for segment in &segments {
                let path = crate::segments::segment_path(&root, segment.idx);
                let trusted = match crate::segments::open_segment(&path, segment.persisted) {
                    Ok((_file, trusted)) => trusted,
                    Err(_) => 0,
                };
                self.update_segment_progress(&task.task_id, segment.idx, trusted)?;
                persisted += trusted;
            }
            return self.settle(
                &task,
                TaskState::Queued,
                persisted,
                task.total_bytes,
                task.etag.as_deref(),
                task.part_path.as_deref(),
                None,
                None,
                "recover_segments",
            );
        }

        let target_meta = fs::metadata(target_path).ok();
        if task.evidence {
            // This task's completion is only proven by a recorded publish or by
            // its expected checksum; a same-length file at the target is not ours.
            if let Some(meta) = &target_meta {
                let proven = task
                    .checksum
                    .as_ref()
                    .is_some_and(|checksum| file_matches(target_path, checksum).unwrap_or(false));
                if proven {
                    return self.settle(
                        &task,
                        TaskState::Completed,
                        meta.len(),
                        Some(meta.len()),
                        task.etag.as_deref(),
                        None,
                        None,
                        None,
                        "recover_verified",
                    );
                }
                return destination_taken(
                    self,
                    &task,
                    "destination exists without publish evidence",
                );
            }
        } else if let Some(meta) = &target_meta {
            // Rows from before segmented transfers keep the length rule.
            let part_exists = task
                .part_path
                .as_deref()
                .is_some_and(|part| Path::new(part).exists());
            if !part_exists && task.total_bytes.is_none_or(|total| total == meta.len()) {
                return self.settle(
                    &task,
                    TaskState::Completed,
                    meta.len(),
                    Some(meta.len()),
                    task.etag.as_deref(),
                    None,
                    None,
                    None,
                    "recover_completed",
                );
            }
        }

        if let (Some(part), Some(etag)) = (task.part_path.as_deref(), task.etag.as_deref()) {
            if crate::engine::is_strong_etag(etag) {
                if let Ok(meta) = fs::metadata(part) {
                    if meta.len() > 0 {
                        return self.settle(
                            &task,
                            TaskState::Queued,
                            meta.len(),
                            task.total_bytes,
                            Some(etag),
                            Some(part),
                            None,
                            None,
                            "recover_resumable",
                        );
                    }
                }
            }
        }

        fresh(self, &task)
    }
}

/// Remove a magnet's transient metadata download for one task.
fn crp_remove_fetch(data_dir: &Path, task_id: &str) {
    let _ = fs::remove_dir_all(data_dir.join("meta").join(format!("{task_id}-fetch")));
}

impl TaskStore {
    /// Restart recovery for a BitTorrent task.
    ///
    /// The tracked target is the whole save directory for a multi-file import,
    /// so the HTTP rule "the target exists ⇒ someone else owns it" must not be
    /// applied here. A recorded publication plan settles by its own evidence;
    /// otherwise the task simply re-queues, keeping only its admitted manifest,
    /// and the engine reuses whatever valid pieces its control file holds.
    fn recover_torrent_task(&mut self, task: TaskRecord) -> Result<bool, StoreError> {
        use crate::bt_publish::{BtPublishPlan, destination_is_published};

        if let Some(raw) = self.bt_publish_plan(&task.task_id)? {
            let plan = BtPublishPlan::decode(&raw);
            let staged_root = crate::bt_publish::dir_root(
                &plan
                    .as_ref()
                    .map(|plan| plan.destination.clone())
                    .unwrap_or_else(|| PathBuf::from(&task.managed_target)),
                &task.task_id,
            );
            if let Some(plan) = plan.as_ref() {
                if destination_is_published(plan) {
                    crate::bt_publish::remove_staging(&plan.dir_root);
                    let _ = self.clear_bt_publish_plan(&task.task_id);
                    let total: u64 = plan.entries.iter().map(|entry| entry.length).sum();
                    return self.settle(
                        &task,
                        TaskState::Completed,
                        total,
                        Some(total),
                        None,
                        None,
                        None,
                        None,
                        "recover_published",
                    );
                }
                if crate::bt_publish::staging_intact(plan) {
                    // The stage is intact and nothing was published: let the
                    // task publish again from the verified staging after
                    // re-checking it.
                    let _ = self.clear_bt_publish_plan(&task.task_id);
                    return self.settle(
                        &task,
                        TaskState::Queued,
                        task.bytes_written,
                        task.total_bytes,
                        None,
                        None,
                        None,
                        None,
                        "recover_bt_publish",
                    );
                }
            }
            // Neither the destination nor a complete stage: this publication
            // was interrupted part-way. Remove every target whose link already
            // ran, so an interrupted multi-file publish never leaves a partial
            // result the user would mistake for the download.
            if let Some(plan) = plan.as_ref() {
                crate::bt_publish::rollback_partial(plan);
            }
            crate::bt_publish::remove_staging(&staged_root);
            // The manifest stays: the requeued task still knows what to fetch,
            // and its selection is re-validated against it before running.
            let _ = self.clear_bt_publish_plan(&task.task_id);
            return self.settle(
                &task,
                TaskState::Queued,
                0,
                task.total_bytes,
                None,
                None,
                None,
                None,
                "recover_requeue",
            );
        }

        // No publication is in flight: only the manifest must survive. Its
        // staging is rebuilt by the next activation, so nothing else is kept.
        if task.state == TaskState::Running || task.state == TaskState::Verifying {
            return self.settle(
                &task,
                TaskState::Queued,
                task.bytes_written,
                task.total_bytes,
                None,
                None,
                None,
                None,
                "recover_bt_requeue",
            );
        }
        if task.state == TaskState::Resolving {
            // A magnet whose metadata fetch was interrupted: the fetch is a
            // transient side effect, so the task restarts it from scratch.
            crp_remove_fetch(&self.data_dir, &task.task_id);
            return self.settle(
                &task,
                TaskState::Queued,
                task.bytes_written,
                task.total_bytes,
                None,
                None,
                None,
                None,
                "recover_bt_metadata",
            );
        }
        if task.state.is_terminal() {
            // A cancelled or failed task keeps nothing on disk, and no stale
            // plan may outlive it.
            crp_remove_fetch(&self.data_dir, &task.task_id);
            let _ = fs::remove_file(crate::bt_service::manifest_path_for(
                &self.data_dir,
                &task.task_id,
            ));
            if let Some(staging) = task.owned_torrent_staging() {
                crate::bt_publish::remove_staging(&staging);
            }
            let _ = self.clear_bt_publish_plan(&task.task_id);
        }
        Ok(false)
    }
}

/// Lifecycle of one browser handoff intent (PLAN-007). A prepared intent is
/// not a task: lists and the scheduler never see it until `confirm_handoff`
/// creates its single task in the same transaction that marks it confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    Prepared,
    Confirmed,
    Abandoned,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffRecord {
    pub owner_principal: String,
    pub handoff_id: String,
    pub state: HandoffState,
    /// `Some("expired")` or `Some("caller")` once abandoned.
    pub abandon_reason: Option<String>,
    pub task_id: Option<String>,
    /// Size the browser reported for the candidate, when it knew one.
    pub known_size: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Everything a later confirm needs to create the task, stored at prepare.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffInput {
    pub source_app_id: String,
    pub request_fingerprint: String,
    pub source_ref: String,
    pub origin_key: String,
    pub managed_target: String,
    pub checksum_algo: Option<String>,
    pub checksum_value: Option<String>,
}

const HANDOFF_COLUMNS: &str = "owner_principal, handoff_id, fingerprint, input, state, abandon_reason, task_id, known_size, created_at, updated_at";

fn json_db_error(error: serde_json::Error) -> StoreError {
    StoreError::Db(rusqlite::Error::ToSqlConversionFailure(error.into()))
}

/// Second `impl TaskStore` block: browser handoff intents.
impl TaskStore {
    fn row_to_handoff(row: &rusqlite::Row<'_>) -> rusqlite::Result<HandoffRecord> {
        let state = match row.get::<_, String>(4)?.as_str() {
            "confirmed" => HandoffState::Confirmed,
            "abandoned" => HandoffState::Abandoned,
            _ => HandoffState::Prepared,
        };
        Ok(HandoffRecord {
            owner_principal: row.get(0)?,
            handoff_id: row.get(1)?,
            state,
            abandon_reason: row.get(5)?,
            task_id: row.get(6)?,
            known_size: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
        })
    }

    /// Persist an intent. Replaying the same key with the same parameters
    /// returns the existing record whatever its state; different parameters
    /// are a conflict.
    pub fn prepare_handoff(
        &mut self,
        owner_principal: &str,
        handoff_id: &str,
        fingerprint: &str,
        known_size: Option<u64>,
        input: HandoffInput,
    ) -> Result<(HandoffRecord, bool), StoreError> {
        if let Some(existing) = self.get_handoff(owner_principal, handoff_id)? {
            let stored: String = self.conn.query_row(
                "SELECT fingerprint FROM handoffs WHERE owner_principal = ?1 AND handoff_id = ?2",
                params![owner_principal, handoff_id],
                |row| row.get(0),
            )?;
            if stored != fingerprint {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok((existing, false));
        }
        let now = now_unix_ms();
        self.conn.execute(
            "INSERT INTO handoffs (
                owner_principal, handoff_id, fingerprint, input, state,
                abandon_reason, task_id, known_size, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, 'prepared', NULL, NULL, ?5, ?6, ?6)",
            params![
                owner_principal,
                handoff_id,
                fingerprint,
                serde_json::to_string(&input).map_err(json_db_error)?,
                known_size.map(|v| v as i64),
                now,
            ],
        )?;
        Ok((
            self.get_handoff(owner_principal, handoff_id)?
                .ok_or(StoreError::NotFound)?,
            true,
        ))
    }

    /// The target directory a prepared intent would write to, for a fresh
    /// scope check at confirm time.
    pub fn handoff_target(
        &self,
        owner_principal: &str,
        handoff_id: &str,
    ) -> Result<Option<PathBuf>, StoreError> {
        let Some(record) = self.get_handoff(owner_principal, handoff_id)? else {
            return Ok(None);
        };
        if record.state != HandoffState::Prepared {
            return Ok(None);
        }
        let raw: String = self.conn.query_row(
            "SELECT input FROM handoffs WHERE owner_principal = ?1 AND handoff_id = ?2",
            params![owner_principal, handoff_id],
            |row| row.get(0),
        )?;
        let input: HandoffInput = serde_json::from_str(&raw).map_err(|e| {
            StoreError::Db(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(e),
            ))
        })?;
        Ok(Some(PathBuf::from(input.managed_target)))
    }

    pub fn get_handoff(
        &self,
        owner_principal: &str,
        handoff_id: &str,
    ) -> Result<Option<HandoffRecord>, StoreError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {HANDOFF_COLUMNS} FROM handoffs
                     WHERE owner_principal = ?1 AND handoff_id = ?2"
                ),
                params![owner_principal, handoff_id],
                Self::row_to_handoff,
            )
            .optional()
            .map_err(Into::into)
    }

    fn set_handoff_state(
        tx: &rusqlite::Transaction<'_>,
        owner_principal: &str,
        handoff_id: &str,
        state: &str,
        reason: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<(), StoreError> {
        tx.execute(
            "UPDATE handoffs
             SET state = ?3, abandon_reason = ?4, task_id = COALESCE(?5, task_id), updated_at = ?6
             WHERE owner_principal = ?1 AND handoff_id = ?2",
            params![
                owner_principal,
                handoff_id,
                state,
                reason,
                task_id,
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    /// Close an intent that never produced a task (idempotent). The service
    /// holds its store lock across read-then-write callers, so this cannot
    /// interleave with a confirm.
    pub fn abandon_handoff(
        &mut self,
        owner_principal: &str,
        handoff_id: &str,
        reason: &str,
    ) -> Result<HandoffRecord, StoreError> {
        let record = self
            .get_handoff(owner_principal, handoff_id)?
            .ok_or(StoreError::NotFound)?;
        match record.state {
            HandoffState::Abandoned => Ok(record),
            HandoffState::Confirmed => Err(StoreError::HandoffConfirmed),
            HandoffState::Prepared => {
                let tx = self.conn.transaction()?;
                Self::set_handoff_state(&tx, owner_principal, handoff_id, "abandoned", Some(reason), None)?;
                tx.commit()?;
                self.get_handoff(owner_principal, handoff_id)?
                    .ok_or(StoreError::NotFound)
            }
        }
    }

    /// Create the one task of an intent and mark it confirmed in the same
    /// transaction. A replay returns the first result; a closed intent is a
    /// named rejection and never creates a task.
    pub fn confirm_handoff(
        &mut self,
        owner_principal: &str,
        handoff_id: &str,
    ) -> Result<(HandoffRecord, Option<TaskRecord>), StoreError> {
        let record = self
            .get_handoff(owner_principal, handoff_id)?
            .ok_or(StoreError::NotFound)?;
        match record.state {
            HandoffState::Abandoned => Err(StoreError::HandoffClosed(
                record.abandon_reason.unwrap_or_else(|| "caller".to_owned()),
            )),
            HandoffState::Confirmed => {
                let task = record.task_id.as_deref().map(|id| self.get_task_internal(id)).transpose()?.flatten();
                Ok((record, task))
            }
            HandoffState::Prepared => {
                // `handoff:<id>` is the task key of this intent. A plain submit may already
                // have used it: refuse by name instead of surfacing the unique index.
                let taken: bool = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM tasks WHERE owner_principal = ?1 AND request_id = ?2",
                        params![owner_principal, format!("handoff:{handoff_id}")],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if taken {
                    return Err(StoreError::HandoffKeyTaken);
                }
                let raw: String = self.conn.query_row(
                    "SELECT input FROM handoffs WHERE owner_principal = ?1 AND handoff_id = ?2",
                    params![owner_principal, handoff_id],
                    |row| row.get(0),
                )?;
                let input: HandoffInput = serde_json::from_str(&raw).map_err(|e| {
                    StoreError::Db(rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    ))
                })?;
                let checksum = match (input.checksum_algo, input.checksum_value) {
                    (Some(algorithm), Some(value)) => {
                        Some(ExpectedChecksum::parse(&algorithm, &value).map_err(|_| {
                            StoreError::Db(rusqlite::Error::InvalidQuery)
                        })?)
                    }
                    _ => None,
                };
                let task_id = random_id("tsk_");
                let tx = self.conn.transaction()?;
                Self::insert_new_task(
                    &tx,
                    &NewTaskInput {
                        owner_principal: owner_principal.to_owned(),
                        source_app_id: input.source_app_id,
                        request_id: format!("handoff:{handoff_id}"),
                        request_fingerprint: input.request_fingerprint,
                        source_type: "http".to_owned(),
                        source_ref: input.source_ref,
                        origin_key: input.origin_key,
                        managed_target: input.managed_target,
                        checksum,
                        torrent: None,
                    },
                    &task_id,
                )?;
                Self::set_handoff_state(&tx, owner_principal, handoff_id, "confirmed", None, Some(&task_id))?;
                tx.commit()?;
                let task = self.get_task_internal(&task_id)?;
                let record = self
                    .get_handoff(owner_principal, handoff_id)?
                    .ok_or(StoreError::NotFound)?;
                Ok((record, task))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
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
            checksum: None,
            torrent: None,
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

        // t1 is a row written before publish evidence existed.
        store
            .conn
            .execute(
                "UPDATE tasks SET evidence = 0 WHERE task_id = ?1",
                params![t1.task_id],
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

    /// A database written by PLAN-002/003 has none of the new columns.
    fn legacy_database(path: &Path, task_id: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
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
            INSERT INTO tasks (task_id, owner_principal, source_app_id, request_id, request_fingerprint,
                source_type, source_ref, origin_key, managed_target, state, bytes_written, created_at, updated_at)
            VALUES ('tsk_old', 'app-a', 'auto-get', 'r-old', 'fp', 'http', 'http://127.0.0.1/old.bin',
                'http://127.0.0.1', 'C:/tmp/old.bin', 'queued', 0, 1, 1);",
        )
        .unwrap();
        assert!(task_id.is_empty() || task_id == "tsk_old");
    }

    #[test]
    fn old_database_upgrades_repeatably_and_keeps_its_rows() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tasks.db");
        legacy_database(&db_path, "tsk_old");

        let mut store = TaskStore::open(&db_path).unwrap();
        let old = store.get_task_internal("tsk_old").unwrap().unwrap();
        assert!(!old.evidence);
        assert_eq!(old.checksum, None);
        assert_eq!(old.transfer_gen, 0);
        assert_eq!(old.publish_intent, None);
        assert!(store.list_segments("tsk_old").unwrap().is_empty());

        let (created, was_created) = store
            .submit_task(sample_input("r1", "http://127.0.0.1/a.bin"))
            .unwrap();
        assert!(was_created);
        assert!(created.evidence);

        // Opening the upgraded database again neither fails nor duplicates columns.
        drop(store);
        let mut store = TaskStore::open(&db_path).unwrap();
        let (replayed, was_created) = store
            .submit_task(sample_input("r1", "http://127.0.0.1/a.bin"))
            .unwrap();
        assert!(!was_created);
        assert_eq!(replayed.task_id, created.task_id);
        let mut columns = Vec::new();
        {
            let mut stmt = store.conn.prepare("PRAGMA table_info(tasks)").unwrap();
            let names = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
            for name in names {
                columns.push(name.unwrap());
            }
        }
        assert_eq!(columns.iter().filter(|name| *name == "evidence").count(), 1);
    }

    fn running_task(store: &mut TaskStore, target: &Path, req_id: &str) -> TaskRecord {
        let mut input = sample_input(req_id, "http://127.0.0.1/range.bin");
        input.managed_target = target.to_string_lossy().into_owned();
        let (task, _) = store.submit_task(input).unwrap();
        store
            .transition_state(
                &task.task_id,
                task.version,
                TaskState::Running,
                0,
                None,
                None,
                None,
                None,
                None,
                Some("start"),
            )
            .unwrap()
    }

    #[test]
    fn recovery_never_touches_staging_the_task_does_not_own() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("out.bin");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("important.txt"), b"keep").unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();
        let mut input = sample_input("x1", "http://127.0.0.1/range.bin");
        input.managed_target = target.to_string_lossy().into_owned();
        store.submit_task(input).unwrap();
        // A corrupted or tampered row points the task at an unrelated directory.
        let foreign = running_task(&mut store, &target, "x2");
        let task = store
            .transition_state(
                &foreign.task_id,
                foreign.version,
                TaskState::Running,
                4,
                Some(30),
                Some("\"v1\""),
                Some(elsewhere.to_string_lossy().as_ref()),
                None,
                None,
                None,
            )
            .unwrap();
        store
            .replace_segments(&task.task_id, 1, &[(0, 29)])
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let recovered = store.get_task_internal(&task.task_id).unwrap().unwrap();
        assert_eq!(recovered.state, TaskState::Queued);
        assert_eq!(recovered.part_path, None);
        assert!(store.list_segments(&task.task_id).unwrap().is_empty());
        assert_eq!(fs::read(elsewhere.join("important.txt")).unwrap(), b"keep");
        // A publish intent outside the task's staging is dropped, not linked or removed.
        let stage = dir.path().join("not-staging.part");
        fs::write(&stage, b"foreign").unwrap();
        let third = running_task(&mut store, &target, "x3");
        store
            .record_publish_intent(
                &third.task_id,
                third.version,
                &PublishIntent {
                    stage_path: stage.clone(),
                    total: 7,
                    identity: None,
                },
            )
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let requeued = store.get_task_internal(&third.task_id).unwrap().unwrap();
        assert_eq!(requeued.state, TaskState::Queued);
        assert!(!target.exists());
        assert_eq!(fs::read(&stage).unwrap(), b"foreign");
    }

    #[test]
    fn segment_recovery_truncates_uncommitted_tails_and_redoes_short_files() {
        use crate::segments::{open_segment, segment_path};
        let dir = tempdir().unwrap();
        let target = dir.path().join("out.bin");
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();
        let mut task = running_task(&mut store, &target, "s1");
        let root = crate::segments::staging_root(&target, &task.task_id);
        fs::create_dir_all(&root).unwrap();
        store
            .replace_segments(&task.task_id, 1, &[(0, 9), (10, 19), (20, 29)])
            .unwrap();
        // Segments fully, partly and wrongly persisted on disk.
        fs::write(segment_path(&root, 0), [7u8; 10]).unwrap();
        fs::write(segment_path(&root, 1), [7u8; 6]).unwrap();
        fs::write(segment_path(&root, 2), [7u8; 2]).unwrap();
        store.update_segment_progress(&task.task_id, 0, 10).unwrap();
        store.update_segment_progress(&task.task_id, 1, 4).unwrap();
        store.update_segment_progress(&task.task_id, 2, 5).unwrap();
        task = store
            .transition_state(
                &task.task_id,
                task.version,
                TaskState::Running,
                19,
                Some(30),
                Some("\"v1\""),
                Some(root.to_string_lossy().as_ref()),
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let recovered = store.get_task_internal(&task.task_id).unwrap().unwrap();
        assert_eq!(recovered.state, TaskState::Queued);
        assert_eq!(recovered.etag.as_deref(), Some("\"v1\""));
        assert_eq!(recovered.part_path.as_deref(), root.to_str());

        let segments = store.list_segments(&task.task_id).unwrap();
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.persisted)
                .collect::<Vec<_>>(),
            vec![10, 4, 0]
        );
        assert_eq!(recovered.bytes_written, 14);
        assert_eq!(fs::metadata(segment_path(&root, 0)).unwrap().len(), 10);
        assert_eq!(fs::metadata(segment_path(&root, 1)).unwrap().len(), 4);
        assert_eq!(fs::metadata(segment_path(&root, 2)).unwrap().len(), 0);
        // The next activation reopens exactly at the trusted offsets.
        assert_eq!(open_segment(&segment_path(&root, 1), 4).unwrap().1, 4);
    }

    #[test]
    fn publish_intent_settles_every_interrupted_window_by_identity() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tasks.db");
        let target = dir.path().join("out.bin");
        let mut store = TaskStore::open(&db_path).unwrap();
        let mut task = running_task(&mut store, &target, "w1");
        let stage = dir.path().join(".auto-get-stage.part");
        fs::write(&stage, b"published-bytes").unwrap();
        let identity = crate::publish::file_identity(&stage).unwrap();
        task = store
            .transition_state(
                &task.task_id,
                task.version,
                TaskState::Verifying,
                15,
                Some(15),
                Some("\"v1\""),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let intent = PublishIntent {
            stage_path: stage.clone(),
            total: 15,
            identity: identity.clone(),
        };
        store
            .record_publish_intent(&task.task_id, task.version, &intent)
            .unwrap();
        assert!(store
            .record_publish_intent(&task.task_id, task.version + 7, &intent)
            .is_err());

        // Window 1: intent recorded, link not made -> the stage is linked again.
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let done = store.get_task_internal(&task.task_id).unwrap().unwrap();
        assert_eq!(done.state, TaskState::Completed);
        assert_eq!(done.bytes_written, 15);
        assert_eq!(done.publish_intent, None);
        assert_eq!(fs::read(&target).unwrap(), b"published-bytes");
        assert!(!stage.exists());

        // Window 2: a same-length foreign file occupies the target; it stays.
        let mut store = TaskStore::open(&db_path).unwrap();
        let other = running_task(&mut store, &target, "w2");
        let other_stage = dir.path().join(".auto-get-other.part");
        fs::write(&other_stage, b"other-staged!!").unwrap();
        let other_intent = PublishIntent {
            stage_path: other_stage.clone(),
            total: 15,
            identity: crate::publish::file_identity(&other_stage).unwrap(),
        };
        store
            .record_publish_intent(&other.task_id, other.version, &other_intent)
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let failed = store.get_task_internal(&other.task_id).unwrap().unwrap();
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.error_code.as_deref(), Some("destination_exists"));
        assert_eq!(fs::read(&target).unwrap(), b"published-bytes");

        // Window 3: nothing of the stage is left and no destination exists.
        let mut store = TaskStore::open(&db_path).unwrap();
        let third = running_task(&mut store, &dir.path().join("third.bin"), "w3");
        let lost = PublishIntent {
            stage_path: dir.path().join(".auto-get-lost.part"),
            total: 15,
            identity: None,
        };
        store
            .record_publish_intent(&third.task_id, third.version, &lost)
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let requeued = store.get_task_internal(&third.task_id).unwrap().unwrap();
        assert_eq!(requeued.state, TaskState::Queued);
        assert_eq!(requeued.bytes_written, 0);
    }

    #[test]
    fn evidence_tasks_complete_only_with_proof() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("out.bin");
        fs::write(&target, b"foreign-file!!").unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();

        // Same length as the resource, but nothing proves it is the product.
        let plain = running_task(&mut store, &target, "e1");
        store
            .update_progress(&plain.task_id, plain.version, 0, Some(14))
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let failed = store.get_task_internal(&plain.task_id).unwrap().unwrap();
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.error_code.as_deref(), Some("destination_exists"));
        assert_eq!(fs::read(&target).unwrap(), b"foreign-file!!");

        // A matching expected checksum is itself proof of the file's content.
        let mut input = sample_input("r2", "http://127.0.0.1/range.bin");
        input.managed_target = target.to_string_lossy().into_owned();
        input.checksum = Some(ExpectedChecksum::parse("crc32", "00000000").unwrap());
        let (checked, _) = store.submit_task(input).unwrap();
        store
            .transition_state(
                &checked.task_id,
                checked.version,
                TaskState::Running,
                0,
                Some(14),
                None,
                None,
                None,
                None,
                Some("start"),
            )
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let still = store.get_task_internal(&checked.task_id).unwrap().unwrap();
        assert_eq!(
            still.state,
            TaskState::Failed,
            "checksum does not match the target"
        );

        let mut input = sample_input("r3", "http://127.0.0.1/range.bin");
        input.managed_target = target.to_string_lossy().into_owned();
        input.checksum = Some(
            ExpectedChecksum::parse(
                "sha256",
                &format!("{:x}", Sha256::digest(b"foreign-file!!")),
            )
            .unwrap(),
        );
        let (proven, _) = store.submit_task(input).unwrap();
        let proven = store
            .transition_state(
                &proven.task_id,
                proven.version,
                TaskState::Running,
                0,
                Some(14),
                None,
                None,
                None,
                None,
                Some("start"),
            )
            .unwrap();
        assert_eq!(store.recover_on_startup().unwrap(), 1);
        let done = store.get_task_internal(&proven.task_id).unwrap().unwrap();
        assert_eq!(done.state, TaskState::Completed);
        assert_eq!(done.bytes_written, 14);
        assert_eq!(
            done.checksum.as_ref().map(|c| c.value.as_str()),
            Some(done_checksum().as_str())
        );
    }

    fn done_checksum() -> String {
        format!("{:x}", Sha256::digest(b"foreign-file!!"))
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
            checksum: None,
            torrent: None,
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

    fn handoff_input(url: &str, target: &str) -> HandoffInput {
        HandoffInput {
            source_app_id: "autoscape".to_owned(),
            request_fingerprint: format!("{url}|{target}"),
            source_ref: url.to_owned(),
            origin_key: "https://example.invalid".to_owned(),
            managed_target: target.to_owned(),
            checksum_algo: None,
            checksum_value: None,
        }
    }

    #[test]
    fn handoff_confirm_is_transactional_idempotent_and_principal_scoped() {
        let dir = tempdir().unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.db")).unwrap();
        let input = handoff_input("https://example.invalid/a.bin", "C:/tmp/a.bin");

        // Prepare alone never creates a task.
        let (record, created) = store
            .prepare_handoff("auto-scape", "h1", "fp", Some(42), input.clone())
            .unwrap();
        assert!(created);
        assert_eq!(record.state, HandoffState::Prepared);
        assert_eq!(record.known_size, Some(42));
        assert!(store.list_tasks("auto-scape", None, 0, 10).unwrap().0.is_empty());

        // Same key, same parameters replays; different parameters conflict.
        let (replay, created) = store
            .prepare_handoff("auto-scape", "h1", "fp", Some(42), input.clone())
            .unwrap();
        assert!(!created);
        assert_eq!(replay.state, HandoffState::Prepared);
        assert!(matches!(
            store.prepare_handoff("auto-scape", "h1", "other", None, input.clone()),
            Err(StoreError::IdempotencyConflict)
        ));

        // Confirm creates exactly one task, tied back to the intent.
        let (record, task) = store.confirm_handoff("auto-scape", "h1").unwrap();
        assert_eq!(record.state, HandoffState::Confirmed);
        let task = task.unwrap();
        assert_eq!(record.task_id.as_deref(), Some(task.task_id.as_str()));
        assert_eq!(task.owner_principal, "auto-scape");
        assert_eq!(task.source_app_id, "autoscape");
        assert_eq!(task.request_id, "handoff:h1");
        assert_eq!(task.state, TaskState::Queued);
        assert_eq!(store.list_tasks("auto-scape", None, 0, 10).unwrap().0.len(), 1);
        let (replay, replay_task) = store.confirm_handoff("auto-scape", "h1").unwrap();
        assert_eq!(replay.task_id.as_deref(), Some(task.task_id.as_str()));
        assert_eq!(replay_task.unwrap().task_id, task.task_id);
        assert_eq!(store.list_tasks("auto-scape", None, 0, 10).unwrap().0.len(), 1);
        assert!(matches!(
            store.abandon_handoff("auto-scape", "h1", "caller"),
            Err(StoreError::HandoffConfirmed)
        ));

        // Another principal cannot see or take over the intent.
        assert!(store.get_handoff("other", "h1").unwrap().is_none());
        assert!(matches!(
            store.confirm_handoff("other", "h1"),
            Err(StoreError::NotFound)
        ));

        // Abandoned intents refuse a late confirm and never create a task.
        store
            .prepare_handoff("auto-scape", "h2", "fp", None, input)
            .unwrap();
        let closed = store.abandon_handoff("auto-scape", "h2", "caller").unwrap();
        assert_eq!(closed.state, HandoffState::Abandoned);
        assert_eq!(closed.abandon_reason.as_deref(), Some("caller"));
        assert!(matches!(
            store.confirm_handoff("auto-scape", "h2"),
            Err(StoreError::HandoffClosed(reason)) if reason == "caller"
        ));
        assert_eq!(store.list_tasks("auto-scape", None, 0, 10).unwrap().0.len(), 1);
    }

    #[test]
    fn handoff_table_is_created_for_databases_from_earlier_plans() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("old.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE tasks (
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
                );",
            )
            .unwrap();
        }
        let mut store = TaskStore::open(&db).unwrap();
        let (record, _) = store
            .prepare_handoff("auto-scape", "h1", "fp", None, handoff_input("https://e.invalid/b.bin", "C:/tmp/b.bin"))
            .unwrap();
        assert_eq!(record.state, HandoffState::Prepared);
        // Reopening keeps the intent.
        drop(store);
        let store = TaskStore::open(&db).unwrap();
        assert_eq!(
            store.get_handoff("auto-scape", "h1").unwrap().unwrap().state,
            HandoffState::Prepared
        );
    }
}
