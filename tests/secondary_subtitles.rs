//! A secondary subtitle track (VLC's secondary subtitles): a second track shown with the primary, just above it by
//! default or at the top, with its own delay; never the primary's own track. Cue files written here over the H.264
//! reference clip (failing without the media, as the other subtitle tests).

mod common;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{H264, media, poll_until};
use gpui_video::{
    Player, PlayerError, SecondaryPlace, Source, SubtitleError, SubtitleImage, SubtitleImages,
};

const OPEN: Duration = Duration::from_secs(20);
const DISPLAY: (u32, u32) = (1280, 720);
/// Long enough for a reader thread to start and decode its first cues.
const LOADED: Duration = Duration::from_secs(5);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gpui-video-secondary-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// An SRT file of `cues` (start s, end s, text) in `dir`.
fn srt(dir: &Path, name: &str, cues: &[(u32, u32, &str)]) -> PathBuf {
    let t = |s: u32| format!("00:00:{s:02},000");
    let mut body = String::new();
    for (i, (a, b, text)) in cues.iter().enumerate() {
        writeln!(body, "{}\n{} --> {}\n{text}\n", i + 1, t(*a), t(*b)).expect("to a string");
    }
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write");
    path
}

/// The H.264 clip with `en` as the primary and `fr` as the secondary; their ids.
fn two_tracks(en: &Path, fr: &Path) -> (Player, u32, u32) {
    let mut player = Player::open(&Source::Path(media(H264)), None, None).expect("a valid source");
    player.set_muted(true);
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    let fr_id = player.add_subtitle(fr).expect("a subtitle file");
    let en_id = player.add_subtitle(en).expect("a subtitle file");
    player
        .select_secondary_subtitle_track(Some(fr_id))
        .expect("the secondary");
    (player, en_id, fr_id)
}

/// Seeks (paused) to `at` s and waits up to `wait` for `done` to hold for the subtitles shown; what was shown last.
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
        if done(&shown) || Instant::now() >= deadline {
            return shown;
        }
        // A 250 Hz display's repaint interval; the wait is on state, bounded by the deadline.
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn both(s: &SubtitleImages) -> bool {
    s.primary.is_some() && s.secondary.is_some()
}

/// The first and last rows of `image`'s canvas with a drawn pixel.
fn drawn_rows(image: &SubtitleImage) -> (u32, u32) {
    let width = image.width as usize;
    let rows: Vec<u32> = image
        .bgra
        .chunks(4)
        .enumerate()
        .filter(|(_, p)| p[3] > 0)
        .map(|(i, _)| u32::try_from(i / width).expect("small") + image.y)
        .collect();
    (
        *rows.iter().min().expect("something drawn"),
        *rows.iter().max().expect("something drawn"),
    )
}

