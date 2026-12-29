//! Every reference format opens, plays, seeks and converts, with the colour its tags say (skipped when the media
//! isn't downloaded).

mod common;

use std::time::Duration;

use common::{
    AV1, H264, HEVC, HEVC_10BIT, HLG, MKV, PQ, SD_BT601, VP9, YUVJ, ffprobe_colour, media,
    open_muted, poll_until, run_tool,
};
use gpui::{ColorPrimaries, TransferFunction, VideoColor, VideoImage};
use gpui_video::convert::{PixelFormat, Range};
use gpui_video::{DecodePath, Player};

const OPEN: Duration = Duration::from_secs(20);

/// Whether the GPU decodes `player`'s video (feature `hwdec`, with a hardware decoder): 8-bit H.264 and HEVC then
/// come as NV12 instead of `FFmpeg`'s I420.
fn hardware(player: &Player) -> bool {
    matches!(
        player.decode_path().map(|p| p.path),
        Some(DecodePath::Hardware { .. })
    )
}

/// Plays `name` for a few frames, checks size, format, colour and surface conversion, then seeks to 5 s. Returns
/// the colour the surface carries to GPUI, or `None` when skipped.
fn plays_and_seeks(name: &str, size: (u32, u32), format: PixelFormat) -> Option<VideoColor> {
    let path = media(name)?;
    let want_colour = ffprobe_colour(&path)?;
    let mut player = open_muted(name).expect("present");
    player.play();
    let frames = poll_until(&mut player, OPEN, "10 frames", |_, f| f.len() >= 10);
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "pts not increasing"
    );
    eprintln!(
        "{name}: lumina delivered {:?} {}x{}, colour {:?} (first frame {:?})",
        frames[0].format, frames[0].width, frames[0].height, frames[9].colour, frames[0].colour
    );
    let format = if hardware(&player) && format == PixelFormat::Yuv420p {
        PixelFormat::Nv12
    } else {
        format
    };
    for frame in &frames {
        assert_eq!((frame.width, frame.height), size);
        assert_eq!(frame.format, format);
        // Every frame, the first included, carries the stream's colour: Player holds frames until the probe ends.
        assert_eq!(frame.colour, want_colour, "pts {:?}", frame.pts);
    }
    let surface = frames[9].to_surface().expect("converts");
    assert_eq!(
        (surface.size().width.0, surface.size().height.0),
        (
            i32::try_from(size.0).expect("small"),
            i32::try_from(size.1).expect("small")
        )
    );
    assert_eq!(surface.color, want_colour.video_color());

    let target = Duration::from_secs(5);
    player.seek(target);
    let frames = poll_until(
        &mut player,
        Duration::from_secs(10),
        "a frame after the seek",
        |_, f| {
            f.last()
                .is_some_and(|f| f.pts >= target.saturating_sub(Duration::from_secs(1)))
        },
    );
    let landed = frames.last().expect("waited for it").pts;
    assert!(
        landed <= target + Duration::from_millis(1500),
        "landed at {landed:?}"
    );
    frames
        .last()
        .expect("waited for it")
        .to_surface()
        .expect("converts after a seek");
    Some(surface.color)
}

#[test]
fn h264_mp4() {
    plays_and_seeks(H264, (1920, 1080), PixelFormat::Yuv420p);
}

#[test]
fn hevc_8bit() {
    plays_and_seeks(HEVC, (1920, 1080), PixelFormat::Yuv420p);
}

#[test]
fn vp9_webm() {
    plays_and_seeks(VP9, (1920, 1080), PixelFormat::Yuv420p);
}

#[test]
fn av1() {
    plays_and_seeks(AV1, (1920, 1080), PixelFormat::Yuv420p);
}

#[test]
fn sd_bt601() {
    plays_and_seeks(SD_BT601, (854, 480), PixelFormat::Yuv420p);
}

#[test]
fn hevc_10bit_sdr() {
    plays_and_seeks(HEVC_10BIT, (1920, 1080), PixelFormat::Yuv420p10);
}

#[test]
fn hdr10_pq_4k() {
    if let Some(color) = plays_and_seeks(PQ, (3840, 2160), PixelFormat::Yuv420p10) {
        assert_eq!(
            (color.transfer, color.primaries),
            (TransferFunction::Pq, ColorPrimaries::Bt2020)
        );
    }
}

