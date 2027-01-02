//! Audio settings given right after opening (as the app does) are still there once the sound has started: lumina
//! swaps in its audio thread's own handle when the audio starts.

mod common;

use std::time::Duration;

use common::{media, poll_until};
use gpui_video::{AudioEffects, EQ_PRESETS, Player, Source, StereoMode};

#[test]
fn audio_settings_given_at_open_survive_the_audio_starting() {
    let mut player =
        Player::open(&Source::Path(media(common::H264)), None, None).expect("a valid source");
    player.set_muted(true);
    let effects = AudioEffects {
        compressor: true,
        ..Default::default()
    };
    player.set_audio_effects(effects);
    player.set_stereo_mode(StereoMode::Left);
    let equalizer = EQ_PRESETS.get(1).map(|(_, eq)| *eq);
    player.set_equalizer(equalizer);
    player.set_audio_delay(150);
    player.play();
    poll_until(
        &mut player,
        Duration::from_secs(20),
        "playing a while",
        |p, f| f.len() > 20 && p.position() > Duration::from_millis(500),
    );
    assert_eq!(player.audio_effects(), effects, "the effects");
    assert_eq!(player.stereo_mode(), StereoMode::Left, "the stereo mode");
    assert_eq!(player.equalizer(), equalizer, "the equalizer");
    assert_eq!(player.audio_delay(), 150, "the audio delay");
    assert!(player.muted(), "muted (carried before this fix too)");
}
