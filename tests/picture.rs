//! VLC's Video menu on real playback (feature `hwdec`, macOS): the picture adjusted as `VideoToolbox`'s own frames
//! are drawn, the video stream chosen, and deinterlacing. Fails without the reference media; the clips for the
//! stream choice and deinterlacing are made here with ffmpeg (skipped without it).

#![cfg(all(target_os = "macos", feature = "hwdec"))]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{H264, media, poll_until, run_tool, scene_adjusted};
use gpui::{PictureAdjust, PlatformHeadlessRenderer};
use gpui_renderer_metal::MetalHeadlessRenderer;
use gpui_video::{
    DecodePath, Decoding, Deinterlace, NetworkOptions, Player, Source, VideoFrame, VideoOptions,
};

const OPEN: Duration = Duration::from_secs(15);

fn open(path: &Path, video: VideoOptions) -> Player {
    let mut player = Player::open_with_video(
        &Source::Path(path.to_path_buf()),
        None,
        None,
        Decoding::HardwareZeroCopy,
        NetworkOptions::default(),
        Duration::ZERO,
        video,
    )
    .expect("valid source");
    player.set_muted(true);
    player
}

fn first_frame(player: &mut Player) -> VideoFrame {
    player.play();
    poll_until(player, OPEN, "a frame", |_, frames| !frames.is_empty()).remove(0)
}

/// The mean of each of R, G and B over a BGRA picture.
fn means(bgra: &[u8]) -> [f64; 3] {
    let pixels = bgra.as_chunks::<4>().0;
    #[allow(
        clippy::cast_precision_loss,
        reason = "pixel counts are far below 2^52"
    )]
    let n = pixels.len() as f64;
    let mean = |i: usize| pixels.iter().map(|p| f64::from(p[i])).sum::<f64>() / n;
    [mean(2), mean(1), mean(0)]
}

#[test]
fn a_hardware_frame_is_drawn_adjusted() {
    let mut player = open(&media(H264), VideoOptions::default());
    let frame = first_frame(&mut player);
    assert!(
        frame.planes().is_none(),
        "a VideoToolbox frame, drawn with no copy"
    );
    let mut renderer = MetalHeadlessRenderer::new().expect("Metal");
    let mut draw = |adjust: PictureAdjust| {
        let (scene, size) = scene_adjusted(
            frame.to_surface().expect("converts"),
            frame.width,
            frame.height,
            adjust,
        );
        renderer
            .render_scene_to_image(&scene, size)
            .expect("draws")
            .into_bytes()
    };
    let plain = draw(PictureAdjust::NONE);
    let grey = draw(PictureAdjust {
        saturation: 0.0,
        ..PictureAdjust::NONE
    });
    let brighter = draw(PictureAdjust {
        brightness: 1.3,
        ..PictureAdjust::NONE
    });
    // No saturation: every pixel grey (within rounding).
    let colourful = grey
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0].abs_diff(p[1]) > 2 || p[1].abs_diff(p[2]) > 2)
        .count();
    assert_eq!(colourful, 0, "pixels left coloured");
    let [red_before, green_before, blue_before] = means(&plain);
    let [red_after, green_after, blue_after] = means(&brighter);
    eprintln!(
        "means: plain {red_before:.1} {green_before:.1} {blue_before:.1}, brighter {red_after:.1} {green_after:.1} {blue_after:.1}"
    );
    assert!(
        green_after > green_before + 30.0,
        "brighter by about 0.3 of full scale"
    );
    assert_ne!(plain, grey, "the plain frame has colour");
}

/// A clip made by ffmpeg in a scratch folder, or `None` (saying why) without it.
fn made(name: &str, args: &[&str]) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("gpui-video-picture-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let path = dir.join(name);
    let mut all = vec!["-v", "error", "-y"];
    all.extend_from_slice(args);
    let out = path.to_str().expect("UTF-8").to_owned();
    all.push(&out);
    run_tool("ffmpeg", &all)?;
    Some(path)
}

#[test]
fn the_video_stream_chosen_plays_and_the_tracks_are_listed() {
    let Some(path) = made(
        "two.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=25",
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=160x90:rate=25",
            "-map",
            "0",
            "-map",
            "1",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
    ) else {
        return;
    };
    let mut best = open(&path, VideoOptions::default());
    let frame = first_frame(&mut best);
    assert_eq!(
        (frame.width, frame.height),
        (320, 180),
        "the best stream by default"
    );
    poll_until(&mut best, OPEN, "the probe", |p, _| {
        !p.video_tracks().is_empty()
    });
    let sizes: Vec<_> = best
        .video_tracks()
        .iter()
        .map(|t| (t.index, t.width, t.height))
        .collect();
    assert_eq!(sizes, [(0, 320, 180), (1, 160, 90)]);
    assert_eq!(best.video_track(), Some(0));
    let mut second = open(
        &path,
        VideoOptions {
            stream: Some(1),
            ..VideoOptions::default()
        },
    );
    let frame = first_frame(&mut second);
    assert_eq!(
        (frame.width, frame.height),
        (160, 90),
        "the stream asked for"
    );
    poll_until(&mut second, OPEN, "the probe", |p, _| {
        p.video_track().is_some()
    });
    assert_eq!(second.video_track(), Some(1));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn deinterlacing_decodes_in_software_and_plays() {
    let Some(path) = made(
        "interlaced.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=50",
            "-t",
            "1",
            "-vf",
            "tinterlace=mode=interleave_top,setfield=tff",
            "-c:v",
            "libx264",
            "-flags",
            "+ildct+ilme",
            "-x264-params",
            "tff=1",
            "-pix_fmt",
            "yuv420p",
        ],
    ) else {
        return;
    };
    // Off may decode in software too (VideoToolbox doesn't take field-coded H.264): only that it plays. Auto and On
    // must decode in software, where the deinterlacer is.
    for deinterlace in [Deinterlace::Off, Deinterlace::Auto, Deinterlace::On] {
        let mut player = open(
            &path,
            VideoOptions {
                deinterlace,
                ..VideoOptions::default()
            },
        );
        first_frame(&mut player);
        let frames = poll_until(&mut player, OPEN, "the end", |p, _| {
            p.state() == gpui_video::State::Ended
        });
        assert!(
            frames.len() >= 10,
            "{deinterlace:?}: it plays ({} frames)",
            frames.len()
        );
        if deinterlace != Deinterlace::Off {
            let used = player.decode_path().map(|d| d.path);
            assert_eq!(used, Some(DecodePath::Software), "{deinterlace:?}");
        }
    }
    let _ = std::fs::remove_file(&path);
}
