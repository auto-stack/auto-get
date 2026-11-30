use download_core::hosting::{self, HostedConfig};
use download_core::http_api::serve;
use download_core::policy::PolicyLoader;
use download_core::service::DownloadService;
use download_core::store::{InstanceLock, TaskStore};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::net::TcpListener;

struct Config {
    data_dir: PathBuf,
    policy_path: PathBuf,
    bind: String,
    max_global: usize,
    max_per_origin: usize,
    port_file: Option<PathBuf>,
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
    })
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

    let service = match DownloadService::new(
        store,
        PolicyLoader::new(cfg.policy_path),
        cfg.max_global,
        cfg.max_per_origin,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("downloads-service: init failed: {e:?}");
            return ExitCode::FAILURE;
        }
    };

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
