//! Recording (mpv's `stream-record`) against the reference media: a finished file is whole and playable, and a
//! recording killed mid-way never leaves a file that looks complete. Fails without the media; skipped without ffprobe.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{MKV, media, open_muted, poll_until, run_tool};
use gpui_video::{PlayerError, RecordError, Recorded};

const OPEN: Duration = Duration::from_secs(20);
/// Set to a path, this test binary's `child_records_until_killed` records into it (for the kill test).
const CHILD_ENV: &str = "GPUI_VIDEO_RECORD_CHILD";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gpui-video-rec-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn part(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.part", path.display()))
}

/// (duration in seconds, stream kinds) of a file as ffprobe reads it; `None` without ffprobe.
fn probe(path: &Path) -> Option<(f64, String)> {
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "csv=p=0",
            path.to_str().expect("UTF-8"),
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let duration = lines.pop()?.parse().ok()?;
    Some((duration, lines.join(",")))
}

/// Plays the MKV from 5 s, just before its keyframe at 5.733 s: a recording started here catches that keyframe
/// (recordings start at the first keyframe at or after the press; this clip's are 3 to 8 s apart).
fn play_before_a_keyframe(player: &mut gpui_video::Player) {
    player.play();
    poll_until(player, OPEN, "playing", |_, frames| frames.len() > 3);
    player.seek(Duration::from_secs(5));
    poll_until(player, OPEN, "playing from 5 s", |p, frames| {
        frames
            .last()
            .is_some_and(|f| f.pts >= Duration::from_secs(5))
            && p.position() < Duration::from_millis(5_600)
    });
}

/// (first, last) packet time in seconds of the stream `select` ("v:0") by ffprobe; `None` without ffprobe.
fn span(path: &Path, select: &str) -> Option<(f64, f64)> {
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            select,
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            path.to_str()?,
        ],
    )?;
    let times: Vec<f64> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    let first = times.iter().copied().fold(f64::INFINITY, f64::min);
    let last = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (first.is_finite() && last.is_finite()).then_some((first, last))
}

