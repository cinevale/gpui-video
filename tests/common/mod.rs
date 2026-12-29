//! Shared helpers for the media tests: find the reference files, wait on player state with a deadline.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_video::{Player, VideoFrame};

pub const H264: &str = "bbb-1080p-h264-30s.mp4";
pub const HEVC: &str = "bbb-1080p-hevc-10s.mp4";

/// A reference file from `$CINEVALE_MEDIA` (default `~/.cache/cinevale-media`), or `None` after saying why the test
/// is skipped.
pub fn media(name: &str) -> Option<PathBuf> {
    let dir = std::env::var_os("CINEVALE_MEDIA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache/cinevale-media"))
        });
    let path = dir.map(|d| d.join(name));
    match path {
        Some(path) if path.is_file() => Some(path),
        _ => {
            eprintln!(
                "SKIPPED: {name} not found; set CINEVALE_MEDIA or run scripts/fetch-media.sh"
            );
            None
        }
    }
}

/// Polls `player` (as a view's repaints would) until `done` says so, failing the test after `timeout`.
/// Returns the frames handed out on the way.
pub fn poll_until(
    player: &mut Player,
    timeout: Duration,
    what: &str,
    mut done: impl FnMut(&Player, &[VideoFrame]) -> bool,
) -> Vec<VideoFrame> {
    let deadline = Instant::now() + timeout;
    let mut frames = Vec::new();
    loop {
        if let Some(frame) = player.poll().expect("frames convert") {
            frames.push(frame);
        }
        if done(player, &frames) {
            return frames;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {what}; state {:?}",
            player.state()
        );
        // The interval a 250 Hz display would repaint at; the wait itself is on state, bounded by the deadline.
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// The length ffprobe reports, or `None` (with the reason printed) if ffprobe isn't there.
pub fn ffprobe_duration(path: &std::path::Path) -> Option<Duration> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output();
    match out {
        Ok(out) if out.status.success() => {
            let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
            Some(Duration::from_secs_f64(secs))
        }
        _ => {
            eprintln!("ffprobe not available: duration not compared");
            None
        }
    }
}
