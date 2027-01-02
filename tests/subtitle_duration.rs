//! Subtitle duration (VLC's subtitle duration filter): text cues stay longer by a time, by a factor, or by the length
//! of their words, on both tracks, from the next picture. Cue files written here over the H.264 reference clip
//! (failing without the media, as the other subtitle tests); the timing rules themselves are unit- and
//! property-tested in `src/subtitle_timing.rs`.

mod common;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{H264, media, poll_until};
use gpui_video::{Player, Source, SubtitleDuration, SubtitleImages};

const OPEN: Duration = Duration::from_secs(20);
const DISPLAY: (u32, u32) = (1280, 720);
const LOADED: Duration = Duration::from_secs(5);

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("gpui-video-duration-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Short cues: 300 ms at 2 s ("Hi"), at 4 s (ten five-letter words, 3630 ms to read), at 6 s.
fn short_cues(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        "1\n00:00:02,000 --> 00:00:02,300\nHi\n\n\
         2\n00:00:04,000 --> 00:00:04,300\nwords words words words words words words words words words\n\n\
         3\n00:00:06,000 --> 00:00:06,300\nThree\n\n",
    )
    .expect("write");
    path
}

fn opened() -> Player {
    let mut player = Player::open(&Source::Path(media(H264)), None, None).expect("a valid source");
    player.set_muted(true);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    player
}

/// Seeks (paused) to `at` s and waits up to `wait` for `done`; what shows then.
fn at(
    player: &mut Player,
    at: f64,
    wait: Duration,
    done: impl Fn(&SubtitleImages) -> bool,
) -> SubtitleImages {
    player.pause();
    player.seek(Duration::from_secs_f64(at));
    let deadline = Instant::now() + wait;
    loop {
        player.poll().expect("frames convert");
        let shown = player.subtitles(DISPLAY);
        // The picture for the sought time, and the state wanted (or the time's up).
        let there = player.position() >= Duration::from_secs_f64(at);
        if there && (done(&shown) || Instant::now() >= deadline) {
            return shown;
        }
        assert!(Instant::now() < deadline + OPEN, "never got to {at} s");
        // A 250 Hz display's repaint interval; the wait is on state, bounded by the deadline.
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Whether the primary shows at `t` s, the cues being read already (so what doesn't show at once won't).
fn shows(player: &mut Player, t: f64) -> bool {
    at(player, t, Duration::ZERO, |_| true).primary.is_some()
}

/// Opens with `short_cues` as the primary, read once (the first cue shown).
fn with_short_cues(dir: &Path) -> Player {
    let mut player = opened();
    player
        .add_subtitle(&short_cues(dir, "short.srt"))
        .expect("a subtitle file");
    assert!(
        at(&mut player, 2.1, LOADED, |s| s.primary.is_some())
            .primary
            .is_some(),
        "read"
    );
    player
}

#[test]
fn longer_times_two_keeps_a_cue_twice_as_long_and_applies_to_the_picture_shown() {
    let dir = scratch("times");
    let mut player = with_short_cues(&dir);
    assert_eq!(player.subtitle_duration(), SubtitleDuration::Normal);
    assert!(!shows(&mut player, 2.45), "Normal: over at 2.3 s");
    // Paused on the same picture: the new mode shows at once.
    player.set_subtitle_duration(SubtitleDuration::LongerTimes { factor: 2.0 });
    assert!(
        player.subtitles(DISPLAY).primary.is_some(),
        "×2: to 2.6 s less 0.1"
    );
    assert!(!shows(&mut player, 2.55), "the 0.1 s trim: over at 2.5 s");
    player.set_subtitle_duration(SubtitleDuration::Normal);
    assert!(
        player.subtitles(DISPLAY).primary.is_none(),
        "back to Normal at once"
    );
    assert!(shows(&mut player, 2.1), "and the file's times again");
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn longer_by_one_second() {
    let dir = scratch("plus");
    let mut player = with_short_cues(&dir);
    assert!(!shows(&mut player, 3.1));
    player.set_subtitle_duration(SubtitleDuration::LongerBy { ms: 1000 });
    assert!(shows(&mut player, 3.1), "+1 s: to 3.3 s");
    // 3.3 s is under a second before the next cue (4 s): VLC's rule fills the gap, to 4 s less the 0.1 s trim.
    assert!(shows(&mut player, 3.85), "the gap to the next cue filled");
    assert!(!shows(&mut player, 3.95), "the trim before the next cue");
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn by_length_of_text_uses_the_word_rank() {
    let dir = scratch("text");
    let mut player = with_short_cues(&dir);
    player.set_subtitle_duration(SubtitleDuration::ByText { factor: 1.0 });
    // "Hi": 300 ms, less the trim: over by 2.2 s.
    assert!(!shows(&mut player, 2.25));
    // Ten five-letter words: 3630 ms from 4 s; the next cue (6 s) overlaps it by over a second, so it stays.
    assert!(shows(&mut player, 5.5), "a long line stays while it's read");
    player.set_subtitle_duration(SubtitleDuration::ByText { factor: 2.0 });
    assert!(shows(&mut player, 2.45), "Hi ×2: 600 ms");
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn the_duration_applies_to_the_secondary_too() {
    let dir = scratch("secondary");
    let mut player = opened();
    let second = player
        .add_subtitle(&short_cues(&dir, "second.srt"))
        .expect("a file");
    player
        .add_subtitle(&short_cues(&dir, "first.srt"))
        .expect("a file");
    player
        .select_secondary_subtitle_track(Some(second))
        .expect("the secondary");
    let both = |s: &SubtitleImages| s.primary.is_some() && s.secondary.is_some();
    assert!(both(&at(&mut player, 2.1, LOADED, both)), "both read");
    player.set_subtitle_duration(SubtitleDuration::LongerTimes { factor: 2.0 });
    assert!(
        both(&at(&mut player, 2.45, Duration::ZERO, |_| true)),
        "both stay longer"
    );
    // A secondary chosen later gets the mode too.
    player.select_secondary_subtitle_track(None).expect("off");
    player
        .select_secondary_subtitle_track(Some(second))
        .expect("again");
    assert!(
        both(&at(&mut player, 2.45, LOADED, both)),
        "the new reader's cues stay longer"
    );
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

/// Retimed while playing through many cues: each still shows (libass is given the cues around the position again as
/// playback moves on).
#[test]
fn retimed_cues_keep_showing_as_playback_moves_on() {
    let dir = scratch("moving");
    let path = dir.join("many.srt");
    let mut body = String::new();
    for i in 0..25u32 {
        // A 200 ms cue every 1.2 s from 0.5 s.
        let a = 500 + i * 1200;
        let t = |ms: u32| format!("00:00:{:02},{:03}", ms / 1000, ms % 1000);
        writeln!(body, "{}\n{} --> {}\nCue {i}\n", i + 1, t(a), t(a + 200)).expect("to a string");
    }
    std::fs::write(&path, body).expect("write");
    let mut player = opened();
    player.add_subtitle(&path).expect("a file");
    player.set_subtitle_duration(SubtitleDuration::LongerTimes { factor: 3.0 });
    // ×3: each to 600 ms less the trim, so 500 ms; checked 350 ms into each, at seeks across the whole file.
    for i in [0u32, 5, 12, 20, 24] {
        let t = f64::from(500 + i * 1200 + 350) / 1000.0;
        let shown = at(&mut player, t, LOADED, |s| s.primary.is_some());
        assert!(shown.primary.is_some(), "cue {i} at {t} s");
    }
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}
