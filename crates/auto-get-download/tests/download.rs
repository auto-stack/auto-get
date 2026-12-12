use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use auto_get_download::publish::ExpectedChecksum;
use auto_get_download::{download_file, DownloadEvent, DownloadMode, DownloadRequest, Source};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const SMALL: &[u8] = b"a verified release";
const TAG: &str = "\"artifact-v1\"";

#[derive(Default)]
struct Requests {
    chunks: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    proxy_requests: AtomicUsize,
}

async fn serve(socket: TcpStream, body: Arc<Vec<u8>>, requests: Arc<Requests>) -> io::Result<()> {
    let mut socket = BufReader::new(socket);
    let mut request = String::new();
    socket.read_line(&mut request).await?;
    let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
    if path.starts_with("http://") {
        requests.proxy_requests.fetch_add(1, Ordering::Relaxed);
    }
    let mut range = None;
    loop {
        let mut header = String::new();
        if socket.read_line(&mut header).await? == 0 || header == "\r\n" {
            break;
        }
        if let Some(value) = header.strip_prefix("range: bytes=") {
            range = value.trim().split_once('-').and_then(|(start, end)| {
                Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?))
            });
        }
    }
    let socket = socket.get_mut();
    if path == "/release" {
        return socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /asset\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    }
    if let Some((start, end)) = range.filter(|_| matches!(path.as_str(), "/asset" | "/flaky")) {
        let probe = (start, end) == (0, 0);
        if path == "/flaky" && !probe {
            return socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
        if !probe {
            requests.chunks.fetch_add(1, Ordering::Relaxed);
            let active = requests.active.fetch_add(1, Ordering::Relaxed) + 1;
            requests.peak.fetch_max(active, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nETag: {TAG}\r\nConnection: close\r\n\r\n",
            end - start + 1, body.len(),
        );
        let result = async {
            socket.write_all(header.as_bytes()).await?;
            socket.write_all(&body[start..=end]).await
        }
        .await;
        if !probe {
            requests.active.fetch_sub(1, Ordering::Relaxed);
        }
        return result;
    }
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).await?;
    socket.write_all(&body).await
}

async fn fixture(body: Arc<Vec<u8>>) -> (String, Arc<Requests>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Requests::default());
    let observed = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let body = body.clone();
            let requests = observed.clone();
            tokio::spawn(async move {
                let _ = serve(socket, body, requests).await;
            });
        }
    });
    (url, requests, server)
}

fn client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
}

fn checksum(body: &[u8]) -> ExpectedChecksum {
    ExpectedChecksum::parse("sha256", &format!("{:x}", Sha256::digest(body))).unwrap()
}

