//! Subtitles against the reference media and synthetic files made here (failing without the media; skipped without ffmpeg):
//! embedded SRT and ASS tracks, an added file, files beside the video, and bitmap (PGS) subtitles, each checked
//! against its cue times while playing.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{H264, MKV, media, poll_until, run_tool};
use gpui_video::{Player, PlayerError, Source, SubtitleError, SubtitleImage, SubtitleStyle};

const OPEN: Duration = Duration::from_secs(20);
/// The size the subtitles are drawn for in these tests: a 1280x720 window.
const DISPLAY: (u32, u32) = (1280, 720);
/// Frames this close to a cue's start or end may fall either side of it.
const EDGE: Duration = Duration::from_millis(80);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gpui-video-subs-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn open(path: &Path) -> Player {
    let mut player = Player::open(&Source::Path(path.to_path_buf()), None, None).expect("valid");
    player.set_muted(true);
    player
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

/// Plays from the start to `until`, polling like a view; at every new frame, records whether a subtitle shows.
fn shown_while_playing(
    player: &mut Player,
    until: Duration,
) -> Vec<(Duration, Option<SubtitleImage>)> {
    player.play();
    let deadline = std::time::Instant::now() + OPEN + until;
    let mut seen = Vec::new();
    loop {
        if let Some(frame) = player.poll().expect("frames convert") {
            seen.push((frame.pts, player.subtitle(DISPLAY)));
            if frame.pts >= until {
                return seen;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out at {:?}",
            player.position()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Every frame shows a subtitle exactly when it's inside one of `cues` (start, end), frames within EDGE of an
/// edge excepted.
fn check_timing(seen: &[(Duration, Option<SubtitleImage>)], cues: &[(f64, f64)]) {
    let mut checked = 0;
    for (pts, image) in seen {
        let inside = cues
            .iter()
            .any(|&(start, end)| *pts >= secs(start) && *pts < secs(end));
        let near_edge = cues.iter().any(|&(start, end)| {
            pts.abs_diff(secs(start)) < EDGE || pts.abs_diff(secs(end)) < EDGE
        });
        if near_edge {
            continue;
        }
        assert_eq!(
            image.is_some(),
            inside,
            "at {pts:?}: subtitle {} but cues are {cues:?}",
            if image.is_some() {
                "shown"
            } else {
                "not shown"
            }
        );
        checked += 1;
    }
    assert!(checked > 100, "only {checked} frames checked");
}

/// Pixels of `image` close to `bgr` and opaque, and their mean height in the canvas (0 top, 1 bottom).
fn colour_and_height(image: &SubtitleImage, bgr: [u8; 3]) -> (usize, f64) {
    let mut count = 0;
    let mut rows = 0.0;
    for (i, px) in image.bgra.chunks(4).enumerate() {
        let close = px[..3].iter().zip(bgr).all(|(a, b)| a.abs_diff(b) < 40);
        if close && px[3] > 200 {
            count += 1;
            #[allow(clippy::cast_precision_loss, reason = "small numbers")]
            let y = (i / image.width as usize) as f64 + f64::from(image.y);
            rows += y;
        }
    }
    #[allow(clippy::cast_precision_loss, reason = "small numbers")]
    let mean = if count == 0 {
        0.0
    } else {
        rows / count as f64 / f64::from(image.canvas.1)
    };
    (count, mean)
}

#[test]
fn embedded_tracks_are_listed_and_the_default_shows_in_its_cue_times() {
    let path = media(MKV);
    let mut player = open(&path);
    poll_until(&mut player, OPEN, "the tracks", |p, _| {
        !p.subtitle_tracks().is_empty()
    });
    let tracks = player.subtitle_tracks();
    eprintln!("{tracks:?}");
    assert_eq!(tracks.len(), 2);
    assert_eq!(
        (
            tracks[0].language.as_deref(),
            tracks[0].codec.as_deref(),
            tracks[0].default
        ),
        (Some("eng"), Some("subrip"), true)
    );
    assert_eq!(
        (
            tracks[1].language.as_deref(),
            tracks[1].codec.as_deref(),
            tracks[1].bitmap
        ),
        (Some("fra"), Some("ass"), false)
    );
    // The default-flagged SRT track is shown, as mpv picks it, at the times ffprobe reads (fetch-media.sh writes
    // 1-4 s and 5-8 s; the remux from the cut MP4 shifted them by its 3.3 s pre-roll).
    assert_eq!(player.selected_subtitle_track(), Some(tracks[0].id));
    let Some(cues) = common::ffprobe_cues(&path, "s:0") else {
        return;
    };
    assert_eq!(cues.len(), 2);
    let seen = shown_while_playing(&mut player, secs(cues[1].1 + 0.5));
    check_timing(&seen, &cues);
    // SRT through FFmpeg's default ASS style: white text, at the bottom.
    let shown = seen
        .iter()
        .find_map(|(_, i)| i.clone())
        .expect("a subtitle");
    assert_eq!(
        (shown.width, shown.height, shown.canvas),
        (1280, 720, DISPLAY)
    );
    let (white, height) = colour_and_height(&shown, [255, 255, 255]);
    assert!(
        white > 500 && height > 0.75,
        "white text at the bottom: {white} px at {height}"
    );
    assert_eq!(player.subtitle_error(), None);
}

#[test]
fn the_ass_track_keeps_its_styling_and_turning_subtitles_off_hides_them() {
    let path = media(MKV);
    let mut player = open(&path);
    poll_until(&mut player, OPEN, "the tracks", |p, _| {
        p.subtitle_tracks().len() == 2
    });
    let ass = player.subtitle_tracks()[1].id;
    player.select_subtitle_track(Some(ass)).expect("listed");
    let Some(cues) = common::ffprobe_cues(&path, "s:1") else {
        return;
    };
    assert_eq!(cues.len(), 2);
    let seen = shown_while_playing(&mut player, secs(cues[1].0 + 1.5));
    check_timing(&seen, &cues);
    // First cue: yellow (&H0000FFFF) at the top (\an8 style); second: green override at the bottom (\an2).
    let at = |t: f64| {
        seen.iter()
            .find(|(pts, i)| *pts >= secs(t) && i.is_some())
            .and_then(|(_, i)| i.clone())
            .expect("a subtitle then")
    };
    let (yellow, top) = colour_and_height(&at(cues[0].0 + 1.0), [0, 255, 255]);
    assert!(
        yellow > 500 && top < 0.25,
        "yellow at the top: {yellow} px at {top}"
    );
    let (green, bottom) = colour_and_height(&at(cues[1].0 + 0.5), [0, 255, 0]);
    assert!(
        green > 500 && bottom > 0.75,
        "green at the bottom: {green} px at {bottom}"
    );

    player.select_subtitle_track(None).expect("off");
    assert_eq!(player.selected_subtitle_track(), None);
    let seen = shown_while_playing(&mut player, secs(cues[1].1 - 0.5));
    assert!(seen.iter().all(|(_, i)| i.is_none()), "subtitles off");
}

#[test]
fn seeking_shows_the_cue_at_the_new_place() {
    let path = media(MKV);
    let Some(cues) = common::ffprobe_cues(&path, "s:0") else {
        return;
    };
    let (start, end) = cues[1];
    let mut player = open(&path);
    player.play();
    poll_until(&mut player, OPEN, "the first frames", |_, f| f.len() > 3);
    player.seek(secs(start + 1.0));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        player.poll().expect("frames convert");
        let at = player.position();
        if at >= secs(start + 1.0) && player.subtitle(DISPLAY).is_some() {
            assert!(at < secs(end), "shown only at {at:?}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no subtitle after seeking into the {start}-{end} s cue"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// A video beside its subtitle files, as a user's folder would be: a copy of the H.264 clip (small: the first
/// 10 s), `clip.en.srt` and `clip.fr.ass` with known cues.
fn folder_with_subtitles(name: &str) -> Option<(PathBuf, PathBuf)> {
    let source = media(H264);
    let dir = scratch(name);
    let video = dir.join("clip.mp4");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-i",
            source.to_str()?,
            "-t",
            "10",
            "-map",
            "0:v",
            "-c",
            "copy",
            video.to_str()?,
        ],
    )?;
    std::fs::write(
        dir.join("clip.en.srt"),
        "1\n00:00:02,000 --> 00:00:03,500\nBeside the video, in English.\n\n2\n00:00:06,000 --> 00:00:07,000\nAgain.\n",
    )
    .expect("write");
    std::fs::write(dir.join("clip.txt"), "not a subtitle").expect("write");
    Some((dir, video))
}

#[test]
fn files_beside_the_video_load_and_show() {
    let Some((dir, video)) = folder_with_subtitles("beside") else {
        return;
    };
    let mut player = open(&video);
    poll_until(&mut player, OPEN, "the tracks", |p, _| {
        !p.subtitle_tracks().is_empty()
    });
    let tracks = player.subtitle_tracks();
    assert_eq!(tracks.len(), 1, "{tracks:?}");
    assert_eq!(tracks[0].language.as_deref(), Some("en"));
    assert_eq!(
        tracks[0].file.as_deref(),
        Some(dir.join("clip.en.srt").as_path())
    );
    assert_eq!(player.selected_subtitle_track(), Some(tracks[0].id));
    let seen = shown_while_playing(&mut player, secs(8.0));
    check_timing(&seen, &[(2.0, 3.5), (6.0, 7.0)]);
    drop(player);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn an_added_file_is_selected_and_bad_files_are_refused() {
    let Some((dir, video)) = folder_with_subtitles("added") else {
        return;
    };
    let vtt = dir.join("other.vtt");
    std::fs::write(
        &vtt,
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nA WebVTT cue.\n\n00:00:04.000 --> 00:00:05.000\nAnother.\n",
    )
    .expect("write");
    let mut player = open(&video);
    let id = player.add_subtitle(&vtt).expect("a subtitle file");
    assert_eq!(player.selected_subtitle_track(), Some(id));
    let seen = shown_while_playing(&mut player, secs(6.0));
    check_timing(&seen, &[(1.0, 2.5), (4.0, 5.0)]);
    // The file beside the video is listed too, but the added one stays selected.
    assert_eq!(player.subtitle_tracks().len(), 2);
    assert_eq!(player.selected_subtitle_track(), Some(id));

    let missing = player.add_subtitle(&dir.join("missing.srt"));
    assert!(
        matches!(
            missing,
            Err(PlayerError::Subtitle(SubtitleError::BadFile(_)))
        ),
        "{missing:?}"
    );
    assert!(player.add_subtitle(&dir).is_err(), "a folder");
    // Not subtitles: accepted as a file, then the reader says why it can't read it.
    let garbage = dir.join("garbage.srt");
    std::fs::write(&garbage, [0u8, 159, 146, 150].repeat(1000)).expect("write");
    player.add_subtitle(&garbage).expect("a file");
    let mut error = None;
    // Bounded wait on state: the reader reports through subtitle(), polled as a view would.
    for _ in 0..1000 {
        let _ = player.subtitle(DISPLAY);
        error = player.subtitle_error();
        if error.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    eprintln!("garbage.srt: {error:?}");
    assert!(matches!(error, Some(SubtitleError::Read(_))));
    drop(player);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn bitmap_subtitles_show_as_pictures_in_their_times() {
    let source = media(H264);
    let dir = scratch("pgs");
    let Some(sup) = common::synthetic_pgs(&dir.join("synthetic.sup"), &[(1.0, 3.0), (5.0, 7.0)])
    else {
        return;
    };
    // Embedded too: the clip's video with the PGS track, remuxed into Matroska.
    let mkv = dir.join("with-pgs.mkv");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-i",
            source.to_str().expect("UTF-8"),
            "-i",
            sup.to_str().expect("UTF-8"),
            "-t",
            "9",
            "-map",
            "0:v",
            "-map",
            "1",
            "-c",
            "copy",
            mkv.to_str().expect("UTF-8"),
        ],
    )
    .expect("remuxed");
    for (what, mut player) in [
        ("external .sup", {
            let mut p = open(&source);
            p.add_subtitle(&sup).expect("a .sup file");
            p
        }),
        ("embedded in MKV", open(&mkv)),
    ] {
        // The remux keeps the cut MP4's 3.3 s pre-roll offset (see the SRT test): the cues move with it.
        let mut cues = vec![(1.0, 3.0), (5.0, 7.0)];
        if what == "embedded in MKV" {
            poll_until(&mut player, OPEN, "the tracks", |p, _| {
                !p.subtitle_tracks().is_empty()
            });
            let track = player.subtitle_tracks()[0].clone();
            assert!(track.bitmap, "{track:?}");
            player
                .select_subtitle_track(Some(track.id))
                .expect("listed");
            // PGS packets carry no duration, so ffprobe_cues can't pair them; the first start is all we need.
            let out = common::run_tool(
                "ffprobe",
                &[
                    "-v",
                    "error",
                    "-select_streams",
                    "s:0",
                    "-show_entries",
                    "packet=pts_time",
                    "-of",
                    "csv=p=0",
                    mkv.to_str().expect("UTF-8"),
                ],
            )
            .expect("ffprobe ran above");
            let first: f64 = String::from_utf8_lossy(&out)
                .lines()
                .next()
                .and_then(|l| l.trim_end_matches(',').parse().ok())
                .expect("a first PGS packet");
            for c in &mut cues {
                *c = (c.0 + first - 1.0, c.1 + first - 1.0);
            }
        }
        let seen = shown_while_playing(&mut player, secs(cues[1].1 + 0.5));
        check_timing(&seen, &cues);
        let image = seen.iter().find_map(|(_, i)| i.clone()).expect("a picture");
        eprintln!(
            "{what}: {}x{} at ({}, {}) in {:?}",
            image.width, image.height, image.x, image.y, image.canvas
        );
        // synthetic_pgs puts its text box at (640, 900) in a 1920x1080 canvas.
        assert_eq!((image.x, image.y, image.canvas), (640, 900, (1920, 1080)));
        let (white, _) = colour_and_height(&image, [255, 255, 255]);
        assert!(white > 200, "white text pixels: {white}");
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_subtitle_delay_shows_the_cues_later_or_earlier() {
    let dir = scratch("delay");
    let srt = dir.join("one.srt");
    std::fs::write(&srt, "1\n00:00:03,000 --> 00:00:04,000\nA line\n\n").expect("write");
    let mut player = open(&media(common::H264));
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    player.add_subtitle(&srt).expect("a subtitle file");
    // At `at` with `delay_ms`: whether the line shows, waiting (on state) for the reader thread's cues.
    let shown_at = |player: &mut Player, at: f64, delay_ms: i64, wait: Duration| {
        player.set_subtitle_delay(delay_ms);
        player.seek(secs(at));
        let deadline = std::time::Instant::now() + wait;
        loop {
            player.poll().expect("frames convert");
            if player.subtitle(DISPLAY).is_some() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    };
    let loaded = Duration::from_secs(5);
    assert!(shown_at(&mut player, 3.5, 0, loaded), "in its time");
    // The cues are read now: what doesn't show at once won't.
    let now = Duration::ZERO;
    assert!(!shown_at(&mut player, 2.0, 0, now), "not yet");
    assert!(
        shown_at(&mut player, 2.0, -1500, loaded),
        "1.5 s earlier: shows at 2 s"
    );
    assert!(
        !shown_at(&mut player, 3.5, 1000, now),
        "1 s later: not yet at 3.5 s"
    );
    assert!(
        shown_at(&mut player, 4.5, 1000, loaded),
        "1 s later: shows at 4.5 s"
    );
    player.set_subtitle_delay(i64::MAX);
    assert_eq!(
        player.subtitle_delay(),
        gpui_video::MAX_SUBTITLE_DELAY_MS,
        "capped"
    );
    drop(player);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_larger_text_size_draws_the_text_larger_at_once() {
    let dir = scratch("size");
    let srt = dir.join("one.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:09,000\nA line of text\n\n").expect("write");
    let mut player = open(&media(common::H264));
    poll_until(&mut player, OPEN, "opened", |p, _| p.duration().is_some());
    player.add_subtitle(&srt).expect("a subtitle file");
    player.seek(secs(3.0));
    let drawn = |player: &mut Player| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            player.poll().expect("frames convert");
            if let Some(image) = player.subtitle(DISPLAY) {
                return colour_and_height(&image, [255, 255, 255]).0;
            }
            assert!(std::time::Instant::now() < deadline, "no subtitle drawn");
            std::thread::sleep(Duration::from_millis(4));
        }
    };
    let normal = drawn(&mut player);
    player.set_subtitle_scale(2.0);
    // Paused at the same time: drawn again at the new size, not the cached image.
    let double = drawn(&mut player);
    #[allow(clippy::cast_precision_loss, reason = "pixel counts")]
    let ratio = double as f64 / normal.max(1) as f64;
    assert!(
        (2.5..6.0).contains(&ratio),
        "twice the size, about four times the pixels: {normal} → {double}"
    );
    player.set_subtitle_scale(f64::NAN);
    assert!(
        (player.subtitle_scale() - 2.0).abs() < f64::EPSILON,
        "not a number is ignored"
    );
    player.set_subtitle_scale(100.0);
    assert!(
        (player.subtitle_scale() - 4.0).abs() < f64::EPSILON,
        "capped"
    );
    drop(player);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// A CEA-608 byte with its odd parity bit.
fn odd(b: u8) -> u8 {
    if b.count_ones() % 2 == 0 { b | 0x80 } else { b }
}

/// An H.264 SEI NAL carrying one pair of CEA-608 bytes (ATSC A/53 user data), as live channels send captions.
fn caption_sei(a: u8, b: u8) -> Vec<u8> {
    let t35 = [
        0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0x41, 0xFF, 0xFC, a, b, 0xFF,
    ];
    let mut nal = vec![
        0,
        0,
        0,
        1,
        0x06,
        4,
        u8::try_from(t35.len()).expect("a short message"),
    ];
    nal.extend_from_slice(&t35);
    nal.push(0x80);
    nal
}

/// 6 s of MPEG-TS video (25 fps, no B-frames) with captions in it: "HI" shown from frame 6 (0.24 s) to 75 (3 s).
fn captioned(dir: &Path) -> Option<PathBuf> {
    let raw = dir.join("plain.h264");
    let raw_arg = raw.to_str()?;
    run_tool(
        "ffmpeg",
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=320x240:r=25:d=6",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-g",
            "25",
            "-x264-params",
            "aud=1",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
            raw_arg,
        ],
    )?;
    let data = std::fs::read(&raw).ok()?;
    let mut starts: Vec<usize> = (0..data.len().saturating_sub(4))
        .filter(|&i| data[i..i + 4] == [0, 0, 1, 9])
        .map(|i| if i > 0 && data[i - 1] == 0 { i - 1 } else { i })
        .collect();
    starts.push(data.len());
    let mut out = Vec::new();
    for (k, w) in starts.windows(2).enumerate() {
        let pair = match k {
            0 | 1 => (0x14, 0x20),
            2 | 3 => (0x14, 0x2E),
            4 => (b'H', b'I'),
            5 | 6 => (0x14, 0x2F),
            75 | 76 => (0x14, 0x2C),
            _ => (0, 0),
        };
        let unit = &data[w[0]..w[1]];
        let split = unit.iter().position(|&b| b == 9).map_or(0, |p| p + 2);
        out.extend_from_slice(&unit[..split]);
        out.extend_from_slice(&caption_sei(odd(pair.0), odd(pair.1)));
        out.extend_from_slice(&unit[split..]);
    }
    let with = dir.join("cc.h264");
    std::fs::write(&with, out).ok()?;
    let ts = dir.join("cc.ts");
    run_tool(
        "ffmpeg",
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-r",
            "25",
            "-f",
            "h264",
            "-i",
            with.to_str()?,
            "-c",
            "copy",
            ts.to_str()?,
        ],
    )?;
    Some(ts)
}

/// Live channels carry their captions inside the video (CEA-608): they're listed as a track once they show up,
/// and drawn while that track is chosen, in their times.
#[test]
fn closed_captions_in_the_video_are_listed_and_shown() {
    let dir = scratch("captions");
    let Some(ts) = captioned(&dir) else { return };
    let mut player = open(&ts);
    player.play();
    let deadline = std::time::Instant::now() + OPEN;
    let id = loop {
        player.poll().expect("frames convert");
        let _ = player.subtitle(DISPLAY);
        if let Some(t) = player
            .subtitle_tracks()
            .into_iter()
            .find(|t| t.codec.as_deref() == Some("eia_608"))
        {
            break t.id;
        }
        assert!(std::time::Instant::now() < deadline, "no captions track");
        std::thread::sleep(Duration::from_millis(4));
    };
    assert_eq!(
        player.selected_subtitle_track(),
        None,
        "captions aren't shown until chosen"
    );
    player.select_subtitle_track(Some(id)).expect("chosen");
    player.seek(Duration::ZERO);
    let seen = shown_while_playing(&mut player, secs(5.0));
    check_timing(&seen, &[(0.24, 3.0)]);
    let shown = seen.iter().find_map(|(_, i)| i.clone()).expect("a caption");
    let (white, height) = colour_and_height(&shown, [255, 255, 255]);
    assert!(
        white > 200 && height > 0.75,
        "white text at the bottom: {white} px at {height}"
    );
    std::fs::remove_dir_all(dir).ok();
}

/// Closed captions as the secondary track under a text primary: lumina decodes them for the secondary, both show;
/// the captions can't be both tracks.
#[test]
fn closed_captions_show_as_the_secondary_under_a_text_primary() {
    let dir = scratch("captions-secondary");
    let Some(ts) = captioned(&dir) else { return };
    let srt = dir.join("primary.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:04,000\nThe primary\n\n").expect("write");
    let mut player = open(&ts);
    player.play();
    let deadline = std::time::Instant::now() + OPEN;
    let captions = loop {
        player.poll().expect("frames convert");
        let _ = player.subtitles(DISPLAY);
        if let Some(t) = player
            .subtitle_tracks()
            .into_iter()
            .find(|t| t.codec.as_deref() == Some("eia_608"))
        {
            break t.id;
        }
        assert!(std::time::Instant::now() < deadline, "no captions track");
        std::thread::sleep(Duration::from_millis(4));
    };
    player
        .select_subtitle_track(Some(captions))
        .expect("chosen");
    assert_eq!(
        player.select_secondary_subtitle_track(Some(captions)),
        Err(PlayerError::Subtitle(SubtitleError::SameTrack(captions))),
        "one track can't be both"
    );
    let primary = player.add_subtitle(&srt).expect("a subtitle file");
    player
        .select_secondary_subtitle_track(Some(captions))
        .expect("captions as the secondary");
    assert_eq!(player.selected_subtitle_track(), Some(primary));
    player.seek(Duration::ZERO);
    let deadline = std::time::Instant::now() + OPEN;
    loop {
        player.poll().expect("frames convert");
        let shown = player.subtitles(DISPLAY);
        if let (Some(_), Some(caption)) = (&shown.primary, &shown.secondary) {
            let (white, _) = colour_and_height(caption, [255, 255, 255]);
            assert!(white > 100, "the caption's text: {white} px");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "both didn't show: {:?}",
            (shown.primary.is_some(), shown.secondary.is_some())
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    drop(player);
    std::fs::remove_dir_all(dir).ok();
}

/// A subtitle style (VLC's font, colour, background and position) draws plain text tracks its way, at once; an ASS
/// track keeps its own styling, as mpv leaves it.
#[test]
fn a_style_draws_plain_text_its_way_and_leaves_ass_tracks_alone() {
    let path = media(MKV);
    let mut player = open(&path);
    poll_until(&mut player, OPEN, "the tracks", |p, _| {
        p.subtitle_tracks().len() == 2
    });
    let Some(cues) = common::ffprobe_cues(&path, "s:0") else {
        return;
    };
    let cyan = SubtitleStyle {
        font: "serif".into(),
        colour: (0, 255, 255),
        boxed: true,
        raise: 30,
    };
    player.set_subtitle_style(cyan.clone()).expect("styled");
    assert_eq!(player.subtitle_style(), &cyan);
    let seen = shown_while_playing(&mut player, secs(cues[0].0 + 1.0));
    let shown = seen
        .iter()
        .rev()
        .find_map(|(_, i)| i.clone())
        .expect("a subtitle");
    let (count, height) = colour_and_height(&shown, [255, 255, 0]);
    assert!(
        count > 500 && height < 0.75,
        "cyan text raised: {count} px at {height}"
    );
    // The box: dark, see-through pixels around the text.
    let boxed = shown
        .bgra
        .chunks(4)
        .filter(|p| p[..3].iter().all(|&c| c < 30) && (60..220).contains(&p[3]))
        .count();
    assert!(boxed > 2_000, "a box behind the text: {boxed} px");

    let ass = player.subtitle_tracks()[1].id;
    player.select_subtitle_track(Some(ass)).expect("listed");
    player.seek(Duration::ZERO);
    let Some(ass_cues) = common::ffprobe_cues(&path, "s:1") else {
        return;
    };
    let seen = shown_while_playing(&mut player, secs(ass_cues[0].0 + 1.0));
    let shown = seen
        .iter()
        .rev()
        .find_map(|(_, i)| i.clone())
        .expect("a subtitle");
    let (yellow, top) = colour_and_height(&shown, [0, 255, 255]);
    assert!(
        yellow > 500 && top < 0.25,
        "the ASS track's own yellow at the top: {yellow} px at {top}"
    );
    assert_eq!(
        colour_and_height(&shown, [255, 255, 0]).0,
        0,
        "no cyan on the ASS track"
    );
}
