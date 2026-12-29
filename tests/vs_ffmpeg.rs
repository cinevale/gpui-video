//! Our frames against `FFmpeg`'s own conversion of the same frame (skipped without the media or ffmpeg):
//! - the planes handed to GPUI, bit-exact: NV12 for 8-bit sources against `FFmpeg`'s `nv12`, P010 for 10-bit ones
//!   against its `p010le`;
//! - what GPUI's wgpu renderer draws from them (offscreen, at the frame's own size), against `FFmpeg`'s YUV→RGB with
//!   the same matrix and range (swscale, bilinear chroma). The GPU's texture sampler and swscale upsample chroma
//!   differently (siting, filter precision), so sharp colour edges differ by several levels; the bounds are on
//!   the mean (which a wrong matrix or range moves) and the 99.9th percentile.

// The offscreen wgpu renderer is a Linux dev-dependency (it needs a Vulkan or GL adapter).
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::{
    AV1, H264, HEVC, HEVC_10BIT, HLG, PQ, SD_BT601, VP9, media, open_muted, poll_until, run_tool,
};
use gpui::VideoImage;
use gpui_video::convert::Matrix;

/// Per-channel absolute differences: (max, mean, 99.9th percentile).
fn diff_stats(ours: &[u8], theirs: &[u8], stride: usize, channel: usize) -> (u8, f64, u8) {
    let mut histogram = [0u64; 256];
    for (a, b) in ours
        .iter()
        .skip(channel)
        .step_by(stride)
        .zip(theirs.iter().skip(channel).step_by(stride))
    {
        histogram[usize::from(a.abs_diff(*b))] += 1;
    }
    let count: u64 = histogram.iter().sum();
    let max = histogram.iter().rposition(|&n| n > 0).unwrap_or(0);
    #[allow(
        clippy::cast_precision_loss,
        reason = "pixel counts are far below 2^52"
    )]
    let mean = histogram
        .iter()
        .enumerate()
        .map(|(d, &n)| d as f64 * n as f64)
        .sum::<f64>()
        / count as f64;
    let mut seen = 0;
    let p999 = histogram
        .iter()
        .position(|&n| {
            seen += n;
            seen * 1000 >= count * 999
        })
        .unwrap_or(255);
    let byte = |d: usize| u8::try_from(d).expect("a difference of bytes");
    (byte(max), mean, byte(p999))
}

