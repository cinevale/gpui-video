//! Measures frame choice against the media's own timestamps: on every repaint, is the frame on screen the one due
//! when that repaint reaches the display?
//!
//! ```sh
//! cargo run --release --example frame_choice -- path/to/silent-video.mp4 target|now [SECONDS]
//! ```
//!
//! `target` polls the player for GPUI's `Window::next_frame_target` (what `VideoView` does), `now` for the moment
//! of the repaint (what it did before). The display time of each repaint is GPUI's target in both modes, so the
//! platform must report one (X11 or Wayland). The player's clock starts at the time given with the poll that
//! returns the first frame; the frame due at display time `t` is the last timestamp ffprobe lists at or before
//! `first pts + (t - start)`. Prints the per-repaint error (shown pts - due pts) in milliseconds. Use a clip
//! without sound: with sound, lumina's audio clock picks the frame.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Task, VideoSurface, Window, WindowBounds, WindowOptions, canvas, div,
    prelude::*, px, size,
};
use gpui_platform::application;
use gpui_video::{Player, Source};

struct Measure {
    player: Player,
    use_target: bool,
    surface: Option<VideoSurface>,
    // The clock's start (the time passed with the poll that returned the first frame) and the first pts.
    clock: Option<(Instant, Duration)>,
    shown: Option<Duration>,
    // (display time, pts on screen) for each repaint after the first frame.
    samples: Vec<(Instant, Duration)>,
    _quit: Option<Task<()>>,
}

impl Render for Measure {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        let target = window.next_frame_target();
        let at = if self.use_target {
            target.unwrap_or(now)
        } else {
            now
        };
        match self.player.poll_at(at) {
            Ok(Some(frame)) => {
                self.clock.get_or_insert((at, frame.pts));
                self.shown = Some(frame.pts);
                self.surface = frame.to_surface().ok();
            }
            Ok(None) => {}
            Err(e) => eprintln!("frame: {e}"),
        }
        if let (Some(target), Some(pts)) = (target, self.shown) {
            self.samples.push((target, pts));
        }
        window.request_animation_frame();
        let surface = self.surface.clone();
        div().size_full().child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    if let Some(surface) = surface {
                        window.paint_surface(bounds, surface);
                    }
                },
            )
            .size_full(),
        )
    }
}

/// The video stream's packet timestamps as ffprobe lists them, sorted (presentation order).
fn ffprobe_pts(path: &Path) -> Vec<Duration> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .unwrap_or_else(|e| {
            eprintln!("ffprobe: {e}");
            std::process::exit(1);
        });
    let mut pts: Vec<Duration> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| Duration::try_from_secs_f64(line.trim().parse().ok()?).ok())
        .collect();
    pts.sort();
    pts
}

fn report(m: &Measure, pts: &[Duration], mode: &str) {
    let Some((start, first)) = m.clock else {
        println!("{mode}: no frame shown");
        return;
    };
    // Repaints displayed before the clock started showed nothing due yet.
    let mut errors: Vec<f64> = m
        .samples
        .iter()
        .filter(|&&(t, _)| t >= start)
        .filter_map(|&(t, shown)| {
            // ffprobe's microsecond rounding: a frame exactly due counts as due.
            let media = first + (t - start) + Duration::from_micros(1);
            let due = pts.iter().rev().find(|&&p| p <= media)?;
            Some((shown.as_secs_f64() - due.as_secs_f64()) * 1000.0)
        })
        .collect();
    errors.sort_by(f64::total_cmp);
    let n = errors.len();
    if n == 0 {
        println!("{mode}: no samples");
        return;
    }
    let exact = errors.iter().filter(|e| e.abs() < 1.0).count();
    let worst = errors
        .iter()
        .copied()
        .max_by(|a, b| a.abs().total_cmp(&b.abs()))
        .unwrap_or(0.0);
    let count = |k: usize| f64::from(u32::try_from(k).unwrap_or(u32::MAX));
    let mean_abs = errors.iter().map(|e| e.abs()).sum::<f64>() / count(n);
    println!(
        "{mode}: repaints {n}, exact {exact} ({:.1}%), error ms: median {:.1}, mean |e| {mean_abs:.2}, worst {worst:.1}, \
         min {:.1}, max {:.1}",
        100.0 * count(exact) / count(n),
        errors[n / 2],
        errors[0],
        errors[n - 1]
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(mode)) = (args.next().map(PathBuf::from), args.next()) else {
        eprintln!("usage: frame_choice <silent video> target|now [SECONDS]");
        std::process::exit(2);
    };
    let use_target = match mode.as_str() {
        "target" => true,
        "now" => false,
        _ => {
            eprintln!("mode is target or now");
            std::process::exit(2);
        }
    };
    let seconds = args.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(8);
    let pts = ffprobe_pts(&path);
    let mut player = match Player::open(&Source::Path(path), None, None) {
        Ok(player) => player,
        Err(e) => {
            eprintln!("can't open: {e}");
            std::process::exit(1);
        }
    };
    player.set_muted(true);
    player.play();

    application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(960.0), px(540.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            inactive_frame_interval: None,
            ..Default::default()
        };
        let opening = cx.open_window(options, move |_, cx| {
            cx.new(|cx| {
                let quit = cx.spawn(async move |this: gpui::WeakEntity<Measure>, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(seconds))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        report(this, &pts, &mode);
                        cx.quit();
                    });
                });
                Measure {
                    player,
                    use_target,
                    surface: None,
                    clock: None,
                    shown: None,
                    samples: Vec::new(),
                    _quit: Some(quit),
                }
            })
        });
        cx.spawn(async move |cx| {
            if let Err(e) = opening.await {
                eprintln!("can't open a window: {e:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}
