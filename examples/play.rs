//! Plays a video file or an http(s) URL in a GPUI window: space or a click plays and pauses.
//!
//! ```sh
//! cargo run --release --example play -- <path/to/video.mp4 or URL> [--quit-after SECONDS] [--mute] [--crop W:H]
//!     [--aspect W:H] [--sub FILE]... [--seek SECONDS]
//! ```
//!
//! With `--quit-after`, it plays from the start, quits after that long and prints what it measured (time to the
//! first frame, frames drawn against the frames due, conversion cost).

use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Entity, FocusHandle, KeyDownEvent, MouseButton, Task, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, size,
};
use gpui_platform::application;
use gpui_video::{Player, Source, VideoView};

struct PlayWindow {
    // None until the player opens (after the decoding choice, which may probe the decoder off the UI thread).
    video: Option<Entity<VideoView>>,
    focus: FocusHandle,
    // Owned here so they end with the window (AGENTS.md: no detached tasks).
    _opening: Option<Task<()>>,
    quit: Option<Task<()>>,
}

impl PlayWindow {
    fn toggle(&mut self, cx: &mut Context<Self>) {
        if let Some(video) = &self.video {
            video.update(cx, |video, cx| {
                video.player_mut().toggle();
                cx.notify();
            });
        }
    }
}

impl Render for PlayWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "space" {
                    this.toggle(cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.toggle(cx)),
            )
            .children(self.video.clone())
    }
}

fn report(video: &VideoView, opened: Instant, played_for: Duration) {
    let stats = video.stats();
    let player = video.player();
    println!(
        "state: {:?}, position {:.2?}, duration {:?}",
        player.state(),
        player.position(),
        player.duration()
    );
    if let Some(error) = video.error() {
        println!("error: {error}");
    }
    println!("decoded by: {:?}", player.decode_path());
    let first = stats.first_frame_at.map(|t| t.duration_since(opened));
    println!("time to first frame: {first:.1?} (from Player::open)");
    if let (Some(a), Some(b)) = (stats.first_pts, stats.last_pts) {
        let span = b.saturating_sub(a).as_secs_f64();
        // Frames due for 30 fps media over the pts span; other frame rates make this an estimate.
        let due = span * 30.0 + 1.0;
        println!(
            "frames drawn: {} over {span:.2} s of media in {played_for:.1?} wall; due at 30 fps: {due:.0}; missing: {:.0}",
            stats.frames,
            (due - f64::from(u32::try_from(stats.frames).unwrap_or(u32::MAX))).max(0.0)
        );
    }
    if stats.frames > 0 {
        println!(
            "repack: mean {:.2?}, max {:.2?} per frame; longest gap between drawn frames {:.1?}",
            stats.convert_total / u32::try_from(stats.frames).unwrap_or(u32::MAX),
            stats.convert_max,
            stats.max_frame_gap
        );
    }
}

/// A "16:9" or "2.35:1" shape as a width/height ratio.
fn shape(text: &str) -> Option<f32> {
    let (w, h) = text.split_once(':')?;
    Some(w.parse::<f32>().ok()? / h.parse::<f32>().ok()?)
}

#[allow(
    clippy::too_many_lines,
    reason = "an example's main: arguments, setup and the run read top to bottom"
)]
fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!(
            "usage: play <video file> [--quit-after SECONDS] [--mute] [--crop W:H] [--aspect W:H] \
             [--sub FILE]... [--seek SECONDS]"
        );
        std::process::exit(2);
    };
    let (mut quit_after, mut mute) = (None, false);
    let (mut crop, mut aspect) = (None, None);
    let (mut subtitles, mut seek) = (Vec::new(), None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--quit-after" => {
                // try_: a negative or huge number is refused instead of panicking.
                quit_after = args
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .and_then(|secs| Duration::try_from_secs_f64(secs).ok());
            }
            "--mute" => mute = true,
            "--crop" => crop = args.next().as_deref().and_then(shape),
            "--aspect" => aspect = args.next().as_deref().and_then(shape),
            "--sub" => subtitles.extend(args.next()),
            "--seek" => {
                seek = args
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .and_then(|secs| Duration::try_from_secs_f64(secs).ok());
            }
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }

    let source = if path.contains("://") {
        Source::Url(path)
    } else {
        Source::Path(path.into())
    };
    application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.0), px(720.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            // GPUI caps unfocused windows at ~30 fps; video must keep the display's rate (see VideoView).
            inactive_frame_interval: None,
            ..Default::default()
        };
        let opening = cx.open_window(options, move |window, cx| {
            // With hwdec, how to decode depends on the window's renderer (zero copy only where it imports dmabufs);
            // choosing may probe the decoder, so it's awaited, not asked on the UI thread.
            #[cfg(feature = "hwdec")]
            let (prepared, decoding) = (
                gpui_video::element::prepare_hardware_decoding(cx),
                gpui_video::element::decoding_for(window, cx),
            );
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            cx.new(|cx| {
                let opening = cx.spawn(async move |this: gpui::WeakEntity<PlayWindow>, cx| {
                    // An app starts the decoder's setup at launch; here it's awaited so the player opens warm.
                    #[cfg(feature = "hwdec")]
                    let decoding = {
                        prepared.await;
                        decoding.await
                    };
                    // The window may already be closed; then there is nothing to open.
                    let _ = this.update(cx, |this, cx| {
                        let opened = Instant::now();
                        #[cfg(feature = "hwdec")]
                        let player = Player::open_with(&source, seek, None, decoding);
                        #[cfg(not(feature = "hwdec"))]
                        let player = Player::open(&source, seek, None);
                        let mut player = player.unwrap_or_else(|e| {
                            eprintln!("can't open: {e}");
                            std::process::exit(1);
                        });
                        player.set_muted(mute);
                        for file in &subtitles {
                            if let Err(e) = player.add_subtitle(std::path::Path::new(file)) {
                                eprintln!("{file}: {e}");
                            }
                        }
                        if quit_after.is_some() {
                            player.play();
                        }
                        this.video = Some(cx.new(|_| {
                            let mut view = VideoView::new(player);
                            view.set_crop(crop);
                            view.set_aspect(aspect);
                            view
                        }));
                        this.quit = quit_after.map(|after| {
                            cx.spawn(async move |this: gpui::WeakEntity<PlayWindow>, cx| {
                                cx.background_executor().timer(after).await;
                                // The window may already be closed; then there is nothing to report.
                                let _ = this.update(cx, |this, cx| {
                                    if let Some(video) = &this.video {
                                        report(video.read(cx), opened, after);
                                    }
                                    cx.quit();
                                });
                            })
                        });
                        cx.notify();
                    });
                });
                PlayWindow {
                    video: None,
                    focus,
                    _opening: Some(opening),
                    quit: None,
                }
            })
        });
        // Lives as long as the app: it only reports a window that failed to open (no display, no GPU).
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
