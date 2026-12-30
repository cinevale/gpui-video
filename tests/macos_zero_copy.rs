//! Hardware decoding drawn by GPUI's Metal renderer offscreen (feature `hwdec`, macOS): `VideoToolbox`'s own
//! `CVPixelBuffer`s handed to GPUI with no copy, against the same frames decoded in software and drawn from CPU planes.
//!
//! Ignored by default: they need `VideoToolbox` (any Mac with hardware decoding) and the reference media. Run them with
//! `cargo test --features hwdec --test macos_zero_copy -- --ignored --test-threads=1`: one at a time, since they play
//! in real time while drawing every frame.

#![cfg(all(target_os = "macos", feature = "hwdec"))]

mod common;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use common::{H264, HEVC_10BIT, UHD_HEVC, diff_stats, media, scene};
use gpui::{PlatformHeadlessRenderer, VideoImage};
use gpui_renderer_metal::MetalHeadlessRenderer;
use gpui_video::{DecodePath, Decoding, Player, Source, VideoFrame};

fn open(name: &str, decoding: Decoding) -> Player {
    let path = media(name);
    let mut player =
        Player::open_with(&Source::Path(path), None, None, decoding).expect("valid source");
    player.set_muted(true);
    player.play();
    player
}

fn draw(renderer: &mut MetalHeadlessRenderer, frame: &VideoFrame) -> Vec<u8> {
    let (scene, size) = scene(
        frame.to_surface().expect("converts"),
        frame.width,
        frame.height,
    );
    renderer
        .render_scene_to_image(&scene, size)
        .expect("draws")
        .into_bytes()
}

/// A hardware frame reaches the renderer as the decoder's own `CVPixelBuffer`, with no CPU planes made.
fn assert_zero_copy(name: &str, frame: &VideoFrame) {
    assert!(
        frame.planes().is_none(),
        "{name}: a VideoToolbox frame with CPU planes"
    );
    let surface = frame.to_surface().expect("converts");
    let VideoImage::PixelBuffer(buffer) = &surface.image else {
        panic!("{name}: not handed over as a CVPixelBuffer");
    };
    let decoder = frame
        .io_surface()
        .and_then(|surface| surface.pixel_buffer())
        .expect("the decoder's CVPixelBuffer");
    assert!(
        std::ptr::from_ref(&**buffer) == std::ptr::from_ref(&**decoder),
        "{name}: not the decoder's own buffer"
    );
}

/// The first `count` frames of `name` decoded by `VideoToolbox`, each drawn as it comes, against the same frames (by
/// timestamp) decoded in software by a second player playing alongside. Comparing as they come keeps only the few
/// frames one player is ahead by.
fn draws_like_software(name: &str, count: usize) {
    let (mut software, mut tested) = (
        open(name, Decoding::Software),
        open(name, Decoding::Hardware),
    );
    let (mut theirs, mut ours) = (
        HashMap::<Duration, Vec<u8>>::new(),
        HashMap::<Duration, Vec<u8>>::new(),
    );
    let (mut seen, mut compared, mut worst) = (0, 0, (0.0f64, 0, 0));
    let mut compare = |pts: Duration, ours: &[u8], theirs: &[u8]| {
        compared += 1;
        for channel in 0..3 {
            let (max, mean, p999) = diff_stats(ours, theirs, 4, channel);
            // The same renderer and shader draw both, from bit-exact decoded samples: every pixel within 3 levels.
            assert!(
                max <= 3,
                "{name} at {pts:?}, channel {channel}: mean {mean}, p99.9 {p999}, max {max}"
            );
            worst = (worst.0.max(mean), worst.1.max(p999), worst.2.max(max));
        }
    };
    let mut renderer = MetalHeadlessRenderer::new().expect("a Metal device");
    let deadline = Instant::now() + Duration::from_secs(120);
    while seen < count {
        assert!(
            Instant::now() < deadline,
            "{name}: {seen} of {count} frames after 120 s"
        );
        let mut idle = true;
        if let Some(frame) = software.poll().expect("frames convert") {
            idle = false;
            let drawn = draw(&mut renderer, &frame);
            match ours.remove(&frame.pts) {
                Some(ours) => compare(frame.pts, &ours, &drawn),
                None => drop(theirs.insert(frame.pts, drawn)),
            }
        }
        if let Some(frame) = tested.poll().expect("frames convert") {
            idle = false;
            seen += 1;
            assert_zero_copy(name, &frame);
            let drawn = draw(&mut renderer, &frame);
            match theirs.remove(&frame.pts) {
                Some(theirs) => compare(frame.pts, &drawn, &theirs),
                None => drop(ours.insert(frame.pts, drawn)),
            }
        }
        // A frame one player skipped never finds its pair: forget those over a second behind.
        let latest = software.position().min(tested.position());
        theirs.retain(|&pts, _| pts + Duration::from_secs(1) >= latest);
        ours.retain(|&pts, _| pts + Duration::from_secs(1) >= latest);
        if idle {
            // A 250 Hz display's repaint interval; the wait is bounded by the deadline above.
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    let path = tested
        .decode_path()
        .expect("an open player knows its decoder")
        .path;
    assert!(
        matches!(&path, DecodePath::Hardware { backend } if backend.ends_with("apple")),
        "{name}: {path:?}"
    );
    assert_eq!(
        software.decode_path().map(|p| p.path),
        Some(DecodePath::Software)
    );
    eprintln!(
        "{name}: {compared} of {count} frames compared with software; worst mean {:.4}, worst p99.9 {}, largest \
         difference {}",
        worst.0, worst.1, worst.2
    );
    // Both players skip a frame now and then while the test draws; most must be common to both.
    assert!(
        compared >= count * 2 / 3,
        "{name}: only {compared} of {count} frames in common"
    );
}

#[test]
#[ignore = "needs VideoToolbox and the reference media"]
fn videotoolbox_h264_draws_like_software() {
    draws_like_software(H264, 150);
}

#[test]
#[ignore = "needs VideoToolbox and the reference media"]
fn videotoolbox_4k_hevc_draws_like_software() {
    draws_like_software(UHD_HEVC, 60);
}

#[test]
#[ignore = "needs VideoToolbox with HEVC Main 10 and the reference media"]
fn videotoolbox_10bit_hevc_draws_like_software() {
    draws_like_software(HEVC_10BIT, 60);
}

/// A frame keeps its `CVPixelBuffer` after its player is gone: GPUI can still draw it, and it matches what it drew
/// while the player played.
#[test]
#[ignore = "needs VideoToolbox and the reference media"]
fn a_videotoolbox_frame_outlives_its_player() {
    let mut player = open(H264, Decoding::Hardware);
    let deadline = Instant::now() + Duration::from_secs(30);
    let frame = loop {
        assert!(Instant::now() < deadline, "no frame after 30 s");
        if let Some(frame) = player.poll().expect("frames convert") {
            break frame;
        }
        std::thread::sleep(Duration::from_millis(4));
    };
    assert_zero_copy(H264, &frame);
    let mut renderer = MetalHeadlessRenderer::new().expect("a Metal device");
    let before = draw(&mut renderer, &frame);
    drop(player);
    let after = draw(&mut renderer, &frame);
    assert_eq!(
        before, after,
        "the frame changed after its player was dropped"
    );
}
