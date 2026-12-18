//! MP4/WebM export through a system FFmpeg: validation, streaming and optional real encode.

use aurelia_io::export::{
    export_video_stream, ffmpeg_available, ExportError, ExportLimits, VideoFormat,
};
use std::path::PathBuf;

fn temp_path(tag: &str, ext: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("aurelia-video-{tag}-{}.{ext}", std::process::id()))
}

fn frame(value: u8) -> Vec<u8> {
    let mut data = vec![255u8; 16 * 16 * 4];
    for pixel in data.chunks_exact_mut(4) {
        pixel[0] = value;
        pixel[1] = 64;
        pixel[2] = 255 - value;
    }
    data
}

fn ffprobe_frames(path: &PathBuf) -> Option<String> {
    let ok = std::process::Command::new("ffprobe")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !ok {
        return None;
    }
    let output = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_string())
}

#[test]
fn odd_dimensions_and_empty_streams_are_rejected() {
    let path = temp_path("odd", "mp4");
    let error = export_video_stream(
        vec![vec![0u8; 5 * 4 * 4]],
        5,
        4,
        12,
        VideoFormat::Mp4H264,
        &path,
        &ExportLimits::default(),
    )
    .expect_err("odd width");
    assert!(matches!(
        error,
        ExportError::VideoOddDimensions { width: 5, .. }
    ));

    let error = export_video_stream(
        std::iter::empty(),
        16,
        16,
        12,
        VideoFormat::Mp4H264,
        &path,
        &ExportLimits::default(),
    )
    .expect_err("no frames");
    assert!(matches!(error, ExportError::UnsupportedFormat));
    assert!(!path.exists());
}

#[test]
fn mp4_and_webm_encode_when_ffmpeg_is_available() {
    if !ffmpeg_available() {
        eprintln!("skipping video encode: FFmpeg not on PATH");
        return;
    }
    for (format, ext) in [
        (VideoFormat::Mp4H264, "mp4"),
        (VideoFormat::WebmVP9, "webm"),
    ] {
        let path = temp_path("encode", ext);
        let frames: Vec<Vec<u8>> = (0..3).map(|i| frame(i * 60)).collect();
        export_video_stream(frames, 16, 16, 12, format, &path, &ExportLimits::default())
            .expect("ffmpeg encode");
        let size = std::fs::metadata(&path).expect("output").len();
        assert!(size > 100, "{ext} output is too small: {size}");
        if let Some(count) = ffprobe_frames(&path) {
            assert_eq!(count, "3", "{ext} frame count");
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn encoder_support_reports_h264_and_vp9_when_ffmpeg_present() {
    if !ffmpeg_available() {
        eprintln!("skipping encoder probe: FFmpeg not on PATH");
        return;
    }
    let support = aurelia_io::video_encoder_support();
    assert!(support.ffmpeg);
    assert!(support.h264, "this FFmpeg build has libx264");
    assert!(support.vp9, "this FFmpeg build has libvpx-vp9");
}
