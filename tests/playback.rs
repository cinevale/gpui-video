//! Playback against the reference media (failing when it isn't downloaded).

mod common;

use std::time::{Duration, Instant};

use common::{H264, HEVC, MKV, ffprobe_cues, media, open_muted, poll_until};
use gpui_video::convert::{Colour, Matrix, Range};
use gpui_video::{Player, Source, State};

const OPEN: Duration = Duration::from_secs(15);

#[test]
fn opens_paused_with_ffprobes_duration_and_tracks() {
    let mut player = open_muted(H264);
    poll_until(&mut player, OPEN, "the file to open", |p, _| {
        p.state() != State::Opening
    });
    assert_eq!(player.state(), State::Paused);
    assert_eq!(player.dimensions(), Some((1920, 1080)));
    let duration = player.duration().expect("a file has a duration");
    if let Some(probed) = common::ffprobe_duration(&media(H264)) {
        let diff = duration.abs_diff(probed);
        assert!(
            diff <= Duration::from_millis(100),
            "lumina {duration:?}, ffprobe {probed:?}"
        );
    }
    // The cut keeps both of the release's audio tracks (MP3 stereo, AC-3 5.1).
    let tracks = player.audio_tracks();
    assert_eq!(tracks.len(), 2, "{tracks:?}");
    let second = tracks[1].index;
    player.select_audio_track(second).expect("listed track");
}

/// Switching the audio track reaches the decoder: with an audio device, lumina publishes the new selection only
/// after its audio decoder opened the new stream (frame_queue.rs:1189-1197), and playback goes on from there.
#[test]
fn switching_audio_tracks_changes_the_decoded_stream() {
    let mut player = open_muted(MKV);
    player.play();
    poll_until(&mut player, OPEN, "playing", |p, frames| {
        frames.len() > 5 && p.audio_tracks().len() == 2
    });
    let (first, second) = (
        player.audio_tracks()[0].index,
        player.audio_tracks()[1].index,
    );
    assert_ne!(player.selected_audio_track(), Some(second));
    player.select_audio_track(second).expect("listed track");
    poll_until(&mut player, OPEN, "the AC-3 track decoding", |p, _| {
        p.selected_audio_track() == Some(second)
    });
    let at = player.position();
    poll_until(&mut player, OPEN, "playback after the switch", |p, _| {
        p.position() > at + Duration::from_secs(1)
    });
    player.select_audio_track(first).expect("listed track");
    poll_until(&mut player, OPEN, "back to the MP3 track", |p, _| {
        p.selected_audio_track() == Some(first)
    });
    assert!(player.select_audio_track(99).is_err());
}

#[test]
fn frames_arrive_in_order_with_colour() {
    let mut player = open_muted(H264);
    player.play();
    let frames = poll_until(&mut player, OPEN, "30 frames", |_, frames| {
        frames.len() >= 30
    });
    assert!(
        frames.windows(2).all(|w| w[0].pts < w[1].pts),
        "pts not increasing"
    );
    let frame = &frames[29];
    assert_eq!((frame.width, frame.height), (1920, 1080));
    // The release is untagged, so 1080 lines means the BT.709 limited guess.
    assert_eq!(frame.colour, Colour::guess(1080));
    assert_eq!(
        (frame.colour.matrix, frame.colour.range),
        (Matrix::Bt709, Range::Limited)
    );
    let surface = frame.to_surface().expect("CPU frame");
    #[allow(irrefutable_let_patterns, reason = "PixelBuffer exists on macOS only")]
    let gpui::VideoImage::Cpu(planes) = &surface.image else {
        unreachable!("software decoding gives CPU frames")
    };
    assert_eq!(planes.y().len(), 1920 * 1080);
    assert!(
        planes.y().iter().any(|&b| b != planes.y()[0]),
        "a uniform frame"
    );
}

#[test]
fn hevc_plays() {
    let mut player = open_muted(HEVC);
    player.play();
    let frames = poll_until(&mut player, OPEN, "30 HEVC frames", |_, frames| {
        frames.len() >= 30
    });
    assert!(frames.windows(2).all(|w| w[0].pts < w[1].pts));
    frames[29].to_surface().expect("CPU frame");
    // A file with no sound: the position follows the frames (lumina's own clock read 0.8 s after 6 s here).
    assert_eq!(player.position(), frames[29].pts);
}