/// The first frame of `name` as lumina decodes it, repacked to NV12 or P010 by us and by `FFmpeg`, then drawn by the
/// wgpu renderer and converted to BGRA by `FFmpeg`. Returns false when skipped.
fn compare(name: &str, ten_bit: bool) -> bool {
    let Some(path) = media(name) else {
        return false;
    };
    let path = path.to_str().expect("UTF-8 media path").to_owned();
    let packing = if ten_bit { "p010le" } else { "nv12" };
    let Some(theirs_planes) = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            &path,
            "-frames:v",
            "1",
            "-sws_flags",
            "accurate_rnd+bitexact",
            "-f",
            "rawvideo",
            "-pix_fmt",
            packing,
            "-",
        ],
    ) else {
        return false;
    };
    let mut player = open_muted(name).expect("present");
    player.play();
    let frames = poll_until(
        &mut player,
        Duration::from_secs(20),
        "a first frame",
        |_, f| !f.is_empty(),
    );
    let frame = &frames[0];
    assert!(
        frame.pts < Duration::from_millis(100),
        "first frame at {:?}",
        frame.pts
    );
    let surface = frame.to_surface().expect("converts");
    #[allow(irrefutable_let_patterns, reason = "PixelBuffer exists on macOS only")]
    let VideoImage::Cpu(planes) = &surface.image else {
        unreachable!("software decoding gives CPU frames")
    };
    let ours_planes = [&planes.y()[..], &planes.cb_cr()[..]].concat();
    assert_eq!(
        ours_planes.len(),
        theirs_planes.len(),
        "{name}: {packing} sizes"
    );
    // A repack, so identical (compared byte by byte).
    let (max, mean, _) = diff_stats(&ours_planes, &theirs_planes, 1, 0);
    eprintln!("{packing} {name}: max {max}, mean {mean:.4}");
    assert_eq!(max, 0, "{name}: {packing} differs from FFmpeg's by {max}");

    let matrix = match frame.colour.matrix {
        Matrix::Bt601 => "bt601",
        Matrix::Bt709 => "bt709",
        Matrix::Bt2020 => "bt2020",
    };
    let Some(theirs_bgra) = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            &path,
            "-frames:v",
            "1",
            "-vf",
            &format!(
                "scale=in_color_matrix={matrix}:in_range=tv:out_range=pc:flags=bilinear+accurate_rnd+full_chroma_int+bitexact"
            ),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-",
        ],
    ) else {
        return false;
    };
    let Some(ours_bgra) = draw(surface, frame.width, frame.height) else {
        return false;
    };
    assert_eq!(ours_bgra.len(), theirs_bgra.len(), "{name}: BGRA sizes");
    let channels = [(2, "R"), (1, "G"), (0, "B")]
        .map(|(channel, label)| (label, diff_stats(&ours_bgra, &theirs_bgra, 4, channel)));
    eprintln!("drawn {name} ({matrix}): {channels:?} (max, mean, p99.9)");
    // A wrong matrix (BT.601 for BT.709) gave a mean of 4.6 on G, a wrong range 8.5 on every channel; the
    // correct ones stay under 1. Edges differ by chroma upsampling, most on B (one Cb code is ~2 levels of B).
    for (label, (_, mean, p999)) in channels {
        assert!(mean <= 1.0, "{name} {label}: mean difference {mean}");
        assert!(p999 <= 24, "{name} {label}: 99.9th percentile {p999}");
    }
    true
}

/// Draws `surface` with GPUI's wgpu renderer, offscreen at its own size; BGRA bytes, or `None` without a GPU.
fn draw(surface: gpui::VideoSurface, width: u32, height: u32) -> Option<Vec<u8>> {
    use gpui::{
        Bounds, ContentMask, DevicePixels, PaintSurface, PlatformHeadlessRenderer, Point,
        ScaledPixels, Scene, Size,
    };
    #[allow(clippy::cast_precision_loss, reason = "video sizes are exact in f32")]
    let bounds = Bounds {
        origin: Point::default(),
        size: Size {
            width: ScaledPixels(width as f32),
            height: ScaledPixels(height as f32),
        },
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        surface,
    });
    scene.finish();
    let mut renderer = match gpui_renderer_wgpu::WgpuHeadlessRenderer::new() {
        Ok(renderer) => renderer,
        Err(e) => {
            eprintln!("SKIPPED: no GPU adapter for the wgpu renderer ({e:#})");
            return None;
        }
    };
    let size = Size {
        width: DevicePixels(i32::try_from(width).expect("small")),
        height: DevicePixels(i32::try_from(height).expect("small")),
    };
    let image = renderer
        .render_scene_to_image(&scene, size)
        .expect("the renderer draws the frame");
    Some(image.into_bytes())
}

#[test]
fn h264_matches_ffmpeg() {
    compare(H264, false);
}

#[test]
fn hevc_matches_ffmpeg() {
    compare(HEVC, false);
}

#[test]
fn vp9_matches_ffmpeg() {
    compare(VP9, false);
}

#[test]
fn av1_matches_ffmpeg() {
    compare(AV1, false);
}

#[test]
fn bt601_matches_ffmpeg() {
    compare(SD_BT601, false);
}

#[test]
fn ten_bit_matches_ffmpeg() {
    compare(HEVC_10BIT, true);
}

// PQ and HLG are drawn as their code values until the renderer handles the transfer: compared as such.
#[test]
fn pq_code_values_match_ffmpeg() {
    compare(PQ, true);
}

#[test]
fn hlg_code_values_match_ffmpeg() {
    compare(HLG, true);
}
