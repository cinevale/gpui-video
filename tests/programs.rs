//! An MPEG-TS recording of several channels lists its programs (VLC's Playback ▸ Program); one plays by opening again
//! on its video, and its sound comes with it.

mod common;

use std::time::Duration;

use common::{poll_until, run_tool};
use gpui_video::{Decoding, NetworkOptions, Player, Source, VideoOptions};

/// 4 s of MPEG-TS with two programs: a 320x240 picture and a 440 Hz tone, and a 160x120 one and 880 Hz.
fn two_channels(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let ts = dir.join("two.ts");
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
            "testsrc=s=320x240:r=25:d=4",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=25:d=4",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=4",
            "-f",
            "lavfi",
            "-i",
            "sine=f=880:d=4",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-map",
            "2:a",
            "-map",
            "3:a",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-program",
            "title=One:st=0:st=2",
            "-program",
            "title=Two:st=1:st=3",
            "-f",
            "mpegts",
            ts.to_str().expect("utf-8"),
        ],
    )?;
    Some(ts)
}

#[test]
fn a_recording_of_two_channels_lists_both_and_plays_the_second() {
    let dir = std::env::temp_dir().join(format!("gpui-video-programs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let Some(ts) = two_channels(&dir) else {
        return;
    };
    let open = |video: VideoOptions| {
        let mut player = Player::open_with_video(
            &Source::Path(ts.clone()),
            None,
            None,
            Decoding::Hardware,
            NetworkOptions::default(),
            Duration::ZERO,
            video,
        )
        .expect("valid");
        player.set_muted(true);
        player.play();
        player
    };
    let mut player = open(VideoOptions::default());
    poll_until(
        &mut player,
        Duration::from_secs(20),
        "the programs",
        |p, f| !f.is_empty() && !p.programs().is_empty(),
    );
    let programs = player.programs().to_vec();
    assert_eq!(programs.len(), 2, "{programs:?}");
    assert!(
        programs
            .iter()
            .all(|p| p.video.is_some() && p.audio.len() == 1),
        "{programs:?}"
    );
    assert_ne!(programs[0].video, programs[1].video);
    let second = &programs[1];
    let mut player = open(VideoOptions {
        stream: second.video,
        ..VideoOptions::default()
    });
    poll_until(
        &mut player,
        Duration::from_secs(20),
        "the second program's picture",
        |p, f| !f.is_empty() && p.dimensions() == Some((160, 120)),
    );
    assert_eq!(player.video_track(), second.video);
    // Its sound is the one listed and playing, by itself.
    let sound = second.audio[0].to_string();
    poll_until(
        &mut player,
        Duration::from_secs(10),
        "its sound playing",
        |p, _| {
            let tracks = p.audio_tracks();
            tracks.len() == 1
                && tracks[0].id == sound
                && p.selected_audio_track() == Some(tracks[0].index)
        },
    );
    std::fs::remove_dir_all(dir).ok();
}