/// Regression: a clip without sound ran ~330 ms ahead of the wall clock after every play (lumina hands such frames
/// out early; `Player::due` has the details), which a 2 s window saw as playing 16% fast. Two stretches with a
/// pause between, since each play re-anchored lumina's pacing.
#[test]
fn a_silent_clip_plays_in_real_time() {
    let mut player = open_muted(HEVC);
    for stretch in 0..2 {
        player.play();
        let mut start = None;
        let frames = poll_until(&mut player, OPEN, "2 s of playback", |_, frames| {
            let Some(first) = frames.first() else {
                return false;
            };
            let (at, _) = *start.get_or_insert((Instant::now(), first.pts));
            at.elapsed() >= Duration::from_secs(2)
        });
        let (at, first) = start.expect("a first frame");
        let wall = at.elapsed();
        let media = frames.last().expect("frames").pts.saturating_sub(first);
        eprintln!("stretch {stretch}: {media:?} of media in {wall:?}");
        // Two frames at 30 fps, plus the 4 ms poll. Only ahead is checked: behind is decoding falling behind
        // under load (the other tests in this binary run at the same time), not this bug.
        assert!(
            media <= wall + Duration::from_millis(70),
            "stretch {stretch}: {media:?} of media in {wall:?} of wall time"
        );
        player.pause();
    }
}

/// `poll_at` picks the frame due when the repaint reaches the screen, not when it runs: with the display time held
/// 200 ms after the first frame's, the player stops at the frame ffprobe lists at or before then, however long the
/// polling goes on. A silent clip, so our clock (not lumina's audio clock) decides.
#[test]
fn poll_at_picks_the_frame_due_at_the_display_time() {
    let path = media(HEVC);
    let Some(cues) = ffprobe_cues(&path, "v:0") else {
        return;
    };
    let mut player = Player::open(&Source::Path(path), None, None).expect("valid source");
    player.play();
    let start = Instant::now();
    let first = poll_at_until(&mut player, start, |_| true);
    let shown_at = start + Duration::from_millis(200);
    let media_then = first.as_secs_f64() + 0.2;
    // ffprobe prints microseconds: a frame exactly due counts as due.
    let due = cues
        .iter()
        .map(|&(pts, _)| pts)
        .filter(|&pts| pts <= media_then + 1e-6)
        .fold(f64::MIN, f64::max);
    let reached = |pts: Duration| (pts.as_secs_f64() - due).abs() < 1e-3;
    let shown = poll_at_until(&mut player, shown_at, |pts| {
        assert!(
            pts.as_secs_f64() <= due + 1e-3,
            "{pts:?} shown for {media_then:.3} s, where {due:.3} s is due"
        );
        reached(pts)
    });
    assert!(reached(shown));
    // Wall time passes the display time; the frames due by then must not come out for it.
    let mut frames = Vec::new();
    while Instant::now() < shown_at + Duration::from_millis(300) {
        frames.extend(player.poll_at(shown_at).expect("frames convert"));
        std::thread::sleep(Duration::from_millis(4));
    }
    let late: Vec<_> = frames.iter().map(|f| f.pts).collect();
    assert!(
        late.is_empty(),
        "frames not due at the display time: {late:?}"
    );
}

