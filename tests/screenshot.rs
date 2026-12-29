//! Screenshots: the current frame saved as a PNG, against `FFmpeg`'s own RGB conversion of the same frame (skipped
//! without the media or ffmpeg).

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{H264, YUVJ, media, open_muted, poll_until, run_tool};
use gpui_video::{DecodePath, ScreenshotError};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gpui-video-shot-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Saves the first frame of `name` and compares the PNG with `FFmpeg`'s conversion using `filter`, or
/// `hardware_filter` when the GPU decoded it (feature `hwdec`).
fn first_frame_matches(name: &str, filter: &str, hardware_filter: &str) {
    let Some(path) = media(name) else { return };
    let path = path.to_str().expect("UTF-8 media path").to_owned();
    let mut player = open_muted(name).expect("present");
    player.play();
    let frames = poll_until(
        &mut player,
        Duration::from_secs(20),
        "a first frame",
        |_, f| !f.is_empty(),
    );
    player.pause();
    let filter = if matches!(
        player.decode_path().map(|p| p.path),
        Some(DecodePath::Hardware { .. })
    ) {
        hardware_filter
    } else {
        filter
    };
    let Some(theirs) = run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            &path,
            "-frames:v",
            "1",
            "-vf",
            filter,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ],
    ) else {
        return;
    };
    assert!(frames[0].pts < Duration::from_millis(100));
    let frame = player.current_frame().expect("a frame was shown");
    assert_eq!(frame.pts, frames.last().expect("frames").pts);

    let dir = scratch(name);
    let png = dir.join("shot.png");
    // The current frame may be a later one than frames[0] if more arrived before the pause; save frames[0].
    frames[0].save_png(&png).expect("saved");
    assert!(
        !dir.join("shot.png.part").exists(),
        "the .part file was left"
    );
    let decoder = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(&png).expect("written"),
    ));
    let mut reader = decoder.read_info().expect("a PNG");
    let mut ours = vec![0; reader.output_buffer_size().expect("a size")];
    let info = reader.next_frame(&mut ours).expect("decodes");
    assert_eq!(
        (info.width, info.height),
        (frames[0].width, frames[0].height)
    );
    assert_eq!(ours.len(), theirs.len());
    let means: Vec<f64> = (0..3)
        .map(|channel| {
            let sum: u64 = ours
                .iter()
                .zip(&theirs)
                .skip(channel)
                .step_by(3)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            #[allow(
                clippy::cast_precision_loss,
                reason = "pixel counts are far below 2^52"
            )]
            let mean = sum as f64 / (ours.len() / 3) as f64;
            mean
        })
        .collect();
    eprintln!("{name}: screenshot against FFmpeg, mean R, G, B difference {means:?}");
    assert!(means.iter().all(|&m| m < 1.5), "{means:?}");
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_bt709_frame_saves_as_ffmpeg_converts_it() {
    // zscale, not swscale: swscale's fixed-point tables land 2 levels low on bright pixels (Y 219, Cb 129, Cr 136
    // is R 250.7 in BT.709; swscale says 249).
    let bt709 = "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv,zscale=f=point:r=full:d=none,format=rgb24";
    first_frame_matches(H264, bt709, bt709);
}

#[test]
fn an_rgba_frame_saves_as_lumina_made_it() {
    // lumina's RGBA fallback uses swscale's default BT.601 (see formats.rs); the hardware decoder's NV12 is
    // converted with the stream's own BT.709, full range.
    first_frame_matches(
        YUVJ,
        "scale=in_color_matrix=bt601:in_range=pc:out_range=pc:flags=bilinear",
        "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=pc,zscale=f=point:r=full:d=none,format=rgb24",
    );
}

#[test]
fn a_screenshot_that_cant_be_written_says_so_and_leaves_nothing() {
    let Some(mut player) = open_muted(H264) else {
        return;
    };
    player.play();
    let frames = poll_until(&mut player, Duration::from_secs(20), "a frame", |_, f| {
        !f.is_empty()
    });
    let dir = scratch("missing");
    let target = dir.join("no such folder").join("shot.png");
    let error = frames[0]
        .save_png(&target)
        .expect_err("no folder to write in");
    eprintln!("{error}");
    assert!(matches!(error, ScreenshotError::Write(_)));
    assert_eq!(std::fs::read_dir(&dir).expect("listed").count(), 0);
    std::fs::remove_dir_all(&dir).expect("clean up");
}
