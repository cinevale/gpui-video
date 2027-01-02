//! Previous frame (`Player::step_back`): each step shows the frame before, paused, checked against the frame times
//! ffprobe reads from the file (an independent source), on clips made here with ffmpeg (skipped without it).

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{poll_until, run_tool};
use gpui_video::{Player, Source, State, StepBack};

const OPEN: Duration = Duration::from_secs(20);
const STEP: Duration = Duration::from_secs(10);

/// A folder of its own for one test's clips (removed by the test when it ends well).
fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gpui-video-step-back-{}-{test}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    dir
}

/// A 10 s, 30 fps clip with a keyframe every 2 s (60 frames); `None` without ffmpeg.
fn clip_30fps(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("frames-30fps-gop2s.mp4");
    let out_s = out.to_str().expect("a UTF-8 path");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30",
            "-t",
            "10",
            "-c:v",
            "libx264",
            "-g",
            "60",
            "-keyint_min",
            "60",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            out_s,
        ],
    )?;
    Some(out)
}

/// Variable frame rate: 2 s at 24 fps then 2 s at 60 fps, timestamps kept as they are; `None` without ffmpeg.
fn clip_vfr(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("frames-vfr.mkv");
    let out_s = out.to_str().expect("a UTF-8 path");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=60:duration=2",
            "-filter_complex",
            "[0][1]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-fps_mode",
            "vfr",
            "-c:v",
            "libx264",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            out_s,
        ],
    )?;
    Some(out)
}

/// Every video frame's pts, from ffprobe, in presentation order.
fn frame_times(path: &Path) -> Vec<Duration> {
    let csv = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=pts_time",
            "-of",
            "csv=p=0",
            path.to_str().expect("a UTF-8 path"),
        ],
    )
    .expect("ffprobe ran once ffmpeg did");
    let mut times: Vec<Duration> = String::from_utf8_lossy(&csv)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .filter_map(|s| Duration::try_from_secs_f64(s).ok())
        .collect();
    times.sort();
    times
}

fn open(path: &Path) -> Player {
    let mut player =
        Player::open(&Source::Path(path.to_owned()), None, None).expect("valid source");
    player.set_muted(true);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    player
}

