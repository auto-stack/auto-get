use crate::engine::TransferControl;
use crate::hls::{Error, Graph, Track, PAYLOAD_LIMIT};
use crate::hls_service::{safe_staging, Config};
use serde::Deserialize;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const MUX: Error = Error(
    "hls_mux",
    "The local HLS fragments could not be packaged as MP4",
);
const VERIFY: Error = Error(
    "hls_verify",
    "The MP4 does not contain the expected tracks and timing",
);
const STOPPED: Error = Error("hls_interrupted", "Media processing was interrupted");

pub fn part_name(idx: usize, init: bool, fmp4: bool) -> String {
    let extension = if init {
        "mp4"
    } else if fmp4 {
        "m4s"
    } else {
        "ts"
    };
    format!("part-{idx}.{extension}")
}

fn playlist(track: &Track, idx: &mut usize) -> String {
    let target = track
        .segments
        .iter()
        .map(|segment| segment.duration.ceil() as u64)
        .max()
        .unwrap_or(1);
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    if track.init.is_some() {
        body.push_str(&format!(
            "#EXT-X-MAP:URI=\"{}\"\n",
            part_name(*idx, true, true)
        ));
        *idx += 1;
    }
    for segment in &track.segments {
        body.push_str(&format!(
            "#EXTINF:{:.9},\n{}\n",
            segment.duration,
            part_name(*idx, false, track.init.is_some())
        ));
        *idx += 1;
    }
    body.push_str("#EXT-X-ENDLIST\n");
    body
}

fn write_input(root: &Path, name: &str, bytes: &str) -> Result<(), Error> {
    use std::io::Write;
    let path = root.join(name);
    safe_staging(&path, false)?;
    if path.exists() {
        std::fs::remove_file(&path).map_err(|_| MUX)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| MUX)?;
    file.write_all(bytes.as_bytes()).map_err(|_| MUX)
}

async fn tool(
    program: &Path,
    root: &Path,
    args: &[&str],
    control: &TransferControl,
    error: Error,
) -> Result<Vec<u8>, Error> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn().map_err(|_| error.clone())?;
    #[cfg(windows)]
    let _job = job::KillWhenClosed::assign(&child).map_err(|_| error.clone())?;
    let mut stdout = child
        .stdout
        .take()
        .expect("media process requested a stdout pipe")
        .take(64 * 1024 + 1);
    let mut body = Vec::new();
    let wait = async { tokio::try_join!(child.wait(), stdout.read_to_end(&mut body)) };
    let result = tokio::select! {
        biased;
        _ = control.wait_paused_or_canceled() => {
            let _ = child.kill().await;
            return Err(STOPPED);
        }
        result = tokio::time::timeout(Duration::from_secs(180), wait) => result,
    };
    match result {
        Ok(Ok((status, _))) if status.success() && body.len() <= 64 * 1024 => Ok(body),
        _ => {
            let _ = child.kill().await;
            Err(error)
        }
    }
}

#[cfg(windows)]
mod job {
    use std::{io, mem, ptr};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct KillWhenClosed(HANDLE);

    // The non-inheritable handle is owned by this guard and can be closed on
    // whichever runtime thread drops the tool future.
    unsafe impl Send for KillWhenClosed {}

    impl KillWhenClosed {
        pub fn assign(child: &tokio::process::Child) -> io::Result<Self> {
            let process = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("missing child process"))?;
            // SAFETY: null arguments create a new unnamed, non-inheritable job.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let guard = Self(handle);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the job is alive and the buffer and size match the information class.
            let set = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    mem::size_of_val(&limits) as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both handles are valid and the child handle is borrowed.
            if unsafe { AssignProcessToJobObject(handle, process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(guard)
        }
    }