/// With sound, `poll_at` picks the frame lumina's audio clock reaches at the display time, not now: the frames a
/// display 15 vsyncs ahead (60 Hz, 250 ms) asks for come out within half that time, up to the frame ffprobe lists
/// at or before then. Bounds: the poll before the reference frame got nothing, so the clock was before its pts then;
/// the poll that got it, at or after.
#[test]
fn a_clip_with_sound_picks_frames_for_the_display_time() {
    const LEAD: Duration = Duration::from_micros(15 * 16_667);
    let path = media(H264);
    let Some(cues) = ffprobe_cues(&path, "v:0") else {
        return;
    };
    let mut player = Player::open(&Source::Path(path), None, None).expect("valid source");
    player.set_muted(true);
    player.play();
    // The audio clock runs once sound has played a while (lumina holds the first frame up to 500 ms): play 1 s.
    let first = poll_at_until(&mut player, Instant::now(), |_| true);
    let (deadline, mut before) = (Instant::now() + OPEN, Instant::now());
    let (reference, after) = loop {
        let polled = Instant::now();
        match player.poll().expect("frames convert") {
            Some(frame) if frame.pts >= first + Duration::from_secs(1) => {
                break (frame.pts, polled);
            }
            Some(_) => {}
            None => before = polled,
        }
        assert!(
            polled < deadline,
            "timed out playing 1 s; state {:?}",
            player.state()
        );
        std::thread::sleep(Duration::from_millis(4));
    };
    let shown_at = after + LEAD;
    // ffprobe prints microseconds: a frame exactly due counts as due.
    let due_by = |media: f64| {
        cues.iter()
            .map(|&(pts, _)| pts)
            .filter(|&pts| pts <= media + 1e-6)
            .fold(f64::MIN, f64::max)
    };
    let low = due_by(reference.as_secs_f64() + LEAD.as_secs_f64());
    let high = due_by(reference.as_secs_f64() + (shown_at - before).as_secs_f64());
    let mut seen = Vec::new();
    while seen.last().is_none_or(|&pts| pts < low - 1e-3) {
        assert!(
            Instant::now() < after + LEAD / 2,
            "frames for {LEAD:?} ahead didn't come out ahead of time: {seen:?} after {reference:?}, {low:.3} s due"
        );
        seen.extend(
            player
                .poll_at(shown_at)
                .expect("frames convert")
                .map(|f| f.pts.as_secs_f64()),
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(
        seen.iter().all(|&pts| pts <= high + 1e-3),
        "frames past the display time ({high:.3} s due at most): {seen:?}"
    );
}

/// Polls with display time `at` until a frame satisfies `done` (every frame passes through it), failing after
/// `OPEN`. Returns that frame's pts.
fn poll_at_until(
    player: &mut Player,
    at: Instant,
    mut done: impl FnMut(Duration) -> bool,
) -> Duration {
    let deadline = Instant::now() + OPEN;
    loop {
        if let Some(frame) = player.poll_at(at).expect("frames convert")
            && done(frame.pts)
        {
            return frame.pts;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a frame; state {:?}",
            player.state()
        );
        // The interval a 250 Hz display would repaint at; the wait itself is on frames, bounded by the deadline.
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Regression: with sound, playback stalled in Buffering about 15% before the end (25.5 s into this 30 s clip).
/// lumina's audio worker outran the device and its ring dropped sound, so the sound ran out early and its clock
/// stopped; and once the sound (30.0 s) ended before the picture (30.066 s), the last frames never came due. The
/// last 10 s, played to the end: it must end, on time, with the last frame (the pts ffprobe lists last).
#[test]
fn a_clip_with_sound_plays_to_its_end_in_real_time() {
    let path = media(H264);
    let Some(out) = common::run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            path.to_str().expect("UTF-8 media path"),
        ],
    ) else {
        return;
    };
    let probed_last = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| line.trim_end_matches(',').parse::<f64>().ok())
        .fold(0.0, f64::max);
    let mut player = Player::open(&Source::Path(path), Some(Duration::from_secs(20)), None)
        .expect("valid source");
    player.set_muted(true);
    player.play();
    let opened = Instant::now();
    // When each frame arrived (s since open) and its pts (s).
    let mut seen: Vec<(f64, f64)> = Vec::new();
    poll_until(
        &mut player,
        Duration::from_secs(25),
        "the end",
        |p, frames| {
            if let Some(frame) = frames.get(seen.len()) {
                seen.push((opened.elapsed().as_secs_f64(), frame.pts.as_secs_f64()));
            }
            p.state() == State::Ended
        },
    );
    let (first, last) = (seen[0].1, seen[seen.len() - 1].1);
    assert!(
        (last - probed_last).abs() < 0.001,
        "last frame {last}, ffprobe's last pts {probed_last}"
    );
    // The pace, fitted over the frames a second in and later (lumina holds the first frame up to 500 ms while its
    // audio clock starts): least squares, so one late frame doesn't decide it.
    let steady: Vec<_> = seen.iter().filter(|(_, pts)| *pts >= first + 1.0).collect();
    #[allow(clippy::cast_precision_loss, reason = "a few hundred frames")]
    let n = steady.len() as f64;
    let (mw, mp) = (
        steady.iter().map(|s| s.0).sum::<f64>() / n,
        steady.iter().map(|s| s.1).sum::<f64>() / n,
    );
    let pace = steady.iter().map(|s| (s.0 - mw) * (s.1 - mp)).sum::<f64>()
        / steady.iter().map(|s| (s.0 - mw).powi(2)).sum::<f64>();
    eprintln!("pace {pace:.4} over {n} frames, last frame {last}, ffprobe's last {probed_last}");
    assert!((pace - 1.0).abs() < 0.01, "played at {pace:.4}x");
}

/// Regression: lumina seeks asynchronously, so a frame decoded before the seek reached its decode thread could be
/// handed out after it: the preview frame at 0 s, with a 10 s start, when its decode thread was still in its
/// metadata wait (frame_queue.rs:633-676, where commands wait). Three players at once make that wait likelier.
/// lumina's seeks are exact, so no frame after a seek may be earlier than its target.
#[test]
fn no_frame_from_before_a_seek() {
    let path = media(H264);
    let start = Duration::from_secs(10);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let mut player = Player::open(&Source::Path(path.clone()), Some(start), None)
                    .expect("valid source");
                player.set_muted(true);
                player.play();
                let frames = poll_until(&mut player, OPEN, "a first frame", |_, f| !f.is_empty());
                assert!(
                    frames[0].pts + Duration::from_millis(1) >= start,
                    "first frame at {:?}",
                    frames[0].pts
                );
                for target in [20, 5, 25, 1] {
                    let target = Duration::from_secs(target);
                    player.seek(target);
                    let frames = poll_until(&mut player, OPEN, "a frame after the seek", |_, f| {
                        !f.is_empty()
                    });
                    assert!(
                        frames[0].pts + Duration::from_millis(1) >= target,
                        "seek to {target:?}: first frame at {:?}",
                        frames[0].pts
                    );
                }
            });
        }
    });
}

