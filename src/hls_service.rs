use crate::engine::{is_strong_etag, Checkpoint, EngineOutcome, TransferControl};
use crate::hls::{self, Choice, Error, Graph, Track};
use crate::hls_net;
use crate::policy::{validate_target_in_scopes, AuthorizedCaller};
use crate::publish::{available_bytes, publish_staged, PublishOutcome};
use crate::segments::{remove_staging, staging_root};
use crate::service::{record_intent, DownloadService, ServiceError};
use crate::store::{NewTaskInput, TaskRecord, TaskState, TaskStore};
use futures::{stream, StreamExt, TryStreamExt};
use reqwest::{header::ETAG, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const IO: Error = Error("hls_staging_io", "Could not read or write HLS staging");
const STORE: Error = Error("hls_storage", "Could not access HLS task metadata");
const CHANGED: Error = Error(
    "hls_source_changed",
    "The selected HLS playlist changed. Inspect it again",
);
const NO_TOOLS: Error = Error(
    "hls_engine_unavailable",
    "The HLS media tools are unavailable",
);
const PARALLEL: usize = 4;

#[derive(Clone)]
pub struct Config {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub fixture_loopback: bool,
}

impl Config {
    pub fn from_directory(directory: &Path, fixture_loopback: bool) -> Option<Self> {
        let executable = |name: &str| {
            let path = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            fs::canonicalize(path).ok().filter(|p| p.is_file())
        };
        Some(Self {
            ffmpeg: executable("ffmpeg")?,
            ffprobe: executable("ffprobe")?,
            fixture_loopback,
        })
    }
}

#[derive(Serialize)]
pub struct Preview {
    pub request_id: String,
    pub revision: String,
    pub choices: Vec<Choice>,
}

#[derive(Deserialize)]
pub struct Confirm {
    pub request_id: String,
    pub url: String,
    pub target: PathBuf,
    pub revision: String,
    pub selection: usize,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    video: String,
    audio: Option<String>,
    label: String,
    dimensions: Option<(u32, u32)>,
    graph: Graph,
}

#[derive(Serialize)]
pub struct Progress {
    pub completed_parts: usize,
    pub total_parts: usize,
    pub label: String,
}

#[derive(Serialize, Deserialize)]
struct PartProof {
    size: u64,
    sha256: String,
    resource: String,
    etag: Option<String>,
}

struct Part<'a> {
    uri: &'a str,
    name: String,
}

fn parts(graph: &Graph) -> Vec<Part<'_>> {
    let mut result = Vec::new();
    for track in std::iter::once(&graph.video).chain(graph.audio.iter()) {
        if let Some(init) = &track.init {
            result.push(Part {
                uri: init,
                name: crate::hls_mux::part_name(result.len(), true, true),
            });
        }
        for segment in &track.segments {
            result.push(Part {
                uri: &segment.uri,
                name: crate::hls_mux::part_name(result.len(), false, track.init.is_some()),
            });
        }
    }
    result
}

pub fn output_stage(target: &Path, id: &str) -> PathBuf {
    staging_root(target, id).join("output.mp4")
}

fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// The leaf may be absent. Every existing ancestor must be a real directory.
pub fn safe_staging(path: &Path, directory: bool) -> Result<(), Error> {
    for (idx, item) in path.ancestors().enumerate() {
        if item.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(item) {
            Ok(meta)
                if !reparse(&meta)
                    && (if idx == 0 && !directory {
                        meta.is_file()
                    } else {
                        meta.is_dir()
                    }) => {}
            Err(error) if idx == 0 && error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(IO),
        }
    }
    Ok(())
}

pub fn cleanup(store: &TaskStore, task: &TaskRecord) {
    let root = staging_root(Path::new(&task.managed_target), &task.task_id);
    if safe_staging(&root, true).is_ok() {
        remove_staging(&root);
    }
    let _ = store.clear_hls_parts(&task.task_id);
}

fn hash(fields: &[&str]) -> String {
    let mut digest = Sha256::new();
    for field in fields {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field);
    }
    format!("{:x}", digest.finalize())
}

fn safe_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            name.len() <= 240
                && !name.starts_with('.')
                && name.to_ascii_lowercase().ends_with(".mp4")
                && !crate::is_windows_device_name(name)
                && name.chars().all(|c| {
                    !c.is_control()
                        && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                })
        })
}

impl DownloadService {
    pub fn set_hls_config(&mut self, config: Option<Config>) {
        self.hls = config;
    }

