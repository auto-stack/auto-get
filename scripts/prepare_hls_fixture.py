"""Explicit pre-test preparation for synthetic HLS fixtures."""
import argparse
from pathlib import Path
import subprocess


def prepare(ffmpeg, destination):
    video = ["-f", "lavfi", "-i", "testsrc2=duration=3:size=320x180:rate=25"]
    low_video = ["-f", "lavfi", "-i", "testsrc2=duration=3:size=160x90:rate=25"]
    audio = ["-f", "lavfi", "-i", "sine=frequency=440:duration=3:sample_rate=48000"]
    alternate = ["-f", "lavfi", "-i", "sine=frequency=880:duration=3:sample_rate=48000"]
    video_encode = ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                    "-g", "25", "-keyint_min", "25", "-sc_threshold", "0"]
    audio_encode = ["-c:a", "aac", "-b:a", "64k"]

    def make(name, container, inputs, encode):
        root = destination / name
        root.mkdir(parents=True, exist_ok=True)
        flags = ["-hls_segment_type", container]
        if container == "fmp4":
            flags += ["-hls_fmp4_init_filename", "init.mp4"]
        subprocess.run([str(ffmpeg), "-v", "error", "-nostdin", "-y", *inputs, *encode,
                        "-f", "hls", "-hls_time", "1", "-hls_playlist_type", "vod",
                        *flags, "index.m3u8"], cwd=root, check=True, timeout=20)

    make("ts", "mpegts", video + audio, video_encode + audio_encode)
    make("fmp4", "fmp4", video + audio, video_encode + audio_encode)
    make("video", "fmp4", video, video_encode)
    make("low", "fmp4", low_video, video_encode)
    make("audio", "fmp4", audio, audio_encode)
    make("alternate", "fmp4", alternate, audio_encode)
    (destination / "master.m3u8").write_text(
        '#EXTM3U\n#EXT-X-VERSION:7\n'
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="audio/index.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="French",LANGUAGE="fr",DEFAULT=NO,URI="alternate/index.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=400000,RESOLUTION=320x180,CODECS="avc1.42c00c,mp4a.40.2",AUDIO="audio"\n'
        'video/index.m3u8\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=160x90,CODECS="avc1.42c00c,mp4a.40.2",AUDIO="audio"\n'
        'low/index.m3u8\n', encoding="utf-8", newline="\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ffmpeg", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    prepare(args.ffmpeg.resolve(), args.output.resolve())