#[test]
fn seek_lands_near_the_target() {
    let mut player = open_muted(H264);
    player.play();
    poll_until(&mut player, OPEN, "a first frame", |_, frames| {
        !frames.is_empty()
    });
    let target = Duration::from_secs(15);
    player.seek(target);
    let frames = poll_until(
        &mut player,
        Duration::from_secs(5),
        "a frame after the seek",
        |_, frames| {
            frames
                .last()
                .is_some_and(|f| f.pts >= target.saturating_sub(Duration::from_secs(1)))
        },
    );
    let landed = frames.last().expect("waited for it").pts;
    assert!(
        landed <= target + Duration::from_millis(1500),
        "landed at {landed:?}"
    );
    assert!(
        player.position() >= target.saturating_sub(Duration::from_secs(1)),
        "position {:?}",
        player.position()
    );
}

/// After playing, then pausing, a seek shows its frame while still paused (the Cinevale player's seek bar): lumina's
/// scheduler, paused, hands out frames only on its stopped clock, so the frame from the new position never came
/// out until play.
#[test]
fn a_seek_while_paused_after_playing_shows_its_frame() {
    let mut player = open_muted(H264);
    player.play();
    poll_until(&mut player, OPEN, "playing", |p, frames| {
        frames.len() > 10 && p.position() > Duration::from_millis(500)
    });
    player.pause();
    poll_until(&mut player, Duration::from_secs(5), "paused", |p, _| {
        p.state() == State::Paused
    });
    let target = Duration::from_secs(20);
    player.seek(target);
    let frames = poll_until(
        &mut player,
        Duration::from_secs(5),
        "the seek's frame, still paused",
        |_, frames| {
            frames
                .last()
                .is_some_and(|f| f.pts >= target.saturating_sub(Duration::from_millis(100)))
        },
    );
    let shown = frames.last().expect("waited for it").pts;
    assert!(
        shown <= target + Duration::from_millis(500),
        "showed {shown:?}"
    );
    assert_eq!(
        player.state(),
        State::Paused,
        "the seek didn't start playback"
    );
    // Play goes on from there.
    player.play();
    let frames = poll_until(
        &mut player,
        Duration::from_secs(5),
        "playing on",
        |_, frames| frames.len() > 10,
    );
    let last = frames.last().expect("waited for them").pts;
    assert!(
        last > target && last < target + Duration::from_secs(3),
        "played on at {last:?}"
    );
}

