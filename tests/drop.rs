//! Dropping a playing player stops every thread it started, promptly. Its own test binary: the thread count of
//! the process is the measure, so no other test may run beside it.

mod common;

use std::time::{Duration, Instant};

use gpui_video::{Player, Source};

fn threads() -> Vec<String> {
    let tasks = std::fs::read_dir("/proc/self/task").expect("procfs");
    tasks
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .map(|name| name.trim().to_owned())
        .collect()
}

#[test]
fn dropping_a_playing_player_is_prompt_and_leaves_no_thread() {
    let Some(path) = common::media(common::H264) else {
        return;
    };
    let before = threads();
    let mut player = Player::open(&Source::Path(path), None, None).expect("valid source");
    player.set_muted(true);
    player.play();
    common::poll_until(
        &mut player,
        Duration::from_secs(15),
        "playback",
        |_, frames| frames.len() >= 10,
    );
    let during = threads();
    assert!(
        during.len() > before.len(),
        "no player threads seen: {during:?}"
    );

    let started = Instant::now();
    drop(player);
    let took = started.elapsed();
    eprintln!(
        "drop took {took:?}; threads before {}, while playing {}",
        before.len(),
        during.len()
    );
    assert!(took < Duration::from_secs(2), "drop took {took:?}");

    let gone = || {
        let after = threads();
        after.len() <= before.len() && after.iter().all(|t| before.contains(t))
    };
    let settled = common::after_reaping(gone);
    let after = threads();
    let leftover: Vec<_> = after.iter().filter(|t| !before.contains(t)).collect();
    assert!(settled, "left running: {leftover:?}");
}
