//! Scrubbing: while the seek bar is dragged the picture follows on keyframes (fast), and the release is exact.

mod common;

use std::time::Duration;

use common::{poll_until, run_tool};
use gpui_video::{Player, Source};

#[test]
fn a_keyframe_seek_shows_the_keyframe_and_the_release_the_exact_frame() {
    let dir = std::env::temp_dir().join(format!("gpui-video-scrub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let clip = dir.join("keys.mp4");
    let Some(_) = run_tool(
        "ffmpeg",
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=320x240:r=25:d=8",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-keyint_min",
            "25",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            clip.to_str().expect("utf-8"),
        ],
    ) else {
        return;
    };
    let mut player = Player::open(&Source::Path(clip.clone()), None, None).expect("valid");
    player.set_muted(true);
    poll_until(
        &mut player,
        Duration::from_secs(20),
        "the first frame",
        |_, f| !f.is_empty(),
    );
    player.pause();
    let shown = |player: &mut Player, what: &str| {
        let frames = poll_until(player, Duration::from_secs(10), what, |_, f| !f.is_empty());
        frames[0].pts
    };
    player.seek_keyframe(Duration::from_millis(5_600));
    assert_eq!(
        shown(&mut player, "the keyframe"),
        Duration::from_secs(5),
        "the keyframe before the place"
    );
    player.seek_keyframe(Duration::from_millis(3_300));
    assert_eq!(
        shown(&mut player, "the next keyframe"),
        Duration::from_secs(3)
    );
    player.seek(Duration::from_millis(3_300));
    assert_eq!(
        shown(&mut player, "the exact frame"),
        Duration::from_millis(3_320),
        "the frame at the place"
    );
    std::fs::remove_dir_all(dir).ok();
}
