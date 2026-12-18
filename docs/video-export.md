# Video and animation export: proposal and encoder spike

**Status:** proposal, Phase A (APNG, v3.24.0), Phase B (MP4/WebM through an optional system FFmpeg, v3.25.0) and background/progress/cancel export (v3.26.0) are implemented. Phase C (bundled encoder) remains undecided.
**Context:** Aurelia exports animated GIF, sprite sheets and PNG frame sequences. The animation
timeline is 12 fps by default. There is no MP4/WebM path.

## What the spike established

### 1. A bundled encoder is not available offline today

The development machine has **no network access to crates.io** (TLS failure) and the local cargo
registry contains no `x264`, `rav1e`, `openh264` or `vpx` crate. `cargo build --offline` on a
scratch crate that requires them fails at resolution. Adding any of these means vendoring crates,
their build dependencies and (for x264/openh264/libvpx) C sources, then committing to an MSVC C
build. That is a supply-chain decision, not a `cargo add`.

The MSVC C toolchain is present (`Visual Studio 18 BuildTools`), so a C encoder *could* be built
later; it is the dependency and licensing decision that blocks it.

### 2. A system FFmpeg is present and fast, but is an external tool

Local FFmpeg is 8.1.1 (Gyan essentials) with `libx264`, `libvpx`, `libvpx-vp9` and `libaom-av1`.
Measured on this machine with synthetic `testsrc2` frames, 12 fps, 60 frames:

| Output | Resolution | Encoder | Encode time | File size |
| :--- | :--- | :--- | ---: | ---: |
| MP4 | 640x360 | libx264 (medium, CRF 18) | 0.22 s | 0.42 MB |
| MP4 | 1920x1080 | libx264 (medium, CRF 18) | 1.13 s | 3.37 MB |
| WebM | 1920x1080 | libvpx-vp9 (realtime, CRF 32) | 1.00 s | 2.51 MB |

`ffprobe` confirmed 60 frames in each file. These runs are synthetic content and an external
build; they bound the encode step, not Aurelia's render step.

### 3. APNG works with a dependency that is already cached and pure Rust

`png` 0.18.1 is in the local registry cache, pure Rust, and exposes APNG encoding
(`Encoder::set_animated`, per-frame `set_frame_delay`, `write_image_data`). A scratch program
produced valid APNG files verified by `ffprobe` (`codec_name=apng`, correct frame count, 10 fps):

| APNG output | Resolution | Frames | Encode time | File size |
| :--- | :--- | ---: | ---: | ---: |
| moving rectangle, flat background | 128x128 | 10 | <0.1 s | 4.1 KB |
| same content | 640x360 | 60 | 0.13 s | 0.10 MB |
| same content | 1920x1080 | 60 | 0.90 s | 0.61 MB |

Lossless APNG size depends heavily on artwork; flat/synthetic content is the best case.

## Recommendation

### Phase A (shipped, v3.24.0): APNG export

`aurelia-io` now exposes `export_animated_apng_stream` and `export_animated_apng`. The encoder
declares the frame count in `acTL` (a mismatch is a structured error), uses `1/fps` frame delays,
writes 8-bit RGBA, and goes through the same atomic temp-and-rename path as the GIF exporter. The
UI exposes APNG beside GIF, sprite sheet and PNG sequence. `png = "0.18"` is a direct dependency
of `aurelia-io`; it was already in the lockfile through the image stack, so no new external
binary or network build step is involved.

- 8-bit RGBA output; 16-bit APNG is possible with the same encoder but players vary, so it is an
  explicit follow-up rather than a default.
- Frame delay derived from `AnimationTimeline::fps` (support 1–50 fps; delay numerator/denominator
  computed to avoid rounding drift).
- Loop count configurable (0 = forever), matching the GIF exporter.
- Streaming: one frame at a time through the existing bounded frame iterator, mirroring
  `export_animated_gif_stream`.
- Limits: max frames, max dimensions, and a byte budget; a failed export removes its temp file
  and never leaves a partial file behind (existing atomic-write pattern).
- Progress/cancel through the existing export dialog; no background thread requirement beyond the
  existing export worker if any.

### Phase B (shipped, v3.25.0): MP4/WebM through an optional system FFmpeg

