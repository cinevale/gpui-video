//! Hardware decoding (feature `hwdec`): lumina picks the GPU's decoder, and its frames come in full, on the
//! container's timestamps. Ignored by default: they need a hardware decoder (and the reference media); run them with
//! `cargo test --features hwdec --test hwdec -- --ignored`.

#![cfg(feature = "hwdec")]

mod common;

use std::time::Duration;

use common::{H264, HEVC, HEVC_10BIT, media, poll_until, run_tool};
use gpui::{CpuFormat, VideoImage};
use gpui_video::convert::PixelFormat;
use gpui_video::{DecodePath, Decoding, Player, Source, VideoFrame};

const OPEN: Duration = Duration::from_secs(15);
const PLAYED: Duration = Duration::from_secs(3);

/// The video stream's frame timestamps from the container (ffprobe), in presentation order.
fn container_pts(path: &std::path::Path) -> Vec<Duration> {
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            path.to_str().expect("UTF-8 media path"),
        ],
    )
    .expect("ffprobe is needed for the reference timestamps");
    let mut pts: Vec<Duration> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| line.trim_end_matches(',').parse::<f64>().ok())
        // Before the start (an edit list's lead-in): never shown.
        .filter_map(|secs| Duration::try_from_secs_f64(secs).ok())
        .collect();
    pts.sort();
    pts
}

/// Plays `name` muted for 3 s and returns the frames handed out and the decode path at the end.
fn play(name: &str) -> (Vec<VideoFrame>, DecodePath, Vec<Duration>) {
    let path = media(name).expect("the reference media (scripts/fetch-media.sh)");
    let mut player = Player::open_with(&Source::Path(path.clone()), None, None, Decoding::Hardware)
        .expect("valid source");
    player.set_muted(true);
    player.play();
    let frames = poll_until(&mut player, OPEN + PLAYED, "3 s of frames", |_, f| {
        f.first()
            .zip(f.last())
            .is_some_and(|(a, b)| b.pts >= a.pts + PLAYED)
    });
    let path_info = player
        .decode_path()
        .expect("open players know their decoder");
    eprintln!("{name}: {path_info:?}");
    (frames, path_info.path, container_pts(&path))
}

/// Every frame due in the 3 s played came out, in order, at the container's timestamps (±1 ms).
fn assert_every_frame(name: &str, frames: &[VideoFrame], container: &[Duration]) {
    let (first, last) = (frames[0].pts, frames[frames.len() - 1].pts);
    let due: Vec<Duration> = container
        .iter()
        .copied()
        .filter(|&pts| pts >= first && pts <= last)
        .collect();
    let ours: Vec<Duration> = frames.iter().map(|f| f.pts).collect();
    assert_eq!(
        ours.len(),
        due.len(),
        "{name}: {} frames handed out between {first:?} and {last:?}, {} due",
        ours.len(),
        due.len()
    );
    for (got, want) in ours.iter().zip(&due) {
        assert!(
            got.abs_diff(*want) <= Duration::from_millis(1),
            "{name}: frame at {got:?}, the container says {want:?}"
        );
    }
}

fn hardware(name: &str) {
    let (frames, path, container) = play(name);
    let DecodePath::Hardware { backend } = &path else {
        panic!("{name}: decoded in software ({path:?})");
    };
    assert!(
        ["vaapi", "nvdec", "nvidia"]
            .iter()
            .any(|b| backend.ends_with(b)),
        "{name}: backend {backend}"
    );
    // lumina's software decoder gives these as I420; hwmedia gives NV12.
    assert!(frames.iter().all(|f| f.format == PixelFormat::Nv12));
    assert_every_frame(name, &frames, &container);
    assert_eq!(cpu_format(&frames[0]), CpuFormat::Nv12);
}

/// The format of the CPU planes `frame` becomes for the renderer.
#[allow(
    irrefutable_let_patterns,
    reason = "VideoImage's other variants exist on other platforms"
)]
fn cpu_format(frame: &VideoFrame) -> CpuFormat {
    let surface = frame.to_surface().expect("a CPU frame");
    let VideoImage::Cpu(planes) = &surface.image else {
        panic!("CPU frames become CPU planes")
    };
    planes.format()
}

#[test]
#[ignore = "needs a hardware decoder"]
fn h264_decodes_in_hardware_with_every_frame() {
    hardware(H264);
}

#[test]
#[ignore = "needs a hardware decoder"]
fn hevc_decodes_in_hardware_with_every_frame() {
    hardware(HEVC);
}

/// hwmedia (at the rev lumina pins) decodes 8-bit video only, so 10-bit HEVC stays on software decoding and keeps
/// its depth (P010 to the renderer) instead of losing it in an 8-bit hardware copy.
#[test]
#[ignore = "needs a hardware decoder"]
fn ten_bit_hevc_stays_in_software_with_its_depth() {
    let (frames, path, container) = play(HEVC_10BIT);
    assert_eq!(path, DecodePath::Software);
    assert!(frames.iter().all(|f| f.format == PixelFormat::Yuv420p10));
    assert_every_frame(HEVC_10BIT, &frames, &container);
    assert_eq!(cpu_format(&frames[0]), CpuFormat::P010);
}