#[test]
fn hlg() {
    if let Some(color) = plays_and_seeks(HLG, (1920, 1080), PixelFormat::Yuv420p10) {
        assert_eq!(
            (color.transfer, color.primaries),
            (TransferFunction::Hlg, ColorPrimaries::Bt2020)
        );
    }
}

/// Full-range H.264 comes out of lumina's software decoder as RGBA: it now plays (drawn through GPUI's image path)
/// instead of erroring. The pixels are lumina's swscale conversion, so they're compared with `FFmpeg`'s own, matrix
/// by matrix. The hardware decoder (`hwdec`) gives NV12 instead, compared with `FFmpeg`'s decode.
#[test]
fn full_range_h264_plays_as_bgra() {
    let Some(path) = media(YUVJ) else { return };
    let path = path.to_str().expect("UTF-8 media path").to_owned();
    let mut player = open_muted(YUVJ).expect("present");
    player.play();
    let frames = poll_until(&mut player, OPEN, "10 frames", |_, f| f.len() >= 10);
    assert!(frames.windows(2).all(|w| w[0].pts < w[1].pts));
    let frame = &frames[0];
    if hardware(&player) {
        // The GPU decodes it to NV12, which is drawn with the full range its tags say: the samples must be the
        // coded ones, as FFmpeg's decode repacked without a range change.
        assert_eq!(
            (frame.width, frame.height, frame.format, frame.colour.range),
            (1280, 720, PixelFormat::Nv12, Range::Full)
        );
        let Some(theirs) = run_tool(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-i",
                &path,
                "-frames:v",
                "1",
                "-vf",
                "scale=in_range=pc:out_range=pc:flags=accurate_rnd+bitexact",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "-",
            ],
        ) else {
            return;
        };
        let surface = frame.to_surface().expect("converts");
        #[allow(
            irrefutable_let_patterns,
            reason = "other variants exist on other platforms"
        )]
        let VideoImage::Cpu(planes) = &surface.image else {
            panic!("hardware frames copied to CPU memory become CPU planes")
        };
        assert!([&planes.y()[..], &planes.cb_cr()[..]].concat() == theirs);
        return;
    }
    assert_eq!(
        (frame.width, frame.height, frame.format),
        (1280, 720, PixelFormat::Rgba)
    );
    assert!(
        frame.pts < Duration::from_millis(100),
        "first frame at {:?}",
        frame.pts
    );
    let ours = frame.to_bgra().expect("RGBA frames convert to BGRA");
    assert_eq!(ours.len(), 1280 * 720 * 4);
    for matrix in ["bt601", "bt709"] {
        let Some(theirs) = run_tool(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-i",
                &path,
                "-frames:v",
                "1",
                "-vf",
                &format!("scale=in_color_matrix={matrix}:in_range=pc:out_range=pc:flags=bilinear"),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
                "-",
            ],
        ) else {
            return;
        };
        let mean = |channel: usize| {
            let sum: u64 = ours
                .iter()
                .zip(&theirs)
                .skip(channel)
                .step_by(4)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            sum / (1280 * 720)
        };
        let means = [mean(2), mean(1), mean(0)];
        eprintln!("{YUVJ} against FFmpeg's {matrix}: mean R, G, B difference {means:?}");
        // lumina's swscale context is made without the stream's matrix (ffmpeg_media.rs:750-764), so swscale's
        // default BT.601 is used even for this BT.709-tagged clip.
        if matrix == "bt601" {
            assert!(means.iter().all(|&m| m <= 1), "{means:?}");
        }
    }
}

#[test]
fn mkv_with_tracks() {
    plays_and_seeks(MKV, (1920, 1080), PixelFormat::Yuv420p);
    let Some(mut player) = open_muted(MKV) else {
        return;
    };
    poll_until(&mut player, OPEN, "the file to open", |p, _| {
        p.state() != gpui_video::State::Opening
    });
    // Both audio tracks of the cut; the two subtitle tracks are for phase 3 (lumina lists them as text).
    assert_eq!(
        player.audio_tracks().len(),
        2,
        "{:?}",
        player.audio_tracks()
    );
}
