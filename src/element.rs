//! `VideoView`: a GPUI view that owns a [`Player`] and draws its frames.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Context, Corners, ImageFrame, IntoElement, ObjectFit, ParentElement, Render, RenderImage,
    Styled, VideoSurface, Window, canvas, div,
};

use crate::convert::VideoFrame;
use crate::player::{Player, State};

/// The picture being shown: a YUV surface, or a BGRA image for the RGBA frames lumina makes of other formats.
#[derive(Clone)]
enum Picture {
    Surface(VideoSurface),
    Image(Arc<RenderImage>),
}

/// Counters for measuring playback in the view (frames shown and the cost of preparing them).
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
    /// Time spent repacking frames into NV12 surfaces, in total.
    pub convert_total: Duration,
    /// The slowest frame's repack.
    pub convert_max: Duration,
    /// When the latest frame was drawn.
    pub last_frame_at: Option<Instant>,
    /// The longest wall-clock wait between two drawn frames (a stall or a dropped run shows up here).
    pub max_frame_gap: Duration,
}

/// A player drawn into a GPUI window with `surface()`, scaled to fit with its aspect ratio kept (black bars).
///
/// Every repaint polls the player; a new frame is repacked once into a [`VideoSurface`] (RGBA frames, which lumina
/// makes of 4:2:2, 4:4:4, 12-bit and full-range video, into a BGRA image instead) and kept, so a repaint
/// without a new frame draws a clone of it (GPUI then doesn't upload it again). While the player is opening or
/// playing, it asks GPUI for the next frame.
///
/// Open its window with `WindowOptions { inactive_frame_interval: None, .. }`: GPUI otherwise repaints an
/// unfocused window at about 30 fps, and lumina, polled below the video's frame rate, hands out every frame in
/// turn instead of skipping, so the picture falls behind the sound (seen with 30 fps media under Xvfb).
pub struct VideoView {
    player: Player,
    frame: Option<Picture>,
    // A seek while paused: keep polling until its frame arrives.
    awaiting_frame: bool,
    error: Option<String>,
    stats: Stats,
}

impl VideoView {
    /// Shows `player`, which the view now owns (dropping the view stops playback).
    #[must_use]
    pub fn new(player: Player) -> Self {
        Self {
            player,
            frame: None,
            awaiting_frame: true,
            error: None,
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

    /// The last frame that couldn't be shown, and why.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.error.clone()
    }

    /// Playback counters since the view was made.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Prepares `frame` for drawing; an image it replaces goes back in `replaced`, to drop from GPUI's atlas.
    fn show(
        &mut self,
        frame: &VideoFrame,
        replaced: &mut Option<Arc<RenderImage>>,
    ) -> Result<(), String> {
        let started = Instant::now();
        let picture = if frame.format.is_yuv() {
            Picture::Surface(frame.to_surface().map_err(|e| e.to_string())?)
        } else {
            let bgra = frame.to_bgra().map_err(|e| e.to_string())?;
            let image = ImageFrame::from_bgra(frame.width, frame.height, bgra, Duration::ZERO)
                .map_err(|e| e.to_string())?;
            Picture::Image(Arc::new(RenderImage::from_frames([image])))
        };
        if let Some(Picture::Image(old)) = self.frame.replace(picture) {
            *replaced = Some(old);
        }
        let spent = started.elapsed();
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut replaced = None;
        match self.player.poll() {
            Ok(Some(frame)) => {
                self.awaiting_frame = false;
                self.error = self.show(&frame, &mut replaced).err();
            }
            Ok(None) => {}
            Err(e) => self.error = Some(e.to_string()),
        }
        // Each RGBA frame is a new image in GPUI's sprite atlas: free the one it replaced.
        // shortcut: the last image stays in the atlas after the view is dropped (Drop has no window), until the
        // window closes; free it there if views come and go in a long-lived window.
        if let Some(old) = replaced {
            cx.drop_image(old, Some(window));
        }
        let state = self.player.state();
        if matches!(state, State::Opening | State::Playing | State::Buffering)
            || (self.awaiting_frame && state == State::Paused)
        {
            window.request_animation_frame();
        }

        // shortcut: canvas + paint_surface because the fork exports `surface()` on macOS only (gpui.rs:179),
        // until that export is fixed there.
        let frame = self.frame.clone();
        div().size_full().bg(gpui::black()).child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| match frame {
                    Some(Picture::Surface(surface)) => {
                        let fitted = ObjectFit::Contain.get_bounds(bounds, surface.size());
                        window.paint_surface(fitted, surface);
                    }
                    Some(Picture::Image(image)) => {
                        let fitted = ObjectFit::Contain.get_bounds(bounds, image.size(0));
                        // An image the atlas can't take is skipped; the next frame tries again.
                        let _ =
                            window.paint_image(fitted, fitted, Corners::default(), image, 0, false);
                    }
                    None => {}
                },
            )
            .size_full(),
        )
    }
}
