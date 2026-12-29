//! Our frames against `FFmpeg`'s own conversion of the same frame (skipped without the media or ffmpeg):
//! - the planes handed to GPUI, bit-exact: NV12 for 8-bit sources against `FFmpeg`'s `nv12`, P010 for 10-bit ones
//!   against its `p010le`;
//! - what GPUI's wgpu renderer draws from them (offscreen, at the frame's own size), against `FFmpeg`'s YUV→RGB with
//!   the same matrix and range (swscale, bilinear chroma). The GPU's texture sampler and swscale upsample chroma
//!   differently (siting, filter precision), so sharp colour edges differ by several levels; the bounds are on
//!   the mean (which a wrong matrix or range moves) and the 99.9th percentile. PQ and HLG frames are tone mapped by
//!   the renderer, so their reference is light from `FFmpeg` (zimg) put through the renderer's documented tone map
//!   here (ITU-R BT.2390, 203-nit SDR white, 1000-nit peak, scaled by the brightest channel): PQ as zimg's linear
//!   BT.709; HLG as zimg's non-linear BT.2020 RGB with the BT.2100 OOTF (1000 nits, gamma 1.2) applied here, because
//!   zimg's own HLG linearization comes out more saturated than BT.2100's (a mean of 6.5 levels on B).

// The offscreen wgpu renderer is a Linux dev-dependency (it needs a Vulkan or GL adapter).
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::{
    AV1, H264, HEVC, HEVC_10BIT, HLG, PQ, SD_BT601, VP9, media, open_muted, poll_until, run_tool,
};
use gpui::VideoImage;
use gpui_video::convert::{Matrix, Transfer};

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
    let theirs_bgra = if frame.colour.transfer == Transfer::Sdr {
        run_tool(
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
        )
    } else {
        tone_mapped_reference(&path, frame.colour.transfer)
    };
    let Some(theirs_bgra) = theirs_bgra else {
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

/// The first frame of a PQ or HLG file as BT.709 light (chroma upsampled bilinearly by zimg), tone mapped to SDR as
/// the renderer documents it; BGRA bytes.
#[allow(
    clippy::many_single_char_names,
    clippy::too_many_lines,
    reason = "the standards' names (r, g, b, and HLG's a, b, c), kept together as one reference"
)]
fn tone_mapped_reference(path: &str, transfer: Transfer) -> Option<Vec<u8>> {
    const WHITE: f64 = 203.0;
    const PEAK: f64 = 1000.0;
    let (m1, m2, c1, c2, c3) = (
        0.159_301_757_812_5,
        78.843_75,
        0.835_937_5,
        18.851_562_5,
        18.6875,
    );
    let to_pq = |nits: f64| {
        let y = (nits / 10000.0).clamp(0.0, 1.0).powf(m1);
        ((c1 + c2 * y) / (1.0 + c3 * y)).powf(m2)
    };
    let from_pq = |e: f64| {
        let p = e.max(0.0).powf(1.0 / m2);
        10000.0 * ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1)
    };
    // BT.2390 EETF (section 5.4.1), from [0, PEAK] onto [0, WHITE], in PQ space.
    let eetf = |nits: f64| {
        let source = to_pq(PEAK);
        let e = (to_pq(nits) / source).min(1.0);
        let max_lum = to_pq(WHITE) / source;
        let knee = 1.5 * max_lum - 0.5;
        let e = if e > knee {
            let t = (e - knee) / (1.0 - knee);
            (2.0 * t.powi(3) - 3.0 * t * t + 1.0) * knee
                + (t.powi(3) - 2.0 * t * t + t) * (1.0 - knee)
                + (-2.0 * t.powi(3) + 3.0 * t * t) * max_lum
        } else {
            e
        };
        from_pq(e * source)
    };
    // HLG: BT.2100's inverse OETF, then its OOTF for a 1000-nit display, then BT.2020 to BT.709; nits.
    let hlg = |rgb: [f64; 3]| {
        let (a, b, c) = (0.178_832_77, 0.284_668_92, 0.559_910_73);
        let scene = rgb.map(|e: f64| {
            let e = e.max(0.0);
            if e <= 0.5 {
                e * e / 3.0
            } else {
                (((e - c) / a).exp() + b) / 12.0
            }
        });
        let luminance = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
        let [r, g, b] = scene.map(|s| PEAK * luminance.max(1e-6).powf(0.2) * s);
        [
            1.6605 * r - 0.5876 * g - 0.0728 * b,
            -0.1246 * r + 1.1329 * g - 0.0083 * b,
            -0.0182 * r - 0.1006 * g + 1.1187 * b,
        ]
    };
    let filter = if transfer == Transfer::Hlg {
        "zscale=f=bilinear,format=gbrpf32le"
    } else {
        "zscale=t=linear:p=bt709:npl=203:f=bilinear,format=gbrpf32le"
    };
    let raw = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            path,
            "-frames:v",
            "1",
            "-vf",
            filter,
            "-f",
            "rawvideo",
            "-",
        ],
    )?;
    let samples: Vec<f64> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&b| f64::from(f32::from_le_bytes(b)))
        .collect();
    let plane = samples.len() / 3;
    let (g, rest) = samples.split_at(plane);
    let (b, r) = rest.split_at(plane);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and clamped to 0..=255 first"
    )]
    let byte = |v: f64| (v.clamp(0.0, 1.0).powf(1.0 / 2.4) * 255.0).round() as u8;
    let mut bgra = Vec::with_capacity(plane * 4);
    for i in 0..plane {
        let rgb = [r[i], g[i], b[i]];
        let nits = if transfer == Transfer::Hlg {
            hlg(rgb)
        } else {
            rgb.map(|v| v * WHITE)
        }
        .map(|n| n.max(0.0));
        let peak = nits[0].max(nits[1]).max(nits[2]);
        let scale = if peak > 0.0 { eetf(peak) / peak } else { 0.0 };
        let [r, g, b] = nits.map(|n| n * scale / WHITE);
        bgra.extend([byte(b), byte(g), byte(r), 255]);
    }
    Some(bgra)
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

#[test]
fn pq_tone_mapped_matches_ffmpeg() {
    compare(PQ, true);
}

#[test]
fn hlg_tone_mapped_matches_ffmpeg() {
    compare(HLG, true);
}
