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
pub const UHD_HEVC: &str = "bbb-2160p-hevc-10s.mp4";

/// A reference file from `$CINEVALE_MEDIA` (default `~/.cache/cinevale-media`). Panics when it isn't there: a
/// machine without the media must not see the media tests pass.
pub fn media(name: &str) -> PathBuf {
    let dir = std::env::var_os("CINEVALE_MEDIA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache/cinevale-media"))
        })
        .expect("CINEVALE_MEDIA or HOME is set");
    let path = dir.join(name);
    assert!(
        path.is_file(),
        "reference media {name} not found in {}: set CINEVALE_MEDIA to the media folder or run scripts/fetch-media.sh",
        dir.display()
    );
    path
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

/// The (start, end) times of subtitle stream `stream` (an ffprobe specifier like `s:0`) in seconds, as ffprobe
/// reads them, or `None` (saying why) without ffprobe.
pub fn ffprobe_cues(path: &std::path::Path, stream: &str) -> Option<Vec<(f64, f64)>> {
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            stream,
            "-show_entries",
            "packet=pts_time,duration_time",
            "-of",
            "csv=p=0",
            path.to_str().expect("UTF-8 media path"),
        ],
    )?;
    Some(
        String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| {
                let (start, length) = line.split_once(',')?;
                let start: f64 = start.parse().ok()?;
                Some((
                    start,
                    start + length.trim_end_matches(',').parse::<f64>().ok()?,
                ))
            })
            .collect(),
    )
}

/// Opens a reference file muted (panicking, as `media` does, if it isn't downloaded).
pub fn open_muted(name: &str) -> Player {
    let mut player = Player::open(&Source::Path(media(name)), None, None).expect("valid source");
    player.set_muted(true);
    player
}

/// SYNTHETIC: writes a PGS (Blu-ray, `.sup`) bitmap subtitle file showing a text box at (640, 900) in a 1920x1080
/// canvas for each (start, end) in seconds. No openly licensed PGS sample was at hand, and `FFmpeg` can't turn text
/// into bitmap subtitles, so the text is drawn by `FFmpeg`'s drawtext into a grey picture and encoded here (PGS
/// segments: presentation, window, palette, object with its run-length data, end). `None` (saying why) without
/// ffmpeg or drawtext.
pub fn synthetic_pgs(path: &std::path::Path, cues: &[(f64, f64)]) -> Option<PathBuf> {
    const W: u16 = 640;
    const H: u16 = 80;
    let grey = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:s={W}x{H}:d=1"),
            "-vf",
            "drawtext=text='Bitmap subtitle (PGS, synthetic)':fontcolor=white:fontsize=40:x=12:y=18",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-",
        ],
    )?;
    assert_eq!(grey.len(), usize::from(W) * usize::from(H));
    // Palette entry 1 is opaque white, 2 a translucent dark box behind the text, so it reads on any picture.
    let rle = pgs_rle(&grey, usize::from(W), |v| if v > 100 { 1 } else { 2 });
    let mut sup = Vec::new();
    let segment = |sup: &mut Vec<u8>, pts: f64, kind: u8, data: &[u8]| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "test times are a few seconds"
        )]
        let ticks = (pts * 90_000.0) as u32;
        sup.extend(b"PG");
        sup.extend(ticks.to_be_bytes());
        sup.extend(0u32.to_be_bytes());
        sup.push(kind);
        sup.extend(
            u16::try_from(data.len())
                .expect("small segment")
                .to_be_bytes(),
        );
        sup.extend(data);
    };
    let be = |v: u16| v.to_be_bytes();
    for (n, &(start, end)) in cues.iter().enumerate() {
        let number = u16::try_from(n * 2).expect("few cues");
        // Show: a presentation with one object at (640, 900), its window, palette and object.
        let mut pcs = [be(1920), be(1080)].concat();
        pcs.extend([0x10]);
        pcs.extend(be(number));
        pcs.extend([0x80, 0, 0, 1]);
        pcs.extend(be(0));
        pcs.extend([0, 0]);
        pcs.extend([be(640), be(900)].concat());
        segment(&mut sup, start, 0x16, &pcs);
        let wds = [&[1u8, 0][..], &be(640), &be(900), &be(W), &be(H)].concat();
        segment(&mut sup, start, 0x17, &wds);
        let pds = [
            0u8, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255, 2, 16, 128, 128, 160,
        ];
        segment(&mut sup, start, 0x14, &pds);
        let length = u32::try_from(rle.len() + 4)
            .expect("small object")
            .to_be_bytes();
        let mut ods = vec![0, 0, 0, 0xC0, length[1], length[2], length[3]];
        ods.extend([be(W), be(H)].concat());
        ods.extend(&rle);
        segment(&mut sup, start, 0x15, &ods);
        segment(&mut sup, start, 0x80, &[]);
        // Clear: a presentation with no object.
        let mut clear = [be(1920), be(1080)].concat();
        clear.extend([0x10]);
        clear.extend(be(number + 1));
        clear.extend([0, 0, 0, 0]);
        segment(&mut sup, end, 0x16, &clear);
        segment(&mut sup, end, 0x17, &wds);
        segment(&mut sup, end, 0x80, &[]);
    }
    std::fs::write(path, sup).expect("write the .sup");
    Some(path.to_path_buf())
}