#[test]
fn start_and_end_bound_playback() {
    let path = media(H264);
    let (start, end) = (Duration::from_secs(10), Duration::from_secs(11));
    let mut player =
        Player::open(&Source::Path(path), Some(start), Some(end)).expect("valid range");
    player.set_muted(true);
    player.play();
    let frames = poll_until(&mut player, OPEN, "the end of the range", |p, _| {
        p.state() == State::Ended
    });
    let first = frames.first().expect("frames in the range").pts;
    assert!(
        first >= start.saturating_sub(Duration::from_secs(1)),
        "first frame at {first:?}"
    );
    assert!(frames.iter().all(|f| f.pts < end), "a frame past the end");
}

/// Regression: lumina kept handing out frames while paused, most visibly before its audio clock had started (the
/// first frames after play; under load that's later), so a pause right after a frame was followed by up to four
/// more. Paused twice: on the first frame, then a few frames in.
#[test]
fn pause_stops_the_clock() {
    let mut player = open_muted(H264);
    for frames_before in [1, 5] {
        player.play();
        poll_until(&mut player, OPEN, "playback", |_, frames| {
            frames.len() >= frames_before
        });
        player.pause();
        assert_eq!(player.state(), State::Paused);
        let paused_at = player.position();
        // Watch for half a second: no frame after the pause and no movement of the clock.
        let watch = Instant::now();
        let frames = poll_until(
            &mut player,
            Duration::from_secs(2),
            "the watch to end",
            |_, _| watch.elapsed() >= Duration::from_millis(500),
        );
        let pts: Vec<_> = frames.iter().map(|f| f.pts).collect();
        assert!(
            pts.is_empty(),
            "paused at {paused_at:?}, then frames {pts:?}"
        );
        assert_eq!(player.position(), paused_at);
        player.play();
        poll_until(
            &mut player,
            Duration::from_secs(5),
            "playback to resume",
            |p, _| p.position() > paused_at,
        );
    }
}

