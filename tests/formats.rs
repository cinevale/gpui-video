//! Every reference format opens, plays, seeks and converts, with the colour its tags say (skipped when the media
//! isn't downloaded).

mod common;

use std::time::Duration;

use common::{
    AV1, H264, HEVC, HEVC_10BIT, HLG, MKV, PQ, SD_BT601, VP9, ffprobe_colour, media, open_muted,
    poll_until,
};
use gpui_video::convert::PixelFormat;

const OPEN: Duration = Duration::from_secs(20);

/// Plays `name` for a few frames, checks size, format, colour and NV12 conversion, then seeks to 5 s.
fn plays_and_seeks(name: &str, size: (u32, u32), format: PixelFormat) {
    let Some(path) = media(name) else { return };
    let Some(want_colour) = ffprobe_colour(&path) else {
        return;
    };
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
    plays_and_seeks(PQ, (3840, 2160), PixelFormat::Yuv420p10);
}

#[test]
fn hlg() {
    plays_and_seeks(HLG, (1920, 1080), PixelFormat::Yuv420p10);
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