/// PGS run-length encoding of 8-bit samples, `width` per line, mapped to palette entries by `colour`.
fn pgs_rle(samples: &[u8], width: usize, colour: impl Fn(u8) -> u8) -> Vec<u8> {
    let mut out = Vec::new();
    for line in samples.chunks(width) {
        let mut i = 0;
        while i < line.len() {
            let c = colour(line[i]);
            let run = line[i..]
                .iter()
                .take_while(|&&v| colour(v) == c)
                .count()
                .min(16383);
            let n = u16::try_from(run).expect("a short run");
            let [hi, lo] = n.to_be_bytes();
            match (c, run) {
                (0, 1..64) => out.extend([0, lo]),
                (0, _) => out.extend([0, 0x40 | hi, lo]),
                (_, 1) => out.push(c),
                (_, 2) => out.extend([c, c]),
                (_, 3..64) => out.extend([0, 0x80 | lo, c]),
                _ => out.extend([0, 0xC0 | hi, lo, c]),
            }
            i += run;
        }
        out.extend([0, 0]);
    }
    out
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

/// Per-channel absolute differences: (max, mean, 99.9th percentile).
pub fn diff_stats(ours: &[u8], theirs: &[u8], stride: usize, channel: usize) -> (u8, f64, u8) {
    let mut histogram = [0u64; 256];
    for (a, b) in ours
        .iter()
        .skip(channel)
        .step_by(stride)
        .zip(theirs.iter().skip(channel).step_by(stride))
    {
        histogram[usize::from(a.abs_diff(*b))] += 1;
    }
    let count: u64 = histogram.iter().sum();
    let max = histogram.iter().rposition(|&n| n > 0).unwrap_or(0);
    #[allow(
        clippy::cast_precision_loss,
        reason = "pixel counts are far below 2^52"
    )]
    let mean = histogram
        .iter()
        .enumerate()
        .map(|(d, &n)| d as f64 * n as f64)
        .sum::<f64>()
        / count as f64;
    let mut seen = 0;
    let p999 = histogram
        .iter()
        .position(|&n| {
            seen += n;
            seen * 1000 >= count * 999
        })
        .unwrap_or(255);
    let byte = |d: usize| u8::try_from(d).expect("a difference of bytes");
    (byte(max), mean, byte(p999))
}

/// A scene drawing `surface` at its own size, offscreen, and that size.
pub fn scene(
    surface: gpui::VideoSurface,
    width: u32,
    height: u32,
) -> (gpui::Scene, gpui::Size<gpui::DevicePixels>) {
    scene_adjusted(surface, width, height, gpui::PictureAdjust::NONE)
}

/// As [`scene`], with the picture adjusted.
pub fn scene_adjusted(
    surface: gpui::VideoSurface,
    width: u32,
    height: u32,
    adjust: gpui::PictureAdjust,
) -> (gpui::Scene, gpui::Size<gpui::DevicePixels>) {
    use gpui::{Bounds, ContentMask, DevicePixels, PaintSurface, Point, ScaledPixels, Scene, Size};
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
        adjust,
    });
    scene.finish();
    let size = Size {
        width: DevicePixels(i32::try_from(width).expect("small")),
        height: DevicePixels(i32::try_from(height).expect("small")),
    };
    (scene, size)
}

/// Draws `surface` with GPUI's wgpu renderer, offscreen at its own size; BGRA bytes, or `None` without a GPU.
#[cfg(target_os = "linux")]
pub fn draw(surface: gpui::VideoSurface, width: u32, height: u32) -> Option<Vec<u8>> {
    use gpui::PlatformHeadlessRenderer;
    let (scene, size) = scene(surface, width, height);
    let mut renderer = match gpui_renderer_wgpu::WgpuHeadlessRenderer::new() {
        Ok(renderer) => renderer,
        Err(e) => {
            eprintln!("SKIPPED: no GPU adapter for the wgpu renderer ({e:#})");
            return None;
        }
    };
    let image = renderer
        .render_scene_to_image(&scene, size)
        .expect("the renderer draws the frame");
    Some(image.into_bytes())
}

/// Whether `gone` holds within a second. Linux wakes a thread's joiner (`CLONE_CHILD_CLEARTID`) before it removes
/// the thread from `/proc/self/task`, so a thread joined a moment ago can still be listed (0.3-0.5% of joins here):
/// tests that count threads after a join wait for the kernel, not a fixed time.
pub fn after_reaping(gone: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !gone() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}
