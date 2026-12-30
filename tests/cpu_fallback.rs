//! A zero-copy player whose dmabuf frames the renderer refuses switches to CPU frames (`Player::use_cpu_frames`,
//! what `VideoView` does when the window's `GpuSpecs::supports_dmabuf_video` goes false) and plays on.
//!
//! Its own test binary: GPUI picks its headless GPU once per process, and this test needs one that refuses Intel's
//! VA-API frames (NVK, GPUI's default GPU on a machine with an NVIDIA card), while `zero_copy` needs the Intel one.

#![cfg(all(target_os = "linux", feature = "hwdec"))]

mod common;

use std::time::{Duration, Instant};

use common::{H264, diff_stats, draw, media};
use gpui_video::{Decoding, Player, Source, State, VideoFrame};

/// Polls `player` (a 250 Hz display's repaints) until it hands out a frame.
fn next_frame(player: &mut Player, what: &str) -> VideoFrame {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "no {what} in 30 s; state {:?}",
            player.state()
        );
        if let Some(frame) = player.poll().expect("frames convert") {
            return frame;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Whether anything was drawn: the renderer clears to opaque black, and the clip has no black frames.
fn drew_something(bgra: &[u8]) -> bool {
    bgra.as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[..3].iter().any(|&c| c > 32))
}

/// Draws `frame` and the frame at its time decoded in software; their largest difference per colour channel,
/// failing past 3 levels.
fn largest_difference_from_software(frame: &VideoFrame) -> [u8; 3] {
    let ours = draw(
        frame.to_surface().expect("converts"),
        frame.width,
        frame.height,
    )
    .expect("a GPU");
    assert!(drew_something(&ours), "the CPU frame drew nothing");
    let mut software = Player::open_with(
        &Source::Path(media(H264)),
        Some(frame.pts),
        None,
        Decoding::Software,
    )
    .expect("valid source");
    // lumina's seeks are exact: the first frame is the one at the start time.
    software.set_muted(true);
    software.play();
    let theirs = next_frame(&mut software, "software frame");
    assert_eq!(
        (theirs.pts, theirs.width, theirs.height),
        (frame.pts, frame.width, frame.height)
    );
    let theirs = draw(
        theirs.to_surface().expect("converts"),
        theirs.width,
        theirs.height,
    )
    .expect("a GPU");
    let mut largest = [0; 3];
    for (channel, largest) in largest.iter_mut().enumerate() {
        let (max, mean, p999) = diff_stats(&ours, &theirs, 4, channel);
        *largest = max;
        assert!(
            max <= 3,
            "at {:?}, channel {channel}: mean {mean}, p99.9 {p999}, max {max}",
            frame.pts
        );
    }
    largest
}

#[test]
#[ignore = "needs VA-API and a Vulkan GPU that refuses its dmabufs (GPUI's default here: NVK)"]
fn a_refused_zero_copy_player_comes_back_as_cpu_frames() {
    const NAME: &str = "a_refused_zero_copy_player_comes_back_as_cpu_frames";
    // The suite's `GPUI_DEVICE_ID` names the GPU that imports (see zero_copy.rs): run again on GPUI's default.
    if std::env::var_os("GPUI_DEVICE_ID").is_some() {
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([NAME, "--exact", "--ignored", "--nocapture"])
            .env_remove("GPUI_DEVICE_ID")
            .status()
            .expect("the test binary runs");
        assert!(status.success(), "{NAME} failed on GPUI's default GPU");
        return;
    }
    let mut player = Player::open_with(
        &Source::Path(media(H264)),
        None,
        None,
        Decoding::HardwareZeroCopy,
    )
    .expect("valid source");
    player.set_muted(true);
    player.play();

    // A second in, a dmabuf frame with no CPU copy, which this renderer can't import: it draws nothing.
    let mut refused = next_frame(&mut player, "dmabuf frame");
    while refused.pts < Duration::from_secs(1) {
        refused = next_frame(&mut player, "dmabuf frame");
    }
    assert!(
        refused.dmabuf().is_some() && refused.planes().is_none(),
        "not a dmabuf-only frame"
    );
    let drawn = draw(
        refused.to_surface().expect("converts"),
        refused.width,
        refused.height,
    )
    .expect("a GPU");
    assert!(
        !drew_something(&drawn),
        "the renderer drew the dmabuf frame: this test needs a GPU that refuses VA-API's frames"
    );
    let refused_at = refused.pts;
    drop(refused);

    // What the view does once GPUI reports the refusal (shortcut: GPUI reports it through a window's `gpu_specs`
    // only, which no headless renderer has, so the drawn picture stands for it; read the flag once GPUI exposes it).
    player.use_cpu_frames();
    assert_eq!(player.decoding(), Decoding::Hardware);

    // Thirty frames on: CPU frames, never from before the refusal, the player playing.
    let (mut last, mut first) = (refused_at, None);
    let mut frame = None;
    for _ in 0..30 {
        let next = next_frame(&mut player, "CPU frame after the switch");
        assert!(
            next.dmabuf().is_none() && next.planes().is_some(),
            "a dmabuf frame after the switch, at {:?}",
            next.pts
        );
        assert!(
            next.pts >= last,
            "position went back: {:?} after {last:?} (refused at {refused_at:?})",
            next.pts
        );
        assert_eq!(player.state(), State::Playing, "at {:?}", next.pts);
        last = next.pts;
        first.get_or_insert(next.pts);
        frame = Some(next);
    }
    let frame = frame.expect("thirty frames");
    assert!(
        player.position() >= refused_at + Duration::from_millis(500),
        "30 frames after {refused_at:?}, at {:?}",
        player.position()
    );

    // The last of them draws as the same frame decoded in software does, every pixel within 3 levels.
    let largest = largest_difference_from_software(&frame);
    eprintln!(
        "refused at {refused_at:?}; CPU frames from {first:?} to {last:?}; at {last:?} largest difference from \
         software per channel {largest:?}"
    );
}