    impl Drop for KillWhenClosed {
        fn drop(&mut self) {
            // SAFETY: this guard uniquely owns the handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    format: Format,
}

#[derive(Deserialize)]
struct Stream {
    codec_name: String,
    codec_type: String,
    start_time: String,
    duration: String,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Deserialize)]
struct Format {
    duration: String,
}

fn seconds(raw: &str) -> Result<f64, Error> {
    raw.parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.0)
        .ok_or(VERIFY)
}

pub async fn package(
    config: &Config,
    graph: &Graph,
    root: &Path,
    stage: &Path,
    dimensions: Option<(u32, u32)>,
    control: &TransferControl,
) -> Result<(), Error> {
    let mut idx = 0;
    write_input(root, "video.m3u8", &playlist(&graph.video, &mut idx))?;
    if let Some(audio) = &graph.audio {
        write_input(root, "audio.m3u8", &playlist(audio, &mut idx))?;
    }
    safe_staging(stage, false)?;
    if stage.exists() {
        std::fs::remove_file(stage).map_err(|_| MUX)?;
    }
    let cap = (PAYLOAD_LIMIT + 128 * 1024 * 1024).to_string();
    // Every URI read by the HLS demuxer was generated above. Neither a
    // source playlist nor a source URL is passed to a media process.
    let mut args = vec![
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-n",
        "-protocol_whitelist",
        "file",
        "-f",
        "hls",
        "-i",
        "video.m3u8",
    ];
    if graph.audio.is_some() {
        args.extend([
            "-protocol_whitelist",
            "file",
            "-f",
            "hls",
            "-i",
            "audio.m3u8",
        ]);
    }
    args.extend([
        "-map",
        "0:v:0",
        "-map",
        if graph.audio.is_some() {
            "1:a:0"
        } else {
            "0:a:0"
        },
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-c",
        "copy",
        "-fs",
        &cap,
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        "output.mp4",
    ]);
    tool(&config.ffmpeg, root, &args, control, MUX).await?;
    let meta = std::fs::metadata(stage).map_err(|_| MUX)?;
    if meta.len() >= PAYLOAD_LIMIT + 128 * 1024 * 1024 {
        return Err(Error::limit());
    }
    let output = tool(
        &config.ffprobe,
        root,
        &[
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            "mov",
            "-show_entries",
            "stream=codec_name,codec_type,start_time,duration,width,height:format=duration",
            "-of",
            "json",
            "output.mp4",
        ],
        control,
        VERIFY,
    )
    .await?;
    let probe: Probe = serde_json::from_slice(&output).map_err(|_| VERIFY)?;
    let [video, audio] = probe.streams.as_slice() else {
        return Err(VERIFY);
    };
    if video.codec_type != "video"
        || video.codec_name != "h264"
        || audio.codec_type != "audio"
        || audio.codec_name != "aac"
    {
        return Err(Error::unsupported(
            "Only H.264 video and AAC audio are supported",
        ));
    }
    let actual = video.width.zip(video.height).ok_or(VERIFY)?;
    if actual.0 == 0
        || actual.0 > 4096
        || actual.1 == 0
        || actual.1 > 2160
        || dimensions.is_some_and(|expected| expected != actual)
    {
        return Err(VERIFY);
    }
    let start_difference = (seconds(&video.start_time)? - seconds(&audio.start_time)?).abs();
    let expected_video = graph.video.duration();
    let expected_audio = graph.audio.as_ref().map_or(expected_video, Track::duration);
    if start_difference > 0.25
        || (seconds(&video.duration)? - expected_video).abs() > 0.5
        || (seconds(&audio.duration)? - expected_audio).abs() > 0.5
        || (seconds(&probe.format.duration)? - expected_video.max(expected_audio)).abs() > 0.5
        || (expected_video - expected_audio).abs() > 0.5
    {
        return Err(VERIFY);
    }
    // Make the verified bytes durable before the service records a publish intent.
    std::fs::OpenOptions::new()
        .write(true)
        .open(stage)
        .and_then(|f| f.sync_all())
        .map_err(|_| MUX)?;
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn paused_tool_is_reaped_before_returning() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        let system = std::env::var_os("SystemRoot").expect("Windows system root");
        let program =
            std::path::PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let root = tempfile::tempdir().unwrap();
        let control = TransferControl::new();
        let args = [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$PID | Set-Content tool.pid -Encoding Ascii; Start-Sleep -Seconds 5",
        ];
        let observe = async {
            let marker = root.path().join("tool.pid");
            let pid = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(text) = tokio::fs::read_to_string(&marker).await {
                        if let Ok(pid) = text.trim().parse::<u32>() {
                            return pid;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("media test process started");
            // SAFETY: the test opens a handle to its own child and closes it after waiting.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!handle.is_null());
            control.request_pause();
            handle as usize
        };
        let (result, handle) =
            tokio::join!(tool(&program, root.path(), &args, &control, MUX), observe);
        assert!(matches!(result, Err(Error("hls_interrupted", _))));
        // SAFETY: the handle is valid until closed below. Zero timeout checks the exit was observed.
        unsafe {
            assert_eq!(WaitForSingleObject(handle as _, 0), WAIT_OBJECT_0);
            CloseHandle(handle as _);
        }
    }
}