Implemented as an **opt-in external tool**, not a bundled encoder: `export_video_stream` spawns
`ffmpeg` (or `AURELIA_FFMPEG`) with a fixed argument vector and streams raw RGBA frames to stdin.
The dialog offers MP4 (libx264, CRF 20, `+faststart`) and WebM (libvpx-vp9, CRF 32); alpha is
composited over the document background, odd dimensions are refused with an explicit message, and
`max_frames`/`max_dimension` apply (the aggregate raw-byte limit does not, because frames are
never retained). A missing FFmpeg fails with `FfmpegUnavailable`; no encoder binary ships with
Aurelia. Original design notes:

- Detect `ffmpeg` on PATH (plus a user-configured path). Show version and required encoders; if
  absent, disable the option with an explanation instead of failing at export time.
- Pipe RGBA frames over stdin with `-f rawvideo -pix_fmt rgba`, fixed arguments (no shell), a temp
  output file, and a hard timeout/cancel that kills the process and cleans up.
- H.264 has no alpha: composite over the document background (or a chosen colour) and state the
  alpha loss in the UI. Even dimensions are required; pad or reject with an explicit message.
- ICC profiles are not carried by the encoder; document that video output is converted to the
  working sRGB space and the profile is not embedded.
- This keeps the application buildable and distributable without an encoder binary, while giving
  professional H.264/VP9 output to users who already have FFmpeg.

### Phase C: bundled encoder (only with a supply-chain decision)

If bundling is required, the two credible choices are:

| Option | Licence | Build | Trade-off |
| :--- | :--- | :--- | :--- |
| **x264** | GPL-2.0-or-later (compatible with Aurelia's GPL-3.0) | C source, MSVC; ~seconds per 60-frame 1080p clip | Fast, universally playable; H.264 patent royalties are a distribution consideration (not legal advice) |
| **rav1e** | Royalty-free, pure Rust | Large Rust build | Slow at 1080p; good for archival |
| openh264 | BSD, Cisco binary/source | C/MSVC | Cisco's patent grant attaches to their binary, not self-built source; distribution nuance |

Vendoring either requires network or a vendored source tree, plus release-note and licence
updates. Not recommended before Phase A/B prove the demand.

### Background export, progress and encoder detection (v3.26.0)

- Animation export runs on a worker thread: `AppState::start_animation_export` clones the timeline
  and spawns `aurelia-export`, so the UI keeps painting. A 100 ms Win32 timer drives progress
  repaints while the job is active and is removed when it ends.
- A progress window shows frames composited, elapsed time, a progress bar and a Cancel button;
  Cancel sets an atomic flag, the frame producer yields an invalid frame, and the exporter unwinds
  through its normal validation path (removing temp files). Video output may spend a moment in
  FFmpeg after the last frame, shown as "Finalizing…".
- The export dialog probes the system FFmpeg once (`video_encoder_support`) for `libx264` and
  `libvpx-vp9`, shows what was found, and disables MP4/WebM with a clear message when the encoder
  or FFmpeg is missing.
- Cost: the worker holds a clone of the timeline for the duration of the export.

## Verification plan

- APNG: unit tests parse the produced chunks (signature, `acTL`/`fcTL`/`fdAT`, frame count,
  delay), plus an optional `ffprobe` check in a local script (not a build dependency). A
  round-trip through FFmpeg is a manual release check.
- FFmpeg path: tests use a fake executable script to assert argument construction, cancellation
  and temp cleanup; the real encoder test is skipped when `ffmpeg` is absent.
- Limits and malformed inputs: zero frames, one frame, odd dimensions (video), giant frame counts,
  unwritable paths, cancellation mid-encode.

## Open questions

1. Is an external FFmpeg acceptable for Phase B, or must video be fully self-contained? If
   self-contained, we need the Phase C supply-chain decision first.
2. Should APNG be exposed as "Export animation…" beside GIF, or as its own menu entry?
3. 16-bit APNG now or later?

## Sequencing note

Before adding a new export surface, the GUI harness offsets (broken by the taller tab-strip
header) and the two published text follow-ups (layer-creation undo, IME) should be closed, so the
release gate is trustworthy again.
