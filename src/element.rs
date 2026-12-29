//! `VideoView`: a GPUI view that owns a [`Player`] and draws its frames.

use std::time::{Duration, Instant};

use gpui::{
    Context, IntoElement, ObjectFit, ParentElement, Render, Styled, VideoSurface, Window, canvas,
    div,
};

use crate::convert::VideoFrame;
use crate::player::{Player, State};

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
/// Every repaint polls the player; a new frame is repacked once into a [`VideoSurface`] and kept, so a repaint
/// without a new frame draws a clone of it (GPUI then doesn't upload it again). While the player is opening or
/// playing, it asks GPUI for the next frame.
///
/// Open its window with `WindowOptions { inactive_frame_interval: None, .. }`: GPUI otherwise repaints an
/// unfocused window at about 30 fps, and lumina, polled below the video's frame rate, hands out every frame in
/// turn instead of skipping, so the picture falls behind the sound (seen with 30 fps media under Xvfb).
pub struct VideoView {
    player: Player,
    frame: Option<VideoSurface>,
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

    fn show(&mut self, frame: &VideoFrame) -> Result<(), String> {
        let started = Instant::now();
        self.frame = Some(frame.to_surface().map_err(|e| e.to_string())?);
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
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.player.poll() {
            Ok(Some(frame)) => {
                self.awaiting_frame = false;
                self.error = self.show(&frame).err();
            }
            Ok(None) => {}
            Err(e) => self.error = Some(e.to_string()),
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
                move |bounds, (), window, _| {
                    if let Some(frame) = frame {
                        let fitted = ObjectFit::Contain.get_bounds(bounds, frame.size());
                        window.paint_surface(fitted, frame);
                    }
                },
            )
            .size_full(),
        )
    }
}