    pub fn hls_available(&self) -> bool {
        self.hls
            .as_ref()
            .is_some_and(|cfg| cfg.ffmpeg.is_file() && cfg.ffprobe.is_file())
    }

    pub async fn preview_hls(
        &self,
        caller: &AuthorizedCaller,
        input: &str,
    ) -> Result<Preview, ServiceError> {
        let root = hls::url(input)?;
        let config = self
            .hls
            .as_ref()
            .filter(|_| self.hls_available())
            .ok_or(NO_TOOLS)?;
        let (base, text) =
            hls_net::manifest(root.clone(), &self.budget, config.fixture_loopback).await?;
        Ok(Preview {
            request_id: crate::store::random_id("hls_"),
            revision: hash(&[&caller.principal, root.as_str(), base.as_str(), &text]),
            choices: hls::choices(&text, &base)?,
        })
    }

    async fn hls_track(&self, url: &str, loopback: bool) -> Result<Track, Error> {
        let (base, text) = hls_net::manifest(hls::url(url)?, &self.budget, loopback).await?;
        hls::track(&text, &base)
    }

    async fn hls_graph(
        &self,
        video: &str,
        audio: Option<&str>,
        loopback: bool,
    ) -> Result<Graph, Error> {
        let audio = async {
            if let Some(url) = audio {
                self.hls_track(url, loopback).await.map(Some)
            } else {
                Ok(None)
            }
        };
        let (video, audio) = tokio::try_join!(self.hls_track(video, loopback), audio)?;
        if parts(&Graph {
            video: video.clone(),
            audio: audio.clone(),
        })
        .len()
            > 4096
        {
            return Err(Error::limit());
        }
        Ok(Graph { video, audio })
    }

    pub async fn confirm_hls(
        self: &Arc<Self>,
        caller: &AuthorizedCaller,
        input: Confirm,
    ) -> Result<(TaskRecord, bool), ServiceError> {
        if input.request_id.is_empty()
            || input.request_id.len() > 128
            || !safe_filename(&input.target)
        {
            return Err(ServiceError::InvalidRequest(
                "request_id and a valid .mp4 target are required".into(),
            ));
        }
        let mut source = hls::url(&input.url)?;
        let destination = validate_target_in_scopes(caller, &input.target)?;
        let target = destination.to_string_lossy();
        safe_staging(&destination, false)?;
        let fingerprint = hash(&[
            hls::PROTOCOL,
            source.as_str(),
            &input.revision,
            &input.selection.to_string(),
            &target,
        ]);
        if let Some(task) = self
            .store_lock()
            .find_by_request(&caller.principal, &input.request_id)?
        {
            if task.request_fingerprint != fingerprint {
                return Err(ServiceError::Conflict(
                    "request_id already used with different parameters".into(),
                ));
            }
            return Ok((task, false));
        }

        let preview = self.preview_hls(caller, &input.url).await?;
        if preview.revision != input.revision {
            return Err(CHANGED.into());
        }
        let choice = preview
            .choices
            .into_iter()
            .find(|choice| choice.id == input.selection)
            .ok_or_else(|| ServiceError::InvalidRequest("unknown HLS selection".into()))?;
        let config = self.hls.as_ref().ok_or(NO_TOOLS)?;
        let video = choice.video.to_string();
        let audio = choice.audio.map(|url| url.to_string());
        let graph = self
            .hls_graph(&video, audio.as_deref(), config.fixture_loopback)
            .await?;
        let plan = Plan {
            video,
            audio,
            label: choice.label,
            dimensions: choice.width.zip(choice.height),
            graph,
        };
        let encoded = serde_json::to_string(&plan).map_err(|_| STORE)?;
        source.set_query(None);
        let input = NewTaskInput {
            owner_principal: caller.principal.clone(),
            source_app_id: caller.source_app_id.clone(),
            request_id: input.request_id,
            request_fingerprint: fingerprint,
            source_type: "hls".into(),
            origin_key: source.origin().ascii_serialization(),
            source_ref: source.to_string(),
            managed_target: target.into_owned(),
            checksum: None,
            torrent: None,
        };
        let result = self.store_lock().submit_with_hls(input, Some(&encoded))?;
        self.schedule_pending();
        Ok(result)
    }

