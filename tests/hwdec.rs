//! Hardware decoding (feature `hwdec`): lumina picks the GPU's decoder, and its frames come in full, on the
//! container's timestamps. On Linux they reach the renderer as CPU planes; on macOS as `VideoToolbox`'s own
//! `CVPixelBuffer`, with no copy. Ignored by default: they need a hardware decoder (and the reference media); run them with
//! `cargo test --features hwdec --test hwdec -- --ignored`.

#![cfg(feature = "hwdec")]

mod common;

use std::time::Duration;

use common::{AV1, H264, HEVC, HEVC_10BIT, media, poll_until, run_tool};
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
    let path = media(name);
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
        ["vaapi", "nvdec", "nvidia", "apple"]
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
    for frame in &frames {
        assert_eq!(image_format(name, frame), cpu);
    }
    frames
}

/// The sample layout of what `frame` becomes for the renderer: CPU planes on Linux, and on macOS the decoder's own
/// `CVPixelBuffer` (asserted: no copy).
fn image_format(name: &str, frame: &VideoFrame) -> CpuFormat {
    let surface = frame.to_surface().expect("a drawable frame");
    match &surface.image {
        VideoImage::Cpu(planes) if cfg!(not(target_os = "macos")) => planes.format(),
        VideoImage::Cpu(_) => panic!("{name}: a macOS hardware frame was copied to CPU planes"),
        #[cfg(target_os = "macos")]
        VideoImage::PixelBuffer(buffer) => {
            let decoder = frame
                .io_surface()
                .and_then(|surface| surface.pixel_buffer())
                .expect("the decoder's CVPixelBuffer");
            assert!(
                std::ptr::from_ref(&**buffer) == std::ptr::from_ref(&**decoder),
                "{name}: not the decoder's own buffer"
            );
            match objc2_core_video::CVPixelBufferGetPixelFormatType(buffer) {
                objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange => {
                    CpuFormat::Nv12
                }
                objc2_core_video::kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange => {
                    CpuFormat::P010
                }
                other => panic!("{name}: CVPixelBuffer format {other:#x}"),
            }
        }
        #[cfg(target_os = "linux")]
        VideoImage::DmaBuf(_) => panic!("{name}: Decoding::Hardware gives CPU frames on Linux"),
    }
}

/// The frame's Y then `CbCr` samples as tightly packed bytes, from CPU planes or (macOS) the `CVPixelBuffer`'s planes.
fn sample_bytes(frame: &VideoFrame) -> Vec<u8> {
    let surface = frame.to_surface().expect("a drawable frame");
    match &surface.image {
        VideoImage::Cpu(planes) => [&planes.y()[..], &planes.cb_cr()[..]].concat(),
        #[cfg(target_os = "macos")]
        VideoImage::PixelBuffer(buffer) => pixel_buffer_bytes(
            buffer,
            if frame.format == PixelFormat::P010 {
                2
            } else {
                1
            },
        ),
        #[cfg(target_os = "linux")]
        VideoImage::DmaBuf(_) => panic!("Decoding::Hardware gives CPU frames on Linux"),
    }
}

/// Reads both planes of a bi-planar `CVPixelBuffer` with `sample`-byte samples (1 for NV12, 2 for P010), without the
/// row padding.
#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "reading a locked CVPixelBuffer's planes; the block says why it holds"
)]
fn pixel_buffer_bytes(buffer: &objc2_core_video::CVPixelBuffer, sample: usize) -> Vec<u8> {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVReturnSuccess,
    };
    // SAFETY: the buffer is locked read-only for the reads below and unlocked after; each plane holds `height` rows of
    // `stride` bytes, of which the first `width` samples (Y) or sample pairs (CbCr) are the picture.
    unsafe {
        assert_eq!(
            CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly),
            kCVReturnSuccess
        );
        let mut bytes = Vec::new();
        for (plane, bytes_per_pixel) in [(0, sample), (1, 2 * sample)] {
            let base = CVPixelBufferGetBaseAddressOfPlane(buffer, plane).cast::<u8>();
            assert!(!base.is_null(), "plane {plane} has no address");
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane);
            let row_len = CVPixelBufferGetWidthOfPlane(buffer, plane) * bytes_per_pixel;
            for row in 0..CVPixelBufferGetHeightOfPlane(buffer, plane) {
                bytes
                    .extend_from_slice(std::slice::from_raw_parts(base.add(row * stride), row_len));
            }
        }
        assert_eq!(
            CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly),
            kCVReturnSuccess
        );
        bytes
    }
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

/// AV1 decodes in hardware (Apple M3 and later; cinevale/hwmedia `av1-decode-trials`, lumina `av1-hardware`), with
/// every frame, and the planes handed to the renderer are `FFmpeg`'s own NV12 decode byte for byte (AV1 decoding is
/// exact, so any difference is a fault).
#[test]
#[ignore = "needs a hardware decoder with AV1"]
fn av1_decodes_in_hardware_as_ffmpeg_does() {
    let frames = hardware(AV1, PixelFormat::Nv12, CpuFormat::Nv12);
    let path = media(AV1);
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
            "nv12",
            "-",
        ],
    )
    .expect("ffmpeg is needed for the reference frame");
    assert!(
        frames[0].pts < Duration::from_millis(100),
        "first frame at {:?}",
        frames[0].pts
    );
    let ours = sample_bytes(&frames[0]);
    assert_eq!(ours.len(), theirs.len(), "NV12 sizes");
    let differing = ours.iter().zip(&theirs).filter(|(a, b)| a != b).count();
    assert_eq!(differing, 0, "NV12 bytes differing from FFmpeg's");
}

/// 10-bit HEVC (Main 10) decodes in hardware to P010 (hwmedia with VA-API Main 10, cinevale/hwmedia `vaapi-main10`)
/// and keeps its depth: the planes handed to the renderer are `FFmpeg`'s own `p010le` decode, word for word.
#[test]
#[ignore = "needs a hardware decoder with HEVC Main 10"]
fn ten_bit_hevc_decodes_in_hardware_as_p010() {
    let frames = hardware(HEVC_10BIT, PixelFormat::P010, CpuFormat::P010);
    let path = media(HEVC_10BIT);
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
    let ours = sample_bytes(&frames[0]);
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