#[test]
fn broken_files_fail_without_hanging() {
    let path = media(H264);
    let dir = std::env::temp_dir().join(format!("gpui-video-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    // A copy cut to its first megabyte (the index is at the end), and bytes that aren't video at all.
    let mut head = std::fs::read(&path).expect("reference file");
    head.truncate(1 << 20);
    let truncated = dir.join("truncated.mp4");
    std::fs::write(&truncated, &head).expect("write");
    let garbage = dir.join("garbage.mp4");
    std::fs::write(&garbage, b"not a video ".repeat(10_000)).expect("write");
    let missing = dir.join("missing.mp4");

    for file in [&truncated, &garbage, &missing] {
        let mut player =
            Player::open(&Source::Path(file.clone()), None, None).expect("opens lazily");
        player.play();
        poll_until(&mut player, OPEN, "a failure", |p, _| {
            matches!(p.state(), State::Failed(_))
        });
        let State::Failed(why) = player.state() else {
            unreachable!()
        };
        eprintln!("{}: {why}", file.display());
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// Regression (lumina's decode loop): a seek made after the decoder had reached the end of the stream, while its
/// last frames were still showing, decoded nothing, and the player stayed in Buffering for good (found by the
/// integration soak: a 4K player stuck after seeking from 9.9 s).
#[test]
fn a_seek_after_the_decoder_reached_the_end_plays_again() {
    let path = media(HEVC);
    let mut player = Player::open(&Source::Path(path), Some(Duration::from_secs(9)), None)
        .expect("valid source");
    player.play();
    // The clip's last frame is at 9.967 s: by 9.9 s the decoder has read the whole file.
    poll_until(&mut player, OPEN, "9.9 s", |p, _| {
        p.position() >= Duration::from_millis(9_900)
    });
    assert_ne!(player.state(), State::Ended);
    player.seek(Duration::from_secs(5));
    let frames = poll_until(&mut player, OPEN, "a frame after the seek", |_, frames| {
        !frames.is_empty()
    });
    assert_eq!(frames[0].pts, Duration::from_secs(5));
    assert_eq!(player.state(), State::Playing);
}

/// Volume goes above full, as VLC's does, up to `MAX_VOLUME`.
#[test]
fn volume_goes_above_full_up_to_the_most() {
    let mut player = open_muted(H264);
    player.set_volume(150);
    assert_eq!(player.volume(), 150);
    player.set_volume(10_000);
    assert_eq!(player.volume(), gpui_video::MAX_VOLUME);
    assert_eq!(gpui_video::MAX_VOLUME, 200);
}

/// How far the picture shown is ahead of the time played, once settled (about zero without a delay), with an audio
/// delay of `delay_ms`.
fn picture_lead(delay_ms: i64) -> f64 {
    let mut player = open_muted(H264);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    player.set_audio_delay(delay_ms);
    assert_eq!(player.audio_delay(), delay_ms);
    player.play();
    poll_until(&mut player, OPEN, "the first frame", |_, frames| {
        !frames.is_empty()
    });
    let started = std::time::Instant::now();
    let frames = poll_until(
        &mut player,
        Duration::from_secs(10),
        "4 s of playing",
        |_, _| started.elapsed() >= Duration::from_secs(4),
    );
    let shown = frames.last().expect("frames while playing").pts;
    let lead = shown.as_secs_f64() - started.elapsed().as_secs_f64();
    eprintln!("audio delay {delay_ms} ms: the picture {lead:+.3} s ahead of the time played");
    lead
}

#[test]
fn sound_later_holds_the_sound_back_and_the_picture_keeps_time() {
    // The sound waits 2 s (silence first): the picture plays on in real time, never stalled by it. Alternate runs
    // without the delay measure the baseline.
    let (without, with) = (picture_lead(0), picture_lead(2000));
    assert!(
        (with - without).abs() < 0.25,
        "the picture kept time: {without:.2} s without, {with:.2} s with"
    );
}

#[test]
fn sound_earlier_holds_the_picture_back_by_the_delay() {
    let (without, with) = (picture_lead(0), picture_lead(-1000));
    let moved = with - without;
    assert!(
        (-1.25..-0.75).contains(&moved),
        "1 s behind: {without:.2} s without, {with:.2} s with"
    );
}

#[test]
fn the_equalizer_reaches_the_sound_and_playback_runs_on_with_it() {
    let mut player = open_muted(H264);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    assert_eq!(player.equalizer(), None, "off by default");
    let rock = gpui_video::EQ_PRESETS
        .iter()
        .find(|(name, _)| *name == "Rock")
        .map(|(_, eq)| *eq)
        .expect("VLC's Rock preset");
    player.set_equalizer(Some(rock));
    assert_eq!(player.equalizer(), Some(rock));
    player.play();
    let started = std::time::Instant::now();
    let frames = poll_until(
        &mut player,
        Duration::from_secs(10),
        "2 s of playing",
        |_, _| started.elapsed() >= Duration::from_secs(2),
    );
    assert!(frames.last().expect("frames").pts >= Duration::from_millis(1500));
    player.set_equalizer(None);
    assert_eq!(player.equalizer(), None);
}

/// Regression: a speed set while the player was still opening (the app reopening a video on another audio device at
/// 4x) was dropped by lumina, which has no threads to give it to yet: playback ran at 1x while the app showed 4x.
#[test]
fn a_speed_set_while_opening_is_kept_once_open() {
    let mut player = open_muted(H264);
    player.set_speed(4.0).expect("a valid speed");
    assert!((player.speed() - 4.0).abs() < f32::EPSILON, "said at once");
    player.play();
    poll_until(&mut player, OPEN, "the first frame", |_, frames| {
        !frames.is_empty()
    });
    assert!((player.speed() - 4.0).abs() < f32::EPSILON, "and once open");
    let (from, started) = (player.position(), std::time::Instant::now());
    poll_until(
        &mut player,
        Duration::from_secs(10),
        "2 s of playing",
        |_, _| started.elapsed() >= Duration::from_secs(2),
    );
    let rate =
        player.position().saturating_sub(from).as_secs_f64() / started.elapsed().as_secs_f64();
    eprintln!("played at {rate:.2}x");
    assert!(rate > 3.0, "played at {rate:.2}x, not 4x");
}