    pub fn hls_progress(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<Progress, ServiceError> {
        let task = self.get(caller, task_id)?;
        if task.source_type != "hls" {
            return Err(ServiceError::NotFound);
        }
        let store = self.store_lock();
        let plan: Plan = serde_json::from_str(&store.hls_plan(task_id)?).map_err(|_| STORE)?;
        let total_parts = parts(&plan.graph).len();
        let completed_parts = if task.state == TaskState::Completed {
            total_parts
        } else {
            store.hls_parts(task_id)?.len()
        };
        Ok(Progress {
            completed_parts,
            total_parts,
            label: plan.label,
        })
    }

    pub async fn reveal_hls(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
    ) -> Result<String, ServiceError> {
        self.reveal_download(caller, task_id, true).await
    }

    pub(crate) async fn reveal_download(
        &self,
        caller: &AuthorizedCaller,
        task_id: &str,
        hls_only: bool,
    ) -> Result<String, ServiceError> {
        let task = self.get(caller, task_id)?;
        let is_hls = task.source_type == "hls";
        if hls_only && !is_hls {
            return Err(ServiceError::NotFound);
        }
        if task.state != TaskState::Completed {
            return Err(ServiceError::Conflict(
                if is_hls {
                    "The MP4 has not been published"
                } else {
                    "The download has not been published"
                }
                .into(),
            ));
        }
        let path = task.managed_target.clone();
        let error = if is_hls {
            Error("hls_reveal", "Could not select the MP4 in Explorer")
        } else {
            Error("reveal", "Could not select the download in Explorer")
        };
        tokio::task::spawn_blocking(move || reveal_in_explorer(Path::new(&path)))
            .await
            .map_err(|_| error.clone())?
            .map_err(|_| error)?;
        Ok(task.managed_target)
    }

    pub(crate) async fn run_hls(
        &self,
        task: &mut TaskRecord,
        control: &TransferControl,
    ) -> EngineOutcome {
        let result = self.execute_hls(task, control).await;
        match result {
            Ok(total) => EngineOutcome::Completed {
                bytes_written: total,
                total_bytes: Some(total),
            },
            Err(_) if control.is_canceled() => EngineOutcome::Canceled,
            Err(_) if control.is_paused() => EngineOutcome::Paused(Checkpoint {
                part_path: staging_root(Path::new(&task.managed_target), &task.task_id),
                bytes_written: self
                    .store_lock()
                    .get_task_internal(&task.task_id)
                    .ok()
                    .flatten()
                    .map_or(0, |task| task.bytes_written),
                total_bytes: None,
                etag: None,
            }),
            Err(Error(code, message)) => EngineOutcome::Failed {
                code,
                message: message.into(),
            },
        }
    }

    async fn execute_hls(
        &self,
        task: &mut TaskRecord,
        control: &TransferControl,
    ) -> Result<u64, Error> {
        let config = self
            .hls
            .as_ref()
            .filter(|_| self.hls_available())
            .ok_or(NO_TOOLS)?;
        let target = PathBuf::from(&task.managed_target);
        let root = staging_root(&target, &task.task_id);
        safe_staging(&root, true)?;
        safe_staging(&target, false)?;
        if target.exists() {
            return Err(Error("destination_exists", "Destination exists"));
        }
        if !root.exists() {
            fs::create_dir(&root).map_err(|_| IO)?;
        }
        let stored = self
            .store_lock()
            .hls_plan(&task.task_id)
            .map_err(|_| STORE)?;
        let plan: Plan = serde_json::from_str(&stored).map_err(|_| STORE)?;
        let interrupted = Error("hls_interrupted", "HLS task was interrupted");
        let transfer = async {
            if self
                .hls_graph(&plan.video, plan.audio.as_deref(), config.fixture_loopback)
                .await?
                != plan.graph
            {
                cleanup(&self.store_lock(), task);
                self.hls_bytes(task, 0)?;
                return Err(CHANGED);
            }
            let bytes = self.transfer_hls(task, &plan.graph, &root, config).await?;
            if self
                .hls_graph(&plan.video, plan.audio.as_deref(), config.fixture_loopback)
                .await?
                != plan.graph
            {
                cleanup(&self.store_lock(), task);
                self.hls_bytes(task, 0)?;
                return Err(CHANGED);
            }
            Ok(bytes)
        };
        let bytes = tokio::select! {
            biased;
            _ = control.wait_paused_or_canceled() => return Err(interrupted.clone()),
            result = tokio::time::timeout(Duration::from_secs(30 * 60), transfer) =>
                result.map_err(|_| Error("hls_timeout", "HLS transfer exceeded its time budget"))??,
        };
        if available_bytes(&root).is_some_and(|free| free < bytes + 16 * 1024 * 1024) {
            return Err(Error(
                "insufficient_space",
                "Not enough space to package HLS",
            ));
        }
        {
            let mut store = self.store_lock();
            task.version = store
                .transition_state(
                    &task.task_id,
                    task.version,
                    TaskState::Verifying,
                    bytes,
                    Some(bytes),
                    None,
                    Some(&root.to_string_lossy()),
                    None,
                    None,
                    Some("verify"),
                )
                .map_err(|_| STORE)?
                .version;
        }
        let stage = output_stage(&target, &task.task_id);
        crate::hls_mux::package(config, &plan.graph, &root, &stage, plan.dimensions, control)
            .await?;
        safe_staging(&stage, false)?;
        safe_staging(&target, false)?;
        if control.is_paused() || control.is_canceled() {
            return Err(interrupted);
        }
        match publish_staged(&target, &stage, None, |intent| {
            record_intent(&self.store, &task.task_id, task.version, &intent)
        }) {
            PublishOutcome::Published { total } => Ok(total),
            PublishOutcome::DestinationExists => {
                Err(Error("destination_exists", "Destination exists"))
            }
            PublishOutcome::Failed((code, _)) => Err(Error(code, "MP4 could not be published")),
        }
    }

    async fn transfer_hls(
        &self,
        task: &mut TaskRecord,
        graph: &Graph,
        root: &Path,
        cfg: &Config,
    ) -> Result<u64, Error> {
        let parts = parts(graph);
        for entry in fs::read_dir(root).map_err(|_| IO)? {
            let entry = entry.map_err(|_| IO)?;
            if entry.file_name().to_string_lossy().starts_with("download-") {
                safe_staging(&entry.path(), false)?;
                fs::remove_file(entry.path()).map_err(|_| IO)?;
            }
        }
        let mut known = BTreeMap::new();
        for (index, raw) in self
            .store_lock()
            .hls_parts(&task.task_id)
            .map_err(|_| STORE)?
        {
            let proof: PartProof = serde_json::from_str(&raw).map_err(|_| STORE)?;
            if index >= parts.len() || proof.size > hls::PART_LIMIT {
                return Err(STORE);
            }
            known.insert(index, proof);
        }

        // Revalidate every old remote object before adding anything to this
        // generation. A changed/unknown object discards the entire generation.
        let mut validations = Vec::new();
        for (&idx, proof) in &known {
            let part = &parts[idx];
            validations.push(async move {
                let stable = if let Some(etag) = &proof.etag {
                    let reply = hls_net::fetch(
                        hls::url(part.uri)?,
                        Some((&proof.resource, etag)),
                        &self.budget,
                        cfg.fixture_loopback,
                    )
                    .await?;
                    reply.response.status() == StatusCode::NOT_MODIFIED
                        && reply
                            .response
                            .headers()
                            .get(ETAG)
                            .is_none_or(|v| v.as_bytes() == etag.as_bytes())
                } else {
                    false
                };
                Ok::<_, Error>(!stable)
            });
        }
        let stale = stream::iter(validations)
            .buffer_unordered(PARALLEL)
            .try_fold(false, |stale, item| async move { Ok(stale || item) })
            .await?;

        if stale {
            self.store_lock()
                .clear_hls_parts(&task.task_id)
                .map_err(|_| STORE)?;
            known.clear();
        }
        let mut verified = 0u64;
        let mut missing = Vec::new();
        for (idx, part) in parts.iter().enumerate() {
            let path = root.join(&part.name);
            safe_staging(&path, false)?;
            if let Some(proof) = known.get(&idx) {
                if matches_proof(&path, proof).await {
                    verified = verified.checked_add(proof.size).ok_or_else(Error::limit)?;
                    continue;
                }
                // A corrupt local file is downloaded anew with the revalidated
                // strong identity enforced before its checkpoint is replaced.
            }
            if path.exists() {
                fs::remove_file(&path).map_err(|_| IO)?;
            }
            missing.push((idx, part, known.get(&idx)));
        }
        self.hls_bytes(task, verified)?;
        let mut requests = Vec::new();
        for (idx, part, old) in missing {
            requests.push(async move {
                self.fetch_hls_part(part, root, cfg)
                    .await
                    .map(|fetched| (idx, part, old, fetched))
            });
        }
        let mut in_flight = stream::iter(requests).buffer_unordered(PARALLEL);
        while let Some((idx, part, old, (stage, proof))) = in_flight.try_next().await? {
            if old.is_some_and(|old| {
                old.resource != proof.resource
                    || old.etag != proof.etag
                    || old.sha256 != proof.sha256
            }) {
                drop(in_flight);
                cleanup(&self.store_lock(), task);
                self.hls_bytes(task, 0)?;
                return Err(CHANGED);
            }
            verified = verified
                .checked_add(proof.size)
                .filter(|n| *n <= hls::PAYLOAD_LIMIT)
                .ok_or_else(Error::limit)?;
            let path = root.join(&part.name);
            stage.persist_noclobber(path).map_err(|_| IO)?;
            let record = serde_json::to_string(&proof).map_err(|_| STORE)?;
            self.store_lock()
                .save_hls_part(&task.task_id, idx, &record)
                .map_err(|_| STORE)?;
            self.hls_bytes(task, verified)?;
        }
        Ok(verified)
    }

    fn hls_bytes(&self, task: &mut TaskRecord, bytes: u64) -> Result<(), Error> {
        task.version = self
            .store_lock()
            .update_progress(&task.task_id, task.version, bytes, None)
            .map_err(|_| STORE)?;
        Ok(())
    }

    async fn fetch_hls_part(
        &self,
        part: &Part<'_>,
        root: &Path,
        config: &Config,
    ) -> Result<(tempfile::TempPath, PartProof), Error> {
        for attempt in 0..=2 {
            match self.fetch_hls_part_once(part, root, config).await {
                Err(Error("hls_network", _)) if attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                }
                result => return result,
            }
        }
        unreachable!()
    }

