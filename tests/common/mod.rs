//! Shared helpers for the media tests: find the reference files, wait on player state with a deadline.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_video::convert::{Colour, Matrix, Primaries, Range, Transfer};
use gpui_video::{Player, Source, VideoFrame};

pub const H264: &str = "bbb-1080p-h264-30s.mp4";
pub const HEVC: &str = "bbb-1080p-hevc-10s.mp4";
pub const VP9: &str = "bbb-1080p-vp9-10s.webm";
pub const AV1: &str = "bbb-1080p-av1-10s.mp4";
pub const SD_BT601: &str = "bbb-480p-bt601-10s.mp4";
pub const HEVC_10BIT: &str = "bbb-1080p-hevc10-10s.mp4";
pub const PQ: &str = "bbb-2160p-pq-10s.mp4";
pub const HLG: &str = "bbb-1080p-hlg-10s.mp4";
pub const MKV: &str = "bbb-1080p-tracks-30s.mkv";
pub const YUVJ: &str = "bbb-720p-yuvj420p-10s.mp4";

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

/// Opens a reference file muted, or `None` (saying why) if it isn't downloaded.
pub fn open_muted(name: &str) -> Option<Player> {
    let path = media(name)?;
    let mut player = Player::open(&Source::Path(path), None, None).expect("valid source");
    player.set_muted(true);
    Some(player)
}

/// Runs ffprobe/ffmpeg with `args`, returning stdout, or `None` (with the reason printed) if it isn't there.
pub fn run_tool(tool: &str, args: &[&str]) -> Option<Vec<u8>> {
    match std::process::Command::new(tool).args(args).output() {
        Ok(out) if out.status.success() => Some(out.stdout),
        Ok(out) => panic!(
            "{tool} {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) => {
            eprintln!("SKIPPED: {tool} not available ({e})");
            None
        }
    }
}

/// The colour ffprobe reads from the first video stream's tags, mapped as `Colour::from_lumina` maps lumina's
/// (untagged parts take the guess for the height).
pub fn ffprobe_colour(path: &std::path::Path) -> Option<Colour> {
    let path = path.to_str().expect("UTF-8 media path");
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=height,color_space,color_range,color_transfer,color_primaries",
            "-of",
            "default=noprint_wrappers=1",
            path,
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let tag = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or("unknown")
            .to_owned()
    };
    let guess = Colour::guess(tag("height").parse().expect("a height"));
    Some(Colour {
        matrix: match tag("color_space").as_str() {
            "bt709" => Matrix::Bt709,
            "smpte170m" | "bt470bg" => Matrix::Bt601,
            "bt2020nc" | "bt2020c" => Matrix::Bt2020,
            _ => guess.matrix,
        },
        range: if tag("color_range") == "pc" {
            Range::Full
        } else {
            Range::Limited
        },
        transfer: match tag("color_transfer").as_str() {
            "smpte2084" => Transfer::Pq,
            "arib-std-b67" => Transfer::Hlg,
            _ => Transfer::Sdr,
        },
        primaries: match tag("color_primaries").as_str() {
            "bt709" => Primaries::Bt709,
            "smpte170m" | "bt470bg" => Primaries::Bt601,
            "bt2020" => Primaries::Bt2020,
            _ => guess.primaries,
        },
    })
}
