//! Measures playback without a window: plays a file muted in real time, pulling frames as a 250 Hz display would and
//! converting each for the renderer, then prints what it cost.
//!
//! ```sh
//! cargo run --release --example measure [--features hwdec] -- path/to/video.mp4 [SECONDS]
//!     [--decoding software|hardware|zero-copy] [--draw]
//! ```
//!
//! Prints the decode path, time to the first frame, frames handed out against the frames due over the media span
//! played, the process's CPU time (`/proc/self/stat` user + system, from the first frame to the end) per frame and as
//! a share of one core, and the time per frame (median and worst) to convert it for the renderer and, with `--draw`
//! (Linux), to draw it with GPUI's wgpu renderer offscreen (submitted, not read back). `--decoding` needs `hwdec`.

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

#[allow(
    clippy::too_many_lines,
    reason = "an example's main: arguments, setup and the run read top to bottom"
)]
fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: measure <video file> [SECONDS]");
        std::process::exit(2);
    };
    let mut seconds = Duration::from_secs(30);
    let (mut decoding, mut draw) = (None, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--decoding" => decoding = args.next(),
            "--draw" => draw = true,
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
    #[cfg(target_os = "linux")]
    let mut renderer = draw.then(|| {
        gpui_renderer_wgpu::WgpuHeadlessRenderer::new().unwrap_or_else(|e| {
            eprintln!("no GPU to draw with: {e:#}");
            std::process::exit(1);
        })
    });
    #[cfg(not(target_os = "linux"))]
    if draw {
        eprintln!("--draw needs Linux");
        std::process::exit(2);
    }

    let opened = Instant::now();
    let source = Source::Path(path.into());
    #[cfg(feature = "hwdec")]
    let opening = {
        use gpui_video::Decoding;
        let decoding = match decoding.as_deref() {
            None | Some("software") => Decoding::Software,
            Some("hardware") => Decoding::Hardware,
            Some("zero-copy") => Decoding::HardwareZeroCopy,
            Some(other) => {
                eprintln!("unknown decoding {other}");
                std::process::exit(2);
            }
        };
        Player::open_with(&source, None, None, decoding)
    };
    #[cfg(not(feature = "hwdec"))]
    let opening = {
        if decoding.is_some() {
            eprintln!("--decoding needs the hwdec feature");
            std::process::exit(2);
        }
        Player::open(&source, None, None)
    };
    let mut player = match opening {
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
                    frame.to_surface().map(|surface| {
                        #[cfg(target_os = "linux")]
                        if let Some(renderer) = renderer.as_mut() {
                            draw_frame(renderer, surface, frame.width, frame.height);
                        }
                        // Drawing is Linux-only here (the headless wgpu renderer); elsewhere only conversion is timed.
                        #[cfg(not(target_os = "linux"))]
                        drop(surface);
                    })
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
        "RESULT path={path} first_frame_ms={:.1} frames={frames} due={due} missing={} media_s={:.3} wall_s={:.3} cpu_ms_per_frame={:.3} cpu_pct={:.1} per_frame_median_ms={:.3} per_frame_worst_ms={:.3}",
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

/// Draws `surface` at its own size with the offscreen renderer: submitted to the GPU, not waited for or read back,
/// as a window's frame would be before presenting.
#[cfg(target_os = "linux")]
fn draw_frame(
    renderer: &mut gpui_renderer_wgpu::WgpuHeadlessRenderer,
    surface: gpui::VideoSurface,
    width: u32,
    height: u32,
) {
    use gpui::{
        Bounds, ContentMask, DevicePixels, PaintSurface, PlatformHeadlessRenderer, Point,
        ScaledPixels, Scene, Size,
    };
    #[allow(clippy::cast_precision_loss, reason = "video sizes are exact in f32")]
    let bounds = Bounds {
        origin: Point::default(),
        size: Size {
            width: ScaledPixels(width as f32),
            height: ScaledPixels(height as f32),
        },
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        surface,
    });
    scene.finish();
    let size = Size {
        width: DevicePixels(i32::try_from(width).unwrap_or(i32::MAX)),
        height: DevicePixels(i32::try_from(height).unwrap_or(i32::MAX)),
    };
    if let Err(e) = renderer.render_scene(&scene, size) {
        eprintln!("draw: {e:#}");
    }
}