    async fn fetch_hls_part_once(
        &self,
        part: &Part<'_>,
        root: &Path,
        cfg: &Config,
    ) -> Result<(tempfile::TempPath, PartProof), Error> {
        let mut reply = hls_net::fetch(
            hls::url(part.uri)?,
            None,
            &self.budget,
            cfg.fixture_loopback,
        )
        .await?;
        let declared = reply.response.content_length();
        if declared.is_some_and(|len| len > hls::PART_LIMIT) {
            return Err(Error::limit());
        }
        let etag = reply
            .response
            .headers()
            .get(ETAG)
            .and_then(|h| h.to_str().ok())
            .filter(|s| is_strong_etag(s))
            .map(str::to_owned);
        let resource = reply.response.url().to_string();
        let (file, path) = tempfile::Builder::new()
            .prefix("download-")
            .tempfile_in(root)
            .map_err(|_| IO)?
            .into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut digest = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = reply
            .response
            .chunk()
            .await
            .map_err(|_| hls_net::network_error())?
        {
            size += chunk.len() as u64;
            if size > hls::PART_LIMIT {
                return Err(Error::limit());
            }
            digest.update(&chunk);
            file.write_all(&chunk).await.map_err(|_| IO)?;
        }
        if size == 0 || declared.is_some_and(|len| len != size) {
            return Err(hls_net::network_error());
        }
        file.sync_all().await.map_err(|_| IO)?;
        drop(file);
        Ok((
            path,
            PartProof {
                size,
                sha256: format!("{:x}", digest.finalize()),
                resource,
                etag,
            },
        ))
    }
}