#[test]
fn a_recording_is_finished_whole_with_every_stream() {
    let mut player = open_muted(MKV);
    let dir = scratch("whole");
    let path = dir.join("recording.mkv");
    play_before_a_keyframe(&mut player);
    player.start_recording(&path).expect("recording starts");
    assert!(player.recording());
    let from = player.position();
    poll_until(&mut player, OPEN, "past the keyframe", |p, _| {
        p.position() > from + Duration::from_secs(3)
    });
    let watched = player.position().saturating_sub(from);
    let finished = player.stop_recording().expect("finished");
    let Some(Recorded::Saved {
        path: written,
        length,
    }) = finished
    else {
        panic!("a recording: {finished:?}");
    };
    assert_eq!(written, path);
    // From the first keyframe after the press to the playhead at the stop: never more than what watched.
    assert!(
        length <= watched + Duration::from_millis(100),
        "{length:?} recorded, {watched:?} watched"
    );
    assert!(!player.recording());
    assert!(!part(&path).exists(), "the .part file was renamed");
    let Some((duration, streams)) = probe(&path) else {
        return;
    };
    eprintln!("recorded {duration:.2} s: {streams}");
    // The picture runs as long as the recording says, and not past the stop; the sound starts with it (a muxer
    // stores sound ahead of the picture: those packets are kept until the first keyframe). The container's own
    // length is a subtitle's end, which may run past the stop.
    let _ = duration;
    if let (Some((v0, v1)), Some((a0, _))) = (span(&path, "v:0"), span(&path, "a:0")) {
        let picture = v1 - v0;
        assert!(
            (picture - length.as_secs_f64()).abs() < 0.2,
            "{picture} s of picture, {length:?} recorded"
        );
        assert!(
            picture <= watched.as_secs_f64() + 0.1,
            "{picture} s of picture, {watched:?} watched"
        );
        assert!(
            (a0 - v0).abs() < 0.1,
            "sound from {a0} s, picture from {v0} s"
        );
    }
    assert_eq!(streams, "video,audio,audio,subtitle,subtitle");
    // Nothing recording: stopping again is a no-op, and a container we don't write is refused.
    assert_eq!(player.stop_recording().expect("nothing to stop"), None);
    let refused = player.start_recording(&dir.join("recording.txt"));
    assert!(
        matches!(refused, Err(PlayerError::Record(RecordError::Format))),
        "{refused:?}"
    );
    // A container that can't hold a stream (MP4 and the SRT track) fails, leaving nothing behind.
    let mp4 = dir.join("recording.mp4");
    player.start_recording(&mp4).expect("started");
    // Long enough for the writer to have opened the source and refused the header.
    let at = player.position();
    poll_until(&mut player, OPEN, "half a second more", |p, _| {
        p.position() > at + Duration::from_millis(500)
    });
    let failed = player.stop_recording();
    assert!(
        matches!(failed, Err(PlayerError::Record(RecordError::Write(_)))),
        "{failed:?}"
    );
    assert!(!mp4.exists() && !part(&mp4).exists());
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// `take_recording` stops the writer at once and hands back a finish that runs on another thread (the app's UI
/// thread never waits for the trailer and the sync).
#[test]
fn a_taken_recording_finishes_on_another_thread() {
    fn send<T: Send>(_: &T) {}
    let mut player = open_muted(MKV);
    let dir = scratch("take");
    let path = dir.join("recording.mkv");
    play_before_a_keyframe(&mut player);
    player.start_recording(&path).expect("recording starts");
    let from = player.position();
    poll_until(&mut player, OPEN, "past the keyframe", |p, _| {
        p.position() > from + Duration::from_secs(2)
    });
    let finish = player.take_recording().expect("a recording to take");
    send(&finish);
    assert!(!player.recording(), "the player isn't recording any more");
    assert!(player.take_recording().is_none(), "taken once");
    let finished = std::thread::spawn(move || finish.wait())
        .join()
        .expect("the thread ran")
        .expect("finished");
    assert!(
        matches!(&finished, Recorded::Saved { path: p, .. } if *p == path),
        "{finished:?}"
    );
    assert!(path.exists() && !part(&path).exists(), "renamed into place");
    if let Some((duration, _)) = probe(&path) {
        assert!(duration >= 1.0, "{duration} s");
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// Paused, nothing past the playhead is written: stopped before a keyframe at or after the press came, the
/// recording caught nothing, and no file is left (the C++ app kept a header-only file, then removed it by size).
#[test]
fn a_recording_stopped_before_a_keyframe_leaves_nothing() {
    let mut player = open_muted(MKV);
    let dir = scratch("nothing");
    let path = dir.join("recording.mkv");
    player.play();
    poll_until(&mut player, OPEN, "playing", |p, frames| {
        frames.len() > 3 && p.position() > Duration::from_millis(500)
    });
    player.pause();
    poll_until(&mut player, OPEN, "paused", |p, _| {
        p.state() == gpui_video::State::Paused
    });
    player.start_recording(&path).expect("recording starts");
    let finished = player
        .take_recording()
        .expect("recording")
        .wait()
        .expect("finished");
    assert_eq!(finished, Recorded::Nothing);
    assert!(!path.exists() && !part(&path).exists(), "no file left");
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn dropping_the_player_finishes_the_recording() {
    let mut player = open_muted(MKV);
    let dir = scratch("drop");
    // Matroska: the MKV's SRT and ASS tracks don't fit in MP4, whose muxer refuses them (the recording fails).
    let path = dir.join("recording.mkv");
    play_before_a_keyframe(&mut player);
    player.start_recording(&path).expect("recording starts");
    let from = player.position();
    poll_until(&mut player, OPEN, "past the keyframe", |p, _| {
        p.position() > from + Duration::from_secs(2)
    });
    drop(player);
    assert!(path.exists() && !part(&path).exists());
    if let Some((duration, _)) = probe(&path) {
        assert!(duration >= 1.0, "{duration} s");
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// Run by `a_killed_recording_never_looks_complete` in a child process: records until killed.
#[test]
#[ignore = "run as a child process by a_killed_recording_never_looks_complete"]
fn child_records_until_killed() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let mut player = open_muted(MKV);
    player.play();
    player
        .start_recording(Path::new(&path))
        .expect("recording starts");
    poll_until(
        &mut player,
        Duration::from_secs(60),
        "being killed",
        |_, _| false,
    );
}

#[test]
fn a_killed_recording_never_looks_complete() {
    // Fails here, not in the child, without the media.
    media(MKV);
    let dir = scratch("kill");
    let path = dir.join("recording.mkv");
    let mut child = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "child_records_until_killed", "--ignored"])
        .env(CHILD_ENV, &path)
        .spawn()
        .expect("child test process");
    // Wait on the file, not a fixed time: killed once it holds some recorded data.
    let deadline = Instant::now() + OPEN;
    while std::fs::metadata(part(&path)).map_or(0, |m| m.len()) < 100_000 {
        assert!(Instant::now() < deadline, "the child never recorded");
        assert!(
            child.try_wait().expect("child state").is_none(),
            "the child exited"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().expect("SIGKILL");
    child.wait().expect("reaped");
    assert!(!path.exists(), "a killed recording took the finished name");
    assert!(part(&path).exists(), "the partial data stays as .part");

    // The next recording to the same name replaces the stale .part and finishes whole.
    let mut player = open_muted(MKV);
    play_before_a_keyframe(&mut player);
    player.start_recording(&path).expect("recording starts");
    let from = player.position();
    poll_until(&mut player, OPEN, "past the keyframe", |p, _| {
        p.position() > from + Duration::from_secs(2)
    });
    player.stop_recording().expect("finished");
    assert!(path.exists() && !part(&path).exists());
    if let Some((duration, _)) = probe(&path) {
        assert!(duration >= 1.0, "{duration} s");
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}
