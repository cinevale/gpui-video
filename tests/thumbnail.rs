//! A recording's picture (G7): a JPEG of a frame near the end, at most the width asked, written whole; nothing left
//! behind for a file without a picture. Against the reference media (failing when it isn't downloaded).

mod common;

use std::path::{Path, PathBuf};

use common::{H264, MKV, media, run_tool};
use gpui_video::{ThumbnailError, save_thumbnail};

/// An empty scratch folder for this test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gpui-video-thumb-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// (width, height) of an image by ffprobe; `None` without ffprobe.
fn size(path: &Path) -> Option<(u32, u32)> {
    let out = run_tool(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            path.to_str()?,
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let (w, h) = text.trim().split_once(',')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

#[test]
fn a_picture_of_a_film_near_its_end_at_most_the_width_asked() {
    let dir = scratch("film");
    for (name, max) in [(H264, 640), (MKV, 320)] {
        let out = dir.join(format!("{name}.jpg"));
        save_thumbnail(&media(name), &out, max).expect("a picture");
        let bytes = std::fs::read(&out).expect("written");
        assert!(
            bytes.starts_with(&[0xFF, 0xD8]) && bytes.len() > 1000,
            "a JPEG: {} bytes",
            bytes.len()
        );
        if let Some((w, h)) = size(&out) {
            assert_eq!(w, max, "{name}");
            assert_eq!(h, max * 9 / 16, "{name}: the 16:9 shape kept");
        }
        assert!(!dir.join(format!("{name}.jpg.part")).exists());
    }
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn no_picture_and_nothing_left_for_a_file_without_one() {
    let dir = scratch("none");
    let out = dir.join("out.jpg");
    // Text with a video's name.
    let text = dir.join("not-a-video.mp4");
    std::fs::write(&text, b"this is not a video\n").unwrap();
    assert!(save_thumbnail(&text, &out, 640).is_err());
    // A file that isn't there.
    assert!(save_thumbnail(&dir.join("missing.mkv"), &out, 640).is_err());
    // Sound only.
    let sound = dir.join("tone.mka");
    if run_tool(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-y",
            sound.to_str().unwrap(),
        ],
    )
    .is_some()
    {
        assert_eq!(
            save_thumbnail(&sound, &out, 640),
            Err(ThumbnailError::NoVideo)
        );
    }
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .filter(|n| n.to_string_lossy().starts_with("out"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    std::fs::remove_dir_all(&dir).expect("clean up");
}
