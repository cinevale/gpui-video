//! Plays a source muted, as the app would (video, sound, the colour probe, and optionally a subtitle track and a
//! recording; a subtitle track the source marks default is read even without `--subtitles`), for measuring what
//! opening it costs: time to the first frame here, opens and bytes on the source's side.
//! `scripts/source-reads/measure.py` drives it against a local file (`strace`), a slow drive (a cgroup read limit)
//! and a throttled HTTP server.
//!
//! ```sh
//! cargo run --release --example source_reads -- <path or URL> [SECONDS] [--subtitles] [--record OUT.mkv]
//! ```
//!
//! Prints `RESULT first_frame_ms=… frames=… subtitles=… recorded_bytes=…`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_video::{Player, Source, State};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(location) = args.next() else {
        eprintln!("usage: source_reads <path or URL> [SECONDS] [--subtitles] [--record OUT]");
        std::process::exit(2);
    };
    let (mut seconds, mut subtitles, mut record) = (Duration::from_secs(10), false, None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--subtitles" => subtitles = true,
            "--record" => record = args.next().map(PathBuf::from),
            other => {
                let Some(s) = other
                    .parse::<f64>()
                    .ok()
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                else {
                    eprintln!("unknown argument {other}");
                    std::process::exit(2);
                };
                seconds = s;
            }
        }
    }
    let source = if location.contains("://") {
        Source::Url(location)
    } else {
        Source::Path(location.into())
    };
    let opened = Instant::now();
    let mut player = Player::open(&source, None, None).unwrap_or_else(|e| {
        eprintln!("can't open: {e}");
        std::process::exit(1);
    });
    player.set_muted(true);
    player.play();
    let (mut first, mut frames, mut subtitle_on) = (None, 0usize, false);
    loop {
        match player.poll() {
            Ok(Some(_)) => {
                frames += 1;
                if first.is_none() {
                    first = Some(opened.elapsed());
                    // Started once playing, as a user would: each opens the source again today.
                    if let Some(path) = &record
                        && let Err(e) = player.start_recording(path)
                    {
                        eprintln!("record: {e}");
                    }
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("poll: {e}"),
        }
        // The tracks are known once the probe is done (before the first frame).
        if subtitles
            && !subtitle_on
            && let Some(track) = player.subtitle_tracks().first()
        {
            subtitle_on = true;
            if let Err(e) = player.select_subtitle_track(Some(track.id)) {
                eprintln!("subtitles: {e}");
            }
        }
        let state = player.state();
        if matches!(state, State::Ended | State::Failed(_))
            || first.is_some_and(|at| opened.elapsed() >= at + seconds)
            || opened.elapsed() >= seconds + Duration::from_secs(60)
        {
            if let State::Failed(e) = state {
                eprintln!("failed: {e}");
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let recorded = match player.stop_recording() {
        Ok(Some(gpui_video::Recorded::Saved { path, .. })) => {
            std::fs::metadata(&path).map_or(0, |m| m.len())
        }
        Ok(Some(gpui_video::Recorded::Nothing) | None) => 0,
        Err(e) => {
            eprintln!("record: {e}");
            0
        }
    };
    let Some(first) = first else {
        eprintln!("no frame");
        std::process::exit(1);
    };
    println!(
        "RESULT first_frame_ms={:.1} frames={frames} subtitles={subtitle_on} recorded_bytes={recorded}",
        first.as_secs_f64() * 1000.0
    );
}