#[test]
fn a_secondary_track_shows_just_above_a_two_line_primary_by_default() {
    let dir = scratch("above");
    let en = srt(&dir, "en.srt", &[(1, 6, "EN 1\nand a second line")]);
    let fr = srt(&dir, "fr.srt", &[(1, 6, "FR 1")]);
    let (mut player, en_id, fr_id) = two_tracks(&en, &fr);
    assert_eq!(player.selected_subtitle_track(), Some(en_id));
    assert_eq!(player.selected_secondary_subtitle_track(), Some(fr_id));
    assert_eq!(
        player.secondary_subtitle_place(),
        SecondaryPlace::AbovePrimary
    );
    let shown = at(&mut player, 3.0, LOADED, both);
    let (primary, secondary) = (shown.primary.expect("EN"), shown.secondary.expect("FR"));
    let (primary_top, primary_bottom) = drawn_rows(&primary);
    let (secondary_top, secondary_bottom) = drawn_rows(&secondary);
    assert!(
        secondary_bottom < primary_top,
        "FR ({secondary_top}..{secondary_bottom}) above EN ({primary_top}..{primary_bottom})"
    );
    assert!(
        primary_top - secondary_bottom < 30,
        "just above: {} rows between",
        primary_top - secondary_bottom
    );
    assert!(secondary_top > DISPLAY.1 / 2, "both in the bottom half");
    assert_eq!(secondary.canvas, DISPLAY);
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn top_puts_the_secondary_at_the_top() {
    let dir = scratch("top");
    let en = srt(&dir, "en.srt", &[(1, 6, "EN 1")]);
    let fr = srt(&dir, "fr.srt", &[(1, 6, "FR 1")]);
    let (mut player, _, _) = two_tracks(&en, &fr);
    player.set_secondary_subtitle_place(SecondaryPlace::Top);
    let shown = at(&mut player, 3.0, LOADED, both);
    let (primary_top, _) = drawn_rows(&shown.primary.expect("EN"));
    let (_, secondary_bottom) = drawn_rows(&shown.secondary.expect("FR"));
    assert!(
        secondary_bottom < DISPLAY.1 / 3,
        "FR in the top third: {secondary_bottom}"
    );
    assert!(
        primary_top > DISPLAY.1 * 2 / 3,
        "EN in the bottom third: {primary_top}"
    );
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_secondary_alone_shows_where_the_primary_would() {
    let dir = scratch("alone");
    let en = srt(&dir, "en.srt", &[(1, 6, "EN 1")]);
    let fr = srt(&dir, "fr.srt", &[(1, 6, "FR 1")]);
    let (mut player, _, _) = two_tracks(&en, &fr);
    player.select_subtitle_track(None).expect("primary off");
    let shown = at(&mut player, 3.0, LOADED, |s| s.secondary.is_some());
    assert_eq!(shown.primary, None);
    let (_, bottom) = drawn_rows(&shown.secondary.expect("FR"));
    assert!(bottom > DISPLAY.1 * 9 / 10, "at the bottom: {bottom}");
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn the_same_track_cannot_be_both_and_the_newest_choice_wins() {
    let dir = scratch("same");
    let en = srt(&dir, "en.srt", &[(1, 6, "EN 1")]);
    let fr = srt(&dir, "fr.srt", &[(1, 6, "FR 1")]);
    let (mut player, en_id, fr_id) = two_tracks(&en, &fr);
    assert_eq!(
        player.select_secondary_subtitle_track(Some(en_id)),
        Err(PlayerError::Subtitle(SubtitleError::SameTrack(en_id)))
    );
    assert_eq!(
        player.selected_secondary_subtitle_track(),
        Some(fr_id),
        "unchanged"
    );
    assert_eq!(
        player.select_secondary_subtitle_track(Some(999)),
        Err(PlayerError::Subtitle(SubtitleError::NoSuchTrack(999)))
    );
    // Picking the secondary's track as the primary moves it there.
    player
        .select_subtitle_track(Some(fr_id))
        .expect("FR as the primary");
    assert_eq!(player.selected_secondary_subtitle_track(), None);
    let shown = at(&mut player, 3.0, LOADED, |s| s.primary.is_some());
    assert!(shown.primary.is_some() && shown.secondary.is_none());
    player
        .select_secondary_subtitle_track(Some(en_id))
        .expect("EN as the secondary now");
    player.select_secondary_subtitle_track(None).expect("off");
    assert_eq!(player.selected_secondary_subtitle_track(), None);
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn the_secondary_delay_is_its_own() {
    let dir = scratch("delay");
    let en = srt(&dir, "en.srt", &[(3, 4, "EN 1")]);
    let fr = srt(&dir, "fr.srt", &[(3, 4, "FR 1")]);
    let (mut player, _, _) = two_tracks(&en, &fr);
    assert!(
        both(&at(&mut player, 3.5, LOADED, both)),
        "both in their time"
    );
    player.set_secondary_subtitle_delay(2000);
    assert_eq!(player.secondary_subtitle_delay(), 2000);
    assert_eq!(player.subtitle_delay(), 0, "the primary's unchanged");
    // The cues are read now: what doesn't show at once won't.
    let shown = at(&mut player, 3.5, Duration::ZERO, |_| true);
    assert!(
        shown.primary.is_some() && shown.secondary.is_none(),
        "FR 2 s later: not yet"
    );
    let shown = at(&mut player, 5.5, LOADED, |s| s.secondary.is_some());
    assert!(
        shown.secondary.is_some() && shown.primary.is_none(),
        "FR at 5.5 s, EN over"
    );
    player.set_secondary_subtitle_delay(i64::MIN);
    assert_eq!(
        player.secondary_subtitle_delay(),
        -gpui_video::MAX_SUBTITLE_DELAY_MS,
        "capped"
    );
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn both_follow_a_seek() {
    let dir = scratch("seek");
    let en = srt(&dir, "en.srt", &[(1, 3, "EN 1"), (6, 8, "EN 2 is longer")]);
    let fr = srt(&dir, "fr.srt", &[(1, 3, "FR 1"), (6, 8, "FR 2 is longer")]);
    let (mut player, _, _) = two_tracks(&en, &fr);
    let first = at(&mut player, 2.0, LOADED, both);
    assert!(both(&first));
    let between = at(&mut player, 4.5, LOADED, |s| {
        s.primary.is_none() && s.secondary.is_none()
    });
    assert_eq!(
        between,
        SubtitleImages::default(),
        "nothing between the cues"
    );
    let second = at(&mut player, 7.0, LOADED, both);
    let (a, b) = (
        first.secondary.expect("FR 1"),
        second.secondary.expect("FR 2"),
    );
    assert!(
        b.width > a.width,
        "the new, longer cue: {} vs {} px",
        b.width,
        a.width
    );
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn an_unchanged_secondary_comes_back_with_the_same_pixels() {
    let dir = scratch("same-pixels");
    let en = srt(&dir, "en.srt", &[(1, 6, "EN 1")]);
    let fr = srt(&dir, "fr.srt", &[(1, 6, "FR 1")]);
    let (mut player, _, _) = two_tracks(&en, &fr);
    let one = at(&mut player, 3.0, LOADED, both).secondary.expect("FR");
    let two = player.subtitles(DISPLAY).secondary.expect("FR");
    // The view uploads a new picture only for new pixels.
    assert!(std::sync::Arc::ptr_eq(&one.bgra, &two.bgra));
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

/// A hostile secondary (100,000 cues) doesn't hold up the primary: its cues still show in their times.
#[test]
fn a_huge_secondary_does_not_stall_the_primary() {
    let dir = scratch("huge");
    let en = srt(&dir, "en.srt", &[(2, 3, "EN 1"), (5, 6, "EN 2")]);
    let fr = dir.join("fr.srt");
    let mut body = String::new();
    for i in 0..100_000u32 {
        let (s, ms) = (i / 100, (i % 100) * 10);
        writeln!(
            body,
            "{}
00:{:02}:{:02},{ms:03} --> 00:{:02}:{:02},{:03}
FR {i}
",
            i + 1,
            s / 60,
            s % 60,
            s / 60,
            s % 60,
            ms + 9
        )
        .expect("to a string");
    }
    std::fs::write(&fr, body).expect("write");
    let (mut player, _, _) = two_tracks(&en, &fr);
    for (t, shows) in [(2.5, true), (4.0, false), (5.5, true)] {
        let shown = at(&mut player, t, LOADED, |s| s.primary.is_some() == shows);
        assert_eq!(shown.primary.is_some(), shows, "EN at {t} s");
    }
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

/// What a secondary track costs: the time to draw both tracks' images for a 4K display at each cue change, and the
/// process's memory, with one track and with two. A measurement, not a check: run with `--ignored --nocapture`.
#[test]
#[ignore = "a measurement, printed: run by hand"]
fn measure_a_secondary_at_4k() {
    let dir = scratch("measure");
    // A new cue every 250 ms for 10 s, on both tracks.
    let cues = |lang: &str| {
        let mut body = String::new();
        for i in 0..40u32 {
            let (a, b) = (i * 250, i * 250 + 249);
            writeln!(
                body,
                "{}\n00:00:{:02},{:03} --> 00:00:{:02},{:03}\n{lang} {i}: a line of subtitle text\n",
                i + 1,
                a / 1000,
                a % 1000,
                b / 1000,
                b % 1000
            )
            .expect("to a string");
        }
        let path = dir.join(format!("{lang}.srt"));
        std::fs::write(&path, body).expect("write");
        path
    };
    let (en, fr) = (cues("EN"), cues("FR"));
    let rss = || {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
            / 1024
    };
    for secondary in [false, true] {
        let (mut player, _, _) = two_tracks(&en, &fr);
        if !secondary {
            player.select_secondary_subtitle_track(None).expect("off");
        }
        let display = (3840, 2160);
        let mut took = Vec::new();
        for i in 0..40u32 {
            player.pause();
            player.seek(Duration::from_millis(u64::from(i * 250 + 100)));
            // Wait (on state) for this cue's images, then time a fresh draw for a new size (nothing cached).
            let deadline = Instant::now() + LOADED;
            while player.subtitles(display).primary.is_none() && Instant::now() < deadline {
                player.poll().expect("frames convert");
                std::thread::sleep(Duration::from_millis(4));
            }
            let size = (display.0 - (i % 2), display.1);
            let t = Instant::now();
            let _ = player.subtitles(size);
            took.push(t.elapsed());
        }
        took.sort();
        println!(
            "secondary {secondary}: draw at 4K median {:?}, worst {:?}; memory {} MiB",
            took[took.len() / 2],
            took.last().expect("40"),
            rss()
        );
    }
    std::fs::remove_dir_all(dir).ok();
}
