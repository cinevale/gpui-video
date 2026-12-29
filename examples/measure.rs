//! Measures playback without a window: plays a file muted in real time, pulling frames as a 250 Hz display would and
//! converting each for the renderer, then prints what it cost.
//!
//! ```sh
//! cargo run --release --example measure [--features hwdec] -- path/to/video.mp4 [SECONDS]
//! ```
//!
//! Prints the decode path, time to the first frame, frames handed out against the frames due over the media span
//! played, the process's CPU time (`/proc/self/stat` user + system, from the first frame to the end) per frame and as
//! a share of one core, and the conversion time per frame (median and worst).

use std::time::{Duration, Instant};

use gpui_video::{Player, Source, State};

/// The process's user + system CPU time so far (Linux; zero elsewhere).
fn cpu_time() -> Duration {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return Duration::ZERO;
    };
    // Fields after the command name (which may hold spaces): utime and stime are the 12th and 13th.
    let fields: Vec<u64> = stat
        .rsplit_once(')')
        .map_or("", |(_, rest)| rest)
        .split_whitespace()
        .skip(11)
        .take(2)
        .filter_map(|f| f.parse().ok())
        .collect();
    // In USER_HZ ticks, 100 per second on Linux.
    Duration::from_millis(fields.iter().sum::<u64>() * 10)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: measure <video file> [SECONDS]");
        std::process::exit(2);
    };
    let seconds = args
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .unwrap_or(Duration::from_secs(30));

    let opened = Instant::now();
    let mut player = match Player::open(&Source::Path(path.into()), None, None) {
        Ok(player) => player,
        Err(e) => {
            eprintln!("can't open: {e}");
            std::process::exit(1);
        }
    };
    player.set_muted(true);
    player.play();
    let (mut first, mut cpu_at_first) = (None, Duration::ZERO);
    let (mut pts, mut convert) = (Vec::new(), Vec::new());
    loop {
        match player.poll() {
            Ok(Some(frame)) => {
                let started = Instant::now();
                let converted = if frame.format.is_yuv() {
                    frame.to_surface().map(drop)
                } else {
                    frame.to_bgra().map(drop)
                };
                convert.push(started.elapsed());
                if let Err(e) = converted {
                    eprintln!("frame at {:?}: {e}", frame.pts);
                }
                if first.is_none() {
                    first = Some(Instant::now());
                    cpu_at_first = cpu_time();
                }
                pts.push(frame.pts);
            }
            Ok(None) => {}
            Err(e) => eprintln!("poll: {e}"),
        }
        let state = player.state();
        if matches!(state, State::Ended | State::Failed(_))
            || first.is_some_and(|at| at.elapsed() >= seconds)
            || opened.elapsed() >= seconds + Duration::from_secs(30)
        {
            if let State::Failed(e) = state {
                eprintln!("failed: {e}");
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let Some(first) = first else {
        eprintln!("no frame");
        std::process::exit(1);
    };
    let (wall, cpu) = (first.elapsed(), cpu_time().saturating_sub(cpu_at_first));
    let frames = pts.len();
    let mut steps: Vec<Duration> = pts.windows(2).map(|w| w[1].saturating_sub(w[0])).collect();
    steps.sort();
    // Frames due over the span played, at the media's own frame interval (the median step between frames).
    let step = steps.get(steps.len() / 2).copied().unwrap_or_default();
    let span = pts
        .last()
        .copied()
        .unwrap_or_default()
        .saturating_sub(pts[0]);
    let due = if step.is_zero() {
        frames
    } else {
        usize::try_from((span.as_nanos() + step.as_nanos() / 2) / step.as_nanos())
            .unwrap_or(usize::MAX)
            + 1
    };
    convert.sort();
    let path = player
        .decode_path()
        .map_or_else(|| "unknown".to_owned(), |p| format!("{:?}", p.path));
    println!(
        "RESULT path={path} first_frame_ms={:.1} frames={frames} due={due} missing={} media_s={:.3} wall_s={:.3} cpu_ms_per_frame={:.3} cpu_pct={:.1} convert_median_ms={:.3} convert_worst_ms={:.3}",
        ms(first.duration_since(opened)),
        due.saturating_sub(frames),
        span.as_secs_f64(),
        wall.as_secs_f64(),
        ms(cpu) / f64::from(u32::try_from(frames.max(1)).unwrap_or(u32::MAX)),
        cpu.as_secs_f64() / wall.as_secs_f64() * 100.0,
        ms(convert[convert.len() / 2]),
        ms(convert[convert.len() - 1]),
    );
}
