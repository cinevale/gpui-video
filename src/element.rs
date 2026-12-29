//! `VideoView`: a GPUI view that owns a [`Player`] and draws its frames.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, Corners, ImageFrame, IntoElement, ParentElement, Pixels, Render, RenderImage,
    Styled, Window, canvas, div, px, size,
};

use crate::convert::VideoFrame;
use crate::player::{Player, State};

/// Counters for measuring playback in the view (frames shown and the cost of the CPU stopgap).
#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    /// Frames converted and drawn.
    pub frames: u64,
    /// When the first frame was drawn.
    pub first_frame_at: Option<Instant>,
    /// Timestamps of the first and the latest frame drawn.
    pub first_pts: Option<Duration>,
    /// The latest frame's timestamp.
    pub last_pts: Option<Duration>,
    /// Time spent converting frames to BGRA, in total and for the slowest frame.
    pub convert_total: Duration,
    /// The slowest frame's conversion.
    pub convert_max: Duration,
    /// When the latest frame was drawn.
    pub last_frame_at: Option<Instant>,
    /// The longest wall-clock wait between two drawn frames (a stall or a dropped run shows up here).
    pub max_frame_gap: Duration,
}

/// A player drawn into a GPUI window, scaled to fit with its aspect ratio kept (black bars).
///
/// Every repaint polls the player; a new frame is converted once and cached, so a repaint without a new frame
/// redraws the cached image. While the player is opening or playing, it asks GPUI for the next frame.
///
/// Open its window with `WindowOptions { inactive_frame_interval: None, .. }`: GPUI otherwise repaints an
/// unfocused window at about 30 fps, and lumina, polled below the video's frame rate, hands out every frame in
/// turn instead of skipping, so the picture falls behind the sound (seen with 30 fps media under Xvfb).
pub struct VideoView {
    player: Player,
    // shortcut: CPU conversion + image upload per frame, until the GPUI fork's cross-platform paint_surface lands.
    image: Option<Arc<RenderImage>>,
    // A seek while paused: keep polling until its frame arrives.
    awaiting_frame: bool,
    // Written by convert (render) and paint_image (paint) on the UI thread; read by `error`.
    error: Rc<RefCell<Option<String>>>,
    stats: Stats,
}

impl VideoView {
    /// Shows `player`, which the view now owns (dropping the view stops playback).
    #[must_use]
    pub fn new(player: Player) -> Self {
        Self {
            player,
            image: None,
            awaiting_frame: true,
            error: Rc::default(),
            stats: Stats::default(),
        }
    }

    /// The player, to read its state.
    #[must_use]
    pub fn player(&self) -> &Player {
        &self.player
    }

    /// The player, to control it. Call `cx.notify()` after a change so the view repaints.
    pub fn player_mut(&mut self) -> &mut Player {
        self.awaiting_frame = true;
        &mut self.player
    }

    /// The last frame that couldn't be converted or drawn, and why.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.error.borrow().clone()
    }

    /// Playback counters since the view was made.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    fn show(&mut self, frame: &VideoFrame, window: &mut Window) -> Result<(), String> {
        let started = Instant::now();
        let pixels = frame.to_bgra().map_err(|e| e.to_string())?;
        let image = ImageFrame::from_bgra(frame.width, frame.height, pixels, Duration::ZERO)
            .map_err(|e| e.to_string())?;
        let spent = started.elapsed();
        if let Some(old) = self
            .image
            .replace(Arc::new(RenderImage::from_frames([image])))
        {
            // Frees the old frame's atlas tile; without this every frame would stay in GPU memory.
            window.drop_image(old).map_err(|e| e.to_string())?;
        }
        let stats = &mut self.stats;
        let now = Instant::now();
        if let Some(last) = stats.last_frame_at.replace(now) {
            stats.max_frame_gap = stats.max_frame_gap.max(now - last);
        }
        stats.frames += 1;
        stats.first_frame_at.get_or_insert(now);
        stats.first_pts.get_or_insert(frame.pts);
        stats.last_pts = Some(frame.pts);
        stats.convert_total += spent;
        stats.convert_max = stats.convert_max.max(spent);
        Ok(())
    }
}

impl Render for VideoView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.player.poll() {
            Ok(Some(frame)) => {
                self.awaiting_frame = false;
                let shown = self.show(&frame, window);
                *self.error.borrow_mut() = shown.err();
            }
            Ok(None) => {}
            Err(e) => *self.error.borrow_mut() = Some(e.to_string()),
        }
        let state = self.player.state();
        if matches!(state, State::Opening | State::Playing | State::Buffering)
            || (self.awaiting_frame && state == State::Paused)
        {
            window.request_animation_frame();
        }

        let image = self.image.clone();
        let error = Rc::clone(&self.error);
        div().size_full().bg(gpui::black()).child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let Some(image) = image else { return };
                    let fitted = fit(bounds, image.size(0).width.0, image.size(0).height.0);
                    if let Err(e) =
                        window.paint_image(bounds, fitted, Corners::default(), image, 0, false)
                    {
                        *error.borrow_mut() = Some(e.to_string());
                    }
                },
            )
            .size_full(),
        )
    }
}

/// The largest rectangle of the image's aspect ratio inside `bounds`, centred.
#[expect(
    clippy::cast_precision_loss,
    reason = "video sizes are far below f32's exact integer range"
)]
fn fit(bounds: Bounds<Pixels>, width: i32, height: i32) -> Bounds<Pixels> {
    if width <= 0 || height <= 0 {
        return bounds;
    }
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let scale = (bw / width as f32).min(bh / height as f32);
    let (w, h) = (width as f32 * scale, height as f32 * scale);
    Bounds::new(
        bounds.origin + gpui::point(px((bw - w) / 2.0), px((bh - h) / 2.0)),
        size(px(w), px(h)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_letterboxes_and_pillarboxes() {
        let window = Bounds::new(gpui::point(px(0.0), px(0.0)), size(px(1000.0), px(1000.0)));
        let close = |a: Pixels, b: f32| (f32::from(a) - b).abs() < 0.01;
        let wide = fit(window, 1920, 1080);
        assert!(
            close(wide.size.width, 1000.0) && close(wide.size.height, 562.5),
            "{wide:?}"
        );
        assert!(
            close(wide.origin.x, 0.0) && close(wide.origin.y, 218.75),
            "{wide:?}"
        );
        let tall = fit(window, 500, 1000);
        assert!(
            close(tall.size.width, 500.0) && close(tall.origin.x, 250.0),
            "{tall:?}"
        );
        assert_eq!(fit(window, 0, 10), window);
    }
}