async fn matches_proof(path: &Path, proof: &PartProof) -> bool {
    let verify = async {
        let mut file = tokio::fs::File::open(path).await?;
        if file.metadata().await?.len() != proof.size {
            return Ok::<_, io::Error>(false);
        }
        let mut digest = Sha256::new();
        let mut bytes = [0; 32768];
        loop {
            let count = file.read(&mut bytes).await?;
            if count == 0 {
                break;
            }
            digest.update(&bytes[..count]);
        }
        Ok(format!("{:x}", digest.finalize()) == proof.sha256)
    };
    verify.await.unwrap_or(false)
}

#[cfg(windows)]
fn reveal_in_explorer(path: &Path) -> io::Result<()> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};

    safe_staging(path, false).map_err(|_| io::Error::other("unsafe download path"))?;
    if !path.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let absolute = path.to_string_lossy();
    let shell_path = if let Some(unc) = absolute.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        absolute
            .strip_prefix(r"\\?\")
            .unwrap_or(&absolute)
            .to_owned()
    };
    let utf16: Vec<_> = shell_path.encode_utf16().chain(Some(0)).collect();
    // SAFETY: this thread owns its COM initialization and frees the shell's
    // allocated item list before uninitializing COM.
    unsafe {
        let status = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if status < 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        let mut item = null_mut();
        let mut status = SHParseDisplayName(utf16.as_ptr(), null_mut(), &mut item, 0, null_mut());
        if status >= 0 {
            status = SHOpenFolderAndSelectItems(item, 0, null(), 0);
        }
        CoTaskMemFree(item.cast());
        CoUninitialize();
        if status < 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn reveal_in_explorer(_path: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
