//! Audio ▸ Mix Mode through the player: the mode chosen at open reaches lumina's audio output, the sound plays, and on
//! this machine's stereo device every mode reaches it as two channels (binaural folds 5.1 to two; the fold itself is
//! unit-tested in lumina). A 5.1 clip with a tone on front-left only, made here with ffmpeg (skipped without it).

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{poll_until, run_tool};
use gpui_video::{Decoding, MixMode, NetworkOptions, Player, Source, VideoOptions};

fn surround_clip(dir: &Path) -> Option<PathBuf> {
    let out = dir.join("front-left-5.1.mkv");
    run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=4",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.3*sin(440*2*PI*t)|0|0|0|0|0:c=5.1:s=48000:d=4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "flac",
            out.to_str()?,
        ],
    )?;
    Some(out)
}

fn open(clip: &Path, mix: MixMode) -> Player {
    let mut player = Player::open_with_video(
        &Source::Path(clip.to_owned()),
        None,
        None,
        Decoding::Software,
        NetworkOptions::default(),
        Duration::from_secs(10),
        VideoOptions {
            mix,
            ..VideoOptions::default()
        },
    )
    .expect("a valid source");
    player.set_muted(true);
    player
}

#[test]
fn each_mix_mode_plays_and_reaches_a_stereo_device_as_two_channels() {
    let dir = std::env::temp_dir().join(format!("gpui-video-mix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let Some(clip) = surround_clip(&dir) else {
        return;
    };
    for mix in [MixMode::Stereo, MixMode::Binaural, MixMode::Original] {
        let mut player = open(&clip, mix);
        assert_eq!(player.video_options().mix, mix);
        player.play();
        poll_until(
            &mut player,
            Duration::from_secs(20),
            "playing with sound",
            |p, _| p.audio_channels_out().is_some() && p.position() > Duration::from_millis(500),
        );
        let modes = player.available_mix_modes();
        assert!(modes.starts_with(&[MixMode::Original, MixMode::Stereo, MixMode::Binaural]));
        if modes.len() == 3 {
            // A stereo device: everything reaches it as two channels; binaural decodes all six and folds them.
            assert_eq!(player.audio_channels_out(), Some(2), "{mix:?}");
            let decoded = if mix == MixMode::Binaural { 6 } else { 2 };
            assert_eq!(player.audio_channels_decoded(), Some(decoded), "{mix:?}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Binaural follows the track: the reference clip opens on its MP3 stereo track (played as it is), its AC-3 5.1 track
/// is folded from all six channels, and back to stereo plays as it is again; without opening again.
#[test]
fn binaural_follows_a_change_of_audio_track() {
    let mut player = open(&common::media(common::H264), MixMode::Binaural);
    player.play();
    poll_until(
        &mut player,
        Duration::from_secs(20),
        "playing with sound",
        |p, _| p.audio_channels_decoded().is_some() && p.position() > Duration::from_millis(300),
    );
    if player.available_mix_modes().len() > 3 {
        // A surround device: the fold only runs on two channels out.
        return;
    }
    let tracks = player.audio_tracks();
    assert_eq!(tracks.len(), 2, "MP3 stereo and AC-3 5.1");
    assert_eq!(
        player.audio_channels_decoded(),
        Some(2),
        "stereo plays as it is"
    );
    for (track, decoded) in [(1usize, 6u16), (0, 2)] {
        player
            .select_audio_track(tracks[track].index)
            .expect("the track");
        poll_until(
            &mut player,
            Duration::from_secs(10),
            "the new track's channels",
            |p, _| p.audio_channels_decoded() == Some(decoded),
        );
        assert_eq!(player.audio_channels_out(), Some(2));
    }
}
