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

/// Plays `name` in hardware: every frame comes out as `format` (hwmedia gives NV12 for 8-bit, P010 for 10-bit;
/// lumina's software decoder would give I420 or 10-bit I420) and becomes `cpu` planes for the renderer.
fn hardware(name: &str, format: PixelFormat, cpu: CpuFormat) -> Vec<VideoFrame> {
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
    assert!(
        frames.iter().all(|f| f.format == format),
        "{name}: {:?}",
        frames[0].format
    );
    assert_every_frame(name, &frames, &container);
    assert_eq!(cpu_format(&frames[0]), cpu);
    frames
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
    hardware(H264, PixelFormat::Nv12, CpuFormat::Nv12);
}

#[test]
#[ignore = "needs a hardware decoder"]
fn hevc_decodes_in_hardware_with_every_frame() {
    hardware(HEVC, PixelFormat::Nv12, CpuFormat::Nv12);
}

/// 10-bit HEVC (Main 10) decodes in hardware to P010 (hwmedia with VA-API Main 10, cinevale/hwmedia `vaapi-main10`)
/// and keeps its depth: the planes handed to the renderer are `FFmpeg`'s own `p010le` decode, word for word.
#[test]
#[ignore = "needs a hardware decoder with HEVC Main 10"]
fn ten_bit_hevc_decodes_in_hardware_as_p010() {
    let frames = hardware(HEVC_10BIT, PixelFormat::P010, CpuFormat::P010);
    let path = media(HEVC_10BIT).expect("played above");
    let theirs = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            path.to_str().expect("UTF-8 media path"),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "p010le",
            "-",
        ],
    )
    .expect("ffmpeg is needed for the reference frame");
    assert!(
        frames[0].pts < Duration::from_millis(100),
        "first frame at {:?}",
        frames[0].pts
    );
    let surface = frames[0].to_surface().expect("a CPU frame");
    #[allow(
        irrefutable_let_patterns,
        reason = "VideoImage's other variants exist on other platforms"
    )]
    let VideoImage::Cpu(planes) = &surface.image else {
        panic!("CPU frames become CPU planes")
    };
    let ours = [&planes.y()[..], &planes.cb_cr()[..]].concat();
    assert_eq!(ours.len(), theirs.len(), "P010 sizes");
    let differing = ours
        .as_chunks::<2>()
        .0
        .iter()
        .zip(theirs.as_chunks::<2>().0)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(differing, 0, "P010 words differing from FFmpeg's p010le");
}
