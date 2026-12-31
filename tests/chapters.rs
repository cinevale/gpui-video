//! Chapters, the frame rate, and stepping a frame at a time.

mod common;

use std::time::Duration;

use common::{H264, media, open_muted, poll_until, run_tool};
use gpui_video::{Player, Source, State};

const OPEN: Duration = Duration::from_secs(15);

#[test]
fn chapters_are_read_with_their_starts_and_titles() {
    let dir = std::env::temp_dir().join(format!("gpui-video-chapters-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let meta = dir.join("chapters.txt");
    std::fs::write(
        &meta,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=4000\ntitle=Opening\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=10000\ntitle=The Meadow\n",
    )
    .expect("write metadata");
    let out = dir.join("chaptered.mkv");
    let source = media(H264);
    let made = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            &source.display().to_string(),
            "-i",
            &meta.display().to_string(),
            "-map_metadata",
            "1",
            "-map_chapters",
            "1",
            "-t",
            "10",
            "-c",
            "copy",
            &out.display().to_string(),
        ],
    );
    if made.is_none() {
        return;
    }
    let mut player = Player::open(&Source::Path(out), None, None).expect("valid source");
    player.set_muted(true);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    let chapters = player.chapters();
    let starts: Vec<u64> = chapters
        .iter()
        .map(|c| u64::try_from(c.start.as_millis()).unwrap_or(u64::MAX))
        .collect();
    let titles: Vec<Option<&str>> = chapters.iter().map(|c| c.title.as_deref()).collect();
    assert_eq!(starts, [0, 4000]);
    assert_eq!(titles, [Some("Opening"), Some("The Meadow")]);
    drop(player);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_file_without_chapters_has_none() {
    let mut player = open_muted(H264);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    assert_eq!(player.chapters(), Vec::new());
}

#[test]
fn stepping_shows_the_next_frames_one_at_a_time_paused() {
    let mut player = open_muted(H264);
    player.play();
    poll_until(&mut player, OPEN, "playing", |p, frames| {
        frames.len() > 5 && p.position() > Duration::from_millis(300)
    });
    player.pause();
    poll_until(&mut player, Duration::from_secs(5), "paused", |p, _| {
        p.state() == State::Paused
    });
    let fps = player
        .frame_rate()
        .expect("the reference file's frame rate");
    assert!(player.muted());
    assert!((23.0..=61.0).contains(&fps), "{fps}");
    let frame = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut last = player.current_frame().expect("a frame shows").pts;
    for step in 0..5 {
        assert!(player.step_frame());
        let frames = poll_until(
            &mut player,
            Duration::from_secs(5),
            "the next frame",
            |_, frames| frames.last().is_some_and(|f| f.pts > last),
        );
        let shown = frames.last().expect("waited for it").pts;
        // One frame on, give or take timestamp rounding: never a keyframe's jump.
        assert!(
            shown <= last + frame + frame / 2,
            "step {step}: {last:?} → {shown:?} (a frame is {frame:?})"
        );
        assert_eq!(player.state(), State::Paused, "stepping keeps it paused");
        last = shown;
    }
    // The sound is as it was (muted here), not left as the step set it.
    assert!(player.muted());
    player.set_muted(false);
    assert!(player.step_frame());
    poll_until(
        &mut player,
        Duration::from_secs(5),
        "one more",
        |_, frames| frames.last().is_some_and(|f| f.pts > last),
    );
    assert!(!player.muted(), "unmuted again after the step");
}
