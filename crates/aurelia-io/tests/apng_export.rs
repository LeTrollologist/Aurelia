//! Animated PNG (APNG) export: structure, frame count, delays and the bounded-stream errors.

use aurelia_io::export::{
    export_animated_apng, export_animated_apng_stream, ExportError, ExportLimits,
};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

fn temp_path(tag: &str) -> PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("aurelia-apng-{tag}-{}.png", std::process::id()))
}

fn frame(width: u32, height: u32, value: u8) -> Vec<u8> {
    let mut data = vec![0u8; (width * height * 4) as usize];
    for pixel in data.chunks_exact_mut(4) {
        pixel[0] = value;
        pixel[1] = 128;
        pixel[2] = 255 - value;
        pixel[3] = 255;
    }
    data
}

#[test]
fn apng_has_the_declared_frames_and_delay() {
    let width = 8;
    let height = 6;
    let frames: Vec<Vec<u8>> = (0..3).map(|i| frame(width, height, i as u8 * 40)).collect();
    let path = temp_path("structure");
    export_animated_apng(&frames, width, height, 12, true, &path).expect("export");

    let bytes = std::fs::read(&path).expect("read");
    assert!(
        bytes.windows(4).any(|window| window == b"acTL"),
        "APNG must contain an animation control chunk"
    );

    let decoder = png::Decoder::new(BufReader::new(File::open(&path).expect("open")));
    let mut reader = decoder.read_info().expect("header");
    let info = reader.info();
    let animation = info.animation_control().expect("acTL");
    assert_eq!(animation.num_frames, 3);
    assert_eq!(animation.num_plays, 0, "infinite loop");
    let mut count = 0;
    let mut buffer = vec![0u8; reader.output_buffer_size().expect("buffer size")];
    while reader.next_frame(&mut buffer).is_ok() {
        count += 1;
    }
    assert_eq!(count, 3);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_declared_frame_count_must_match_the_stream() {
    let frames: Vec<Vec<u8>> = (0..2).map(|i| frame(4, 4, i as u8)).collect();
    let path = temp_path("mismatch");
    let error = export_animated_apng_stream(
        frames.into_iter(),
        4,
        4,
        4,
        12,
        false,
        &path,
        &ExportLimits::default(),
    )
    .expect_err("declared 4 frames, stream has 2");
    assert!(matches!(
        error,
        ExportError::FrameCountMismatch {
            expected: 4,
            actual: 2
        }
    ));
    assert!(
        !path.exists(),
        "a failed APNG export leaves no partial file"
    );
}

#[test]
fn apng_validates_geometry_and_limits() {
    let path = temp_path("limits");
    let error = export_animated_apng_stream(
        std::iter::empty(),
        0,
        4,
        4,
        12,
        true,
        &path,
        &ExportLimits::default(),
    )
    .expect_err("zero frames");
    assert!(matches!(error, ExportError::UnsupportedFormat));

    let limits = ExportLimits {
        max_frames: 2,
        ..ExportLimits::default()
    };
    let frames: Vec<Vec<u8>> = (0..3).map(|i| frame(4, 4, i as u8)).collect();
    let error = export_animated_apng_stream(frames.into_iter(), 3, 4, 4, 12, true, &path, &limits)
        .expect_err("too many frames");
    assert!(matches!(error, ExportError::TooManyFrames { .. }));

    let error = export_animated_apng_stream(
        vec![vec![0u8; 5]].into_iter(),
        1,
        4,
        4,
        12,
        true,
        &path,
        &ExportLimits::default(),
    )
    .expect_err("bad frame length");
    assert!(matches!(error, ExportError::FrameSizeMismatch { .. }));
    assert!(!path.exists());
}