#[tokio::test]
async fn redirected_release_uses_concurrent_ranges_and_plain_server_falls_back() {
    let body = Arc::new(
        (0..16 * 1024 * 1024)
            .map(|n| (n % 239) as u8)
            .collect::<Vec<_>>(),
    );
    let (base, requests, server) = fixture(body.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let client = client().build().unwrap();
    let checksum = checksum(&body);
    for (route, expected) in [
        ("release", DownloadMode::Parallel { parts: 4 }),
        ("plain", DownloadMode::Single),
    ] {
        let source = Source::parse(&format!("{base}/{route}")).unwrap();
        let destination = directory.path().join(route);
        let request = DownloadRequest {
            source: &source,
            destination: &destination,
            bytes: body.len() as u64,
            checksum: &checksum,
        };
        let mut events = Vec::new();
        let actual = download_file(&client, request, |event| events.push(event))
            .await
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(std::fs::read(destination).unwrap(), *body);
        assert_eq!(events.first(), Some(&DownloadEvent::Downloading(0)));
        assert_eq!(events.last(), Some(&DownloadEvent::Verifying));
        assert!(events.contains(&DownloadEvent::Downloading(body.len() as u64)));
    }
    assert_eq!(requests.chunks.load(Ordering::Relaxed), 4);
    assert!((2..=4).contains(&requests.peak.load(Ordering::Relaxed)));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    server.abort();
}

#[tokio::test]
async fn an_unverified_or_conflicting_download_is_never_published() {
    let (base, _, server) = fixture(Arc::new(SMALL.to_vec())).await;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("download.zip");
    let correct = checksum(SMALL);
    let incorrect = checksum(b"other bytes");
    let client = client().build().unwrap();
    let plain = Source::parse(&format!("{base}/plain")).unwrap();
    for (bytes, checksum, code) in [
        (SMALL.len() as u64, &incorrect, "checksum_mismatch"),
        (SMALL.len() as u64 - 1, &correct, "length_mismatch"),
        (SMALL.len() as u64 + 1, &correct, "length_mismatch"),
    ] {
        let request = DownloadRequest {
            source: &plain,
            destination: &destination,
            bytes,
            checksum,
        };
        let error = download_file(&client, request, |_| {}).await.unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
    let redirect = Source::parse(&format!("{base}/release")).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            attempt.error("redirect denied")
        }))
        .build()
        .unwrap();
    let request = DownloadRequest {
        source: &redirect,
        destination: &destination,
        bytes: SMALL.len() as u64,
        checksum: &correct,
    };
    assert_eq!(
        download_file(&client, request, |_| {})
            .await
            .unwrap_err()
            .code,
        "transport"
    );
    assert!(!destination.exists());
    std::fs::write(&destination, b"foreign file").unwrap();
    let request = DownloadRequest {
        source: &plain,
        destination: &destination,
        bytes: SMALL.len() as u64,
        checksum: &correct,
    };
    assert_eq!(
        download_file(&client, request, |_| {})
            .await
            .unwrap_err()
            .code,
        "destination_exists"
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"foreign file");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    server.abort();
}

#[tokio::test]
async fn exhausted_range_retries_fall_back_to_the_verified_full_file() {
    let body = Arc::new(vec![7; 16 * 1024 * 1024]);
    let (base, _, server) = fixture(body.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let source = Source::parse(&format!("{base}/flaky")).unwrap();
    let destination = directory.path().join("release.zip");
    let checksum = checksum(&body);
    let request = DownloadRequest {
        source: &source,
        destination: &destination,
        bytes: body.len() as u64,
        checksum: &checksum,
    };
    let client = client().build().unwrap();
    let actual = download_file(&client, request, |_| {}).await.unwrap();
    assert_eq!(actual, DownloadMode::Single);
    assert_eq!(std::fs::read(destination).unwrap(), *body);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    server.abort();
}

#[tokio::test]
async fn embedded_transfer_preserves_the_callers_proxy_and_bypass() {
    let (proxy_url, observed, proxy) = fixture(Arc::new(SMALL.to_vec())).await;
    let (direct_url, _, direct) = fixture(Arc::new(b"direct origin".to_vec())).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .proxy(
            reqwest::Proxy::all(&proxy_url)
                .unwrap()
                .no_proxy(reqwest::NoProxy::from_string("127.0.0.1")),
        )
        .build()
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    for (url, body, name) in [
        (
            "http://example.invalid/artifact".to_owned(),
            SMALL,
            "proxied",
        ),
        (
            format!("{direct_url}/artifact"),
            b"direct origin".as_slice(),
            "direct",
        ),
    ] {
        let source = Source::parse(&url).unwrap();
        let destination = directory.path().join(name);
        let checksum = checksum(body);
        let request = DownloadRequest {
            source: &source,
            destination: &destination,
            bytes: body.len() as u64,
            checksum: &checksum,
        };
        let mode = download_file(&client, request, |_| {}).await.unwrap();
        assert_eq!(mode, DownloadMode::Single);
        assert_eq!(std::fs::read(destination).unwrap(), body);
    }
    assert_eq!(observed.proxy_requests.load(Ordering::Relaxed), 1);
    proxy.abort();
    direct.abort();
}