/// Seeks to `to` and waits for its frame.
fn at(player: &mut Player, to: Duration) -> Duration {
    player.pause();
    player.seek(to);
    let frames = poll_until(player, STEP, "the sought frame", |_, f| {
        f.last().is_some_and(|f| f.pts + ms(1) >= to)
    });
    frames.last().expect("waited for it").pts
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// One step back, waiting for the frame it shows.
fn back(player: &mut Player, from: Duration) -> Duration {
    assert_eq!(
        player.step_back(),
        StepBack::Moved,
        "a step back from {from:?}"
    );
    let frames = poll_until(player, STEP, "the previous frame", |p, f| {
        f.last().is_some_and(|f| f.pts < from) && p.state() == State::Paused
    });
    frames.last().expect("waited for it").pts
}

fn close_to(a: Duration, b: Duration) -> bool {
    a.abs_diff(b) <= ms(1)
}

#[test]
fn stepping_back_shows_the_previous_frames_one_at_a_time_paused() {
    let dir = scratch("five");
    let Some(clip) = clip_30fps(&dir) else { return };
    let times = frame_times(&clip);
    assert_eq!(times.len(), 300, "the clip has 300 frames");
    let mut player = open(&clip);
    let mut shown = at(&mut player, times[100]);
    assert!(close_to(shown, times[100]), "{shown:?} vs {:?}", times[100]);
    for want in (95..100).rev() {
        shown = back(&mut player, shown);
        assert!(
            close_to(shown, times[want]),
            "frame {want}: shown {shown:?}, ffprobe {:?}",
            times[want]
        );
        assert_eq!(player.state(), State::Paused);
        assert_eq!(player.take_step_back_result(), Some(StepBack::Moved));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stepping_back_crosses_a_keyframe() {
    let dir = scratch("keyframe");
    let Some(clip) = clip_30fps(&dir) else { return };
    let times = frame_times(&clip);
    let mut player = open(&clip);
    // Frame 60 is a keyframe (one every 60): 61 → 60 → 59, the last from the group before.
    let mut shown = at(&mut player, times[61]);
    for want in [60, 59] {
        shown = back(&mut player, shown);
        assert!(
            close_to(shown, times[want]),
            "frame {want}: shown {shown:?}, ffprobe {:?}",
            times[want]
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stepping_back_at_the_first_frame_says_so() {
    let dir = scratch("first");
    let Some(clip) = clip_30fps(&dir) else { return };
    let times = frame_times(&clip);
    let mut player = open(&clip);
    let shown = at(&mut player, times[0]);
    assert!(close_to(shown, times[0]));
    assert_eq!(player.step_back(), StepBack::AtStart);
    // One frame in: one step back to the first, then the start.
    let shown = at(&mut player, times[1]);
    let first = back(&mut player, shown);
    assert!(close_to(first, times[0]), "{first:?}");
    assert_eq!(player.step_back(), StepBack::AtStart);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stepping_back_with_a_variable_frame_rate_lands_on_each_frame() {
    let dir = scratch("vfr");
    let Some(clip) = clip_vfr(&dir) else { return };
    let times = frame_times(&clip);
    // 48 frames at 24 fps, then 120 at 60 fps.
    assert!(times.len() >= 160, "{} frames", times.len());
    let mut player = open(&clip);
    // From inside the 60 fps part back across the change into the 24 fps part: the frame length changes on the way.
    let start = 52;
    let mut shown = at(&mut player, times[start]);
    for want in (44..start).rev() {
        shown = back(&mut player, shown);
        assert!(
            close_to(shown, times[want]),
            "frame {want}: shown {shown:?}, ffprobe {:?}",
            times[want]
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_seek_during_a_step_back_wins() {
    let dir = scratch("overtaken");
    let Some(clip) = clip_30fps(&dir) else { return };
    let times = frame_times(&clip);
    let mut player = open(&clip);
    let shown = at(&mut player, times[150]);
    assert_eq!(player.step_back(), StepBack::Moved);
    player.seek(times[240]);
    let frames = poll_until(&mut player, STEP, "the later seek's frame", |_, f| {
        f.last().is_some_and(|f| close_to(f.pts, times[240]))
    });
    assert!(
        frames.iter().all(|f| f.pts >= shown),
        "no frame from the step back after the seek"
    );
    assert_eq!(
        player.take_step_back_result(),
        None,
        "the step back was cancelled, not finished"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stepping_back_while_playing_pauses_first() {
    let dir = scratch("playing");
    let Some(clip) = clip_30fps(&dir) else { return };
    let mut player = open(&clip);
    player.play();
    poll_until(&mut player, OPEN, "playing a while", |p, f| {
        f.len() > 10 && p.position() > ms(500)
    });
    let from = player.position();
    let shown = back(&mut player, from);
    assert!(shown < from);
    assert_eq!(player.state(), State::Paused);
    let _ = std::fs::remove_dir_all(dir);
}

/// How long one step back takes (from `step_back` to the frame shown), median and worst of 20, by keyframe distance
/// and decoder. A measurement, not a check: run with `--ignored --nocapture`, numbers go in the PR.
#[cfg(feature = "hwdec")]
#[test]
#[ignore = "a measurement, printed: run by hand"]
fn measure_step_back_time() {
    use gpui_video::Decoding;
    let dir = scratch("measure");
    let Some(gop2) = clip_30fps(&dir) else { return };
    let gop10 = dir.join("frames-30fps-gop10s.mp4");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1920x1080:rate=30",
            "-t",
            "12",
            "-c:v",
            "libx264",
            "-g",
            "300",
            "-keyint_min",
            "300",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            gop10.to_str().expect("a UTF-8 path"),
        ],
    )
    .expect("ffmpeg made the first clip");
    let uhd = common::media(common::UHD_HEVC);
    for (name, clip, from) in [
        (
            "320x180 H.264, keyframe every 2 s",
            gop2.as_path(),
            Duration::from_millis(3_900),
        ),
        (
            "1080p H.264, keyframe every 10 s",
            gop10.as_path(),
            Duration::from_millis(9_900),
        ),
        (
            "2160p HEVC reference",
            uhd.as_path(),
            Duration::from_millis(8_000),
        ),
    ] {
        for decoding in [Decoding::Software, Decoding::Hardware] {
            let mut player =
                Player::open_with(&Source::Path(clip.to_owned()), None, None, decoding)
                    .expect("opens");
            player.set_muted(true);
            poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
            let mut shown = at(&mut player, from);
            let mut took = Vec::new();
            for _ in 0..20 {
                let t = std::time::Instant::now();
                shown = back(&mut player, shown);
                took.push(t.elapsed());
            }
            took.sort();
            println!(
                "{name}, {decoding:?}: median {:?}, worst {:?}",
                took[took.len() / 2],
                took.last().expect("20 steps")
            );
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Hardware decoding lands on the same frames (the seek's discard applies to both decoders).
#[cfg(feature = "hwdec")]
#[test]
fn stepping_back_with_hardware_decoding_lands_on_each_frame() {
    let dir = scratch("hardware");
    let Some(clip) = clip_30fps(&dir) else { return };
    let times = frame_times(&clip);
    let mut player = Player::open_with(
        &Source::Path(clip.clone()),
        None,
        None,
        gpui_video::Decoding::Hardware,
    )
    .expect("opens");
    player.set_muted(true);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    let mut shown = at(&mut player, times[121]);
    for want in (116..121).rev() {
        shown = back(&mut player, shown);
        assert!(
            close_to(shown, times[want]),
            "frame {want}: shown {shown:?}, ffprobe {:?}",
            times[want]
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
