use download_core::bt_service::BtLimits;
use download_core::hosting::{self, HostedConfig};
use download_core::http_api::serve;
use download_core::policy::PolicyLoader;
use download_core::segments::TransferLimits;
use download_core::service::DownloadService;
use download_core::store::{InstanceLock, TaskStore};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::net::TcpListener;

struct Config {
    data_dir: PathBuf,
    policy_path: PathBuf,
    bind: String,
    max_global: usize,
    max_per_origin: usize,
    port_file: Option<PathBuf>,
    limits: TransferLimits,
    /// Test-only override; production keeps the service default.
    handoff_ttl_ms: Option<i64>,
    bt: BtLimits,
    hls: Option<download_core::hls_service::Config>,
}

impl Config {
    /// A hosted instance takes the scheduler defaults and reports its port
    /// only through the listener: the host already knows it.
    fn from_hosted(hosted: HostedConfig) -> Self {
        Self {
            data_dir: hosted.data_dir,
            policy_path: hosted.policy_path,
            bind: hosted.bind,
            max_global: 4,
            max_per_origin: 2,
            port_file: None,
            limits: TransferLimits::default(),
            handoff_ttl_ms: None,
            bt: hosted_bt_limits(),
            hls: hls_config(None, false),
        }
    }
}

fn parse_args(args: &[String]) -> Result<Config, String> {
    let mut data_dir = None;
    let mut policy_path = None;
    let mut bind = "127.0.0.1:0".to_owned();
    let mut max_global = 4usize;
    let mut max_per_origin = 2usize;
    let mut port_file = None;
    let mut limits = TransferLimits::default();
    let mut handoff_ttl_ms = None;
    let mut bt = BtLimits::default();
    let mut hls_dir = None;
    let mut hls_fixture_loopback = false;

    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--data-dir" => {
                data_dir = Some(PathBuf::from(
                    args.next().ok_or("--data-dir requires a path")?,
                ));
            }
            "--policy" => {
                policy_path = Some(PathBuf::from(
                    args.next().ok_or("--policy requires a path")?,
                ));
            }
            "--bind" => {
                bind = args.next().ok_or("--bind requires addr:port")?.to_owned();
            }
            "--max-global" => {
                let raw = args.next().ok_or("--max-global requires a number")?;
                max_global = raw.parse().map_err(|_| "invalid --max-global")?;
            }
            "--max-per-origin" => {
                let raw = args.next().ok_or("--max-per-origin requires a number")?;
                max_per_origin = raw.parse().map_err(|_| "invalid --max-per-origin")?;
            }
            "--port-file" => {
                port_file = Some(PathBuf::from(
                    args.next().ok_or("--port-file requires a path")?,
                ));
            }
            "--segment-threshold" => {
                let raw = args
                    .next()
                    .ok_or("--segment-threshold requires a number of bytes")?;
                limits.segment_threshold =
                    raw.parse().map_err(|_| "invalid --segment-threshold")?;
            }
            "--max-segments" => {
                let raw = args.next().ok_or("--max-segments requires a number")?;
                limits.max_segments = raw.parse().map_err(|_| "invalid --max-segments")?;
            }
            "--max-requests-global" => {
                let raw = args
                    .next()
                    .ok_or("--max-requests-global requires a number")?;
                limits.max_requests_global =
                    raw.parse().map_err(|_| "invalid --max-requests-global")?;
            }
            "--max-requests-origin" => {
                let raw = args
                    .next()
                    .ok_or("--max-requests-origin requires a number")?;
                limits.max_requests_origin =
                    raw.parse().map_err(|_| "invalid --max-requests-origin")?;
            }
            "--bt-engine" => {
                bt.engine = Some(PathBuf::from(
                    args.next().ok_or("--bt-engine requires a path")?,
                ));
            }
            "--bt-max-peers" => {
                let raw = args.next().ok_or("--bt-max-peers requires a number")?;
                bt.max_peers = raw.parse().map_err(|_| "invalid --bt-max-peers")?;
            }
            "--bt-seed-time" => {
                let raw = args.next().ok_or("--bt-seed-time requires seconds")?;
                bt.seed_time = raw.parse().map_err(|_| "invalid --bt-seed-time")?;
            }
            "--bt-stop-timeout" => {
                let raw = args.next().ok_or("--bt-stop-timeout requires seconds")?;
                bt.stop_timeout = raw.parse().map_err(|_| "invalid --bt-stop-timeout")?;
            }
            "--hls-tools-dir" => {
                hls_dir = Some(PathBuf::from(args.next().ok_or("--hls-tools-dir requires a path")?));
            }
            "--hls-fixture-loopback" => hls_fixture_loopback = true,
            "--handoff-ttl-ms" => {
                let raw = args
                    .next()
                    .ok_or("--handoff-ttl-ms requires a number of milliseconds")?;
                handoff_ttl_ms = Some(raw.parse().map_err(|_| "invalid --handoff-ttl-ms")?);
            }
            other => return Err(format!("unexpected argument: {other}")),
        }
    }

    Ok(Config {
        data_dir: data_dir.ok_or("--data-dir is required")?,
        policy_path: policy_path.ok_or("--policy is required")?,
        bind,
        max_global,
        max_per_origin,
        port_file,
        limits,
        handoff_ttl_ms,
        bt,
        hls: hls_config(hls_dir, hls_fixture_loopback),
    })
}

