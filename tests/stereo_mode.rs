//! Audio ▸ Stereo Mode through the player: it reaches lumina's output (whose callback test checks each mode's samples)
//! and is kept across a seek and a change of audio track (failing without the reference media).

mod common;

use std::time::Duration;

use common::{media, poll_until};
use gpui_video::{Player, Source, StereoMode};

#[test]
fn the_stereo_mode_is_kept_across_a_seek_and_a_track_change() {
    // Two audio tracks: MP3 stereo and AC-3 5.1.
    let mut player =
        Player::open(&Source::Path(media(common::H264)), None, None).expect("a valid source");
    player.set_muted(true);
    poll_until(&mut player, Duration::from_secs(20), "opened", |p, _| {
        p.duration().is_some()
    });
    assert_eq!(player.stereo_mode(), StereoMode::Stereo, "the default");
    for mode in [
        StereoMode::Mono,
        StereoMode::Left,
        StereoMode::Right,
        StereoMode::Reverse,
    ] {
        player.set_stereo_mode(mode);
        assert_eq!(player.stereo_mode(), mode);
    }
    player.set_stereo_mode(StereoMode::Left);
    player.seek(Duration::from_secs(5));
    poll_until(&mut player, Duration::from_secs(10), "the seek", |p, _| {
        p.position() >= Duration::from_secs(5)
    });
    assert_eq!(player.stereo_mode(), StereoMode::Left, "after a seek");
    if let Some(other) = player.audio_tracks().get(1).map(|t| t.index) {
        player.select_audio_track(other).expect("the other track");
        assert_eq!(
            player.stereo_mode(),
            StereoMode::Left,
            "after a track change"
        );
    }
}