fn hls_config(directory: Option<PathBuf>, fixture_loopback: bool) -> Option<download_core::hls_service::Config> {
    let directory = directory
        .or_else(|| env::var_os("DOWNLOADS_HLS_TOOLS").filter(|path| !path.is_empty()).map(PathBuf::from))
        .or_else(|| env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("engine").join("hls"))))?;
    download_core::hls_service::Config::from_directory(&directory, fixture_loopback)
}

/// The hosted launcher points at the engine it shipped, when it did.
fn hosted_bt_limits() -> BtLimits {
    let mut limits = BtLimits::default();
    if let Ok(path) = env::var("DOWNLOADS_BT_ENGINE") {
        if !path.trim().is_empty() {
            limits.engine = Some(PathBuf::from(path));
        }
    }
    limits
}

/// Hosted mode when the environment opts in; otherwise the standalone CLI.
/// Both rejection families exit 2 before any lock, database or listener.
fn resolve_config(args: &[String]) -> Result<Config, String> {
    let lookup = |key: &str| env::var(key).ok();
    if hosting::hosted_requested(&lookup) {
        let hosted = hosting::parse_hosted(args, &lookup)
            .map_err(|e| format!("hosted config rejected: {e}"))?;
        return Ok(Config::from_hosted(hosted));
    }
    parse_args(args)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cfg = match resolve_config(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("downloads-service: {e}");
            return ExitCode::from(2);
        }
    };

    let _lock = match InstanceLock::acquire(&cfg.data_dir) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("downloads-service: instance lock failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let store = match TaskStore::open(&cfg.data_dir.join("tasks.db")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("downloads-service: db open failed: {e:?}");
            return ExitCode::FAILURE;
        }
    };

    let service = match DownloadService::with_limits(
        store,
        PolicyLoader::new(cfg.policy_path),
        cfg.max_global,
        cfg.max_per_origin,
        cfg.limits,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("downloads-service: init failed: {e:?}");
            return ExitCode::FAILURE;
        }
    };

    let mut service = service;
    if let Some(ttl_ms) = cfg.handoff_ttl_ms {
        if let Some(inner) = Arc::get_mut(&mut service) {
            inner.set_handoff_ttl_ms(ttl_ms);
        }
    }
    if let Some(inner) = Arc::get_mut(&mut service) {
        inner.set_bt_limits(cfg.bt.clone());
        inner.set_hls_config(cfg.hls);
    }

    let listener = match TcpListener::bind(&cfg.bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("downloads-service: bind failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let local_addr = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("downloads-service: local_addr failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(ref port_file) = cfg.port_file {
        if let Err(e) = fs::write(port_file, local_addr.port().to_string()) {
            eprintln!("downloads-service: write port-file failed: {e}");
            return ExitCode::FAILURE;
        }
    }

    service.schedule_pending();
    println!("LISTENING {local_addr}");
    let _ = io::stdout().flush();

    if let Err(e) = serve(listener, service).await {
        eprintln!("downloads-service: serve failed: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
