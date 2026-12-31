//! A picture of a finished recording (G7; the C++ app's `screenshot-to-file` at stop, `MpvPlayer.cpp:976-984`): one
//! frame near the end, decoded in software from the file (so it works whatever decoded the video while it played,
//! zero copy included), at most `max_width` wide, written as JPEG beside the target and then renamed onto it.
//!
//! Blocking file and decoder work: run it off the UI thread.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use ffmpeg::format::Pixel;
use ffmpeg::software::scaling;
use ffmpeg_next as ffmpeg;

/// How many packets are read looking for a frame before giving up (a damaged file mustn't loop for long).
const MAX_PACKETS: usize = 2_000;
/// The largest picture side taken from a file.
const MAX_SIDE: u32 = 16_384;

/// Why no picture was made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ThumbnailError {
    /// The file has no video stream.
    #[error("the file has no video")]
    NoVideo,
    /// No frame could be read or decoded; the message says why.
    #[error("no picture could be decoded: {0}")]
    Decode(String),
    /// The picture couldn't be encoded or written.
    #[error("the picture couldn't be written: {0}")]
    Write(String),
}

impl From<ffmpeg::Error> for ThumbnailError {
    fn from(e: ffmpeg::Error) -> Self {
        Self::Decode(e.to_string())
    }
}

/// Writes a JPEG picture of `video` to `out`, at most `max_width` wide (keeping the shape): a frame about a second
/// before the end, or the first one if none decodes there. `out` appears whole or not at all.
///
/// # Errors
/// [`ThumbnailError`]; nothing is left at `out` (or beside it) then.
pub fn save_thumbnail(video: &Path, out: &Path, max_width: u32) -> Result<(), ThumbnailError> {
    ffmpeg::init().map_err(|e| ThumbnailError::Decode(e.to_string()))?;
    let frame = frame_near_end(video)?;
    let jpeg = encode_jpeg(&frame, max_width.clamp(16, MAX_SIDE))?;
    write_whole(out, &jpeg)
}

/// A decoded frame about a second before the end, else the first one.
fn frame_near_end(video: &Path) -> Result<ffmpeg::frame::Video, ThumbnailError> {
    let near_end = {
        let input = ffmpeg::format::input(video)?;
        input
            .duration()
            .saturating_sub(i64::from(ffmpeg::ffi::AV_TIME_BASE))
    };
    if near_end > 0
        && let Ok(frame) = first_frame(video, Some(near_end))
    {
        return Ok(frame);
    }
    first_frame(video, None)
}

/// The first frame decoded from `video`, from the keyframe before `from` (in `AV_TIME_BASE` units) or the start.
fn first_frame(video: &Path, from: Option<i64>) -> Result<ffmpeg::frame::Video, ThumbnailError> {
    let mut input = ffmpeg::format::input(video)?;
    let stream = input
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or(ThumbnailError::NoVideo)?;
    let index = stream.index();
    let mut decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?
        .decoder()
        .video()?;
    if let Some(from) = from {
        input.seek(from, ..from)?;
    }
    let mut frame = ffmpeg::frame::Video::empty();
    for (read, (stream, packet)) in input.packets().enumerate() {
        if read >= MAX_PACKETS {
            break;
        }
        if stream.index() != index {
            continue;
        }
        // A bad packet is skipped: the next keyframe may decode.
        if decoder.send_packet(&packet).is_err() {
            continue;
        }
        if decoder.receive_frame(&mut frame).is_ok() {
            return checked(frame);
        }
    }
    decoder.send_eof()?;
    if decoder.receive_frame(&mut frame).is_ok() {
        return checked(frame);
    }
    Err(ThumbnailError::Decode("no frame in the file".into()))
}

fn checked(frame: ffmpeg::frame::Video) -> Result<ffmpeg::frame::Video, ThumbnailError> {
    let (w, h) = (frame.width(), frame.height());
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return Err(ThumbnailError::Decode(format!("a {w}x{h} frame")));
    }
    Ok(frame)
}

/// The size a `width` × `height` picture is scaled to, at most `max_width` wide, keeping its shape; even sides (as
/// 4:2:0 JPEG needs).
fn scaled_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    let even = |n: u32| (n & !1).max(2);
    let w = width.min(max_width);
    let h = u64::from(height) * u64::from(w) / u64::from(width.max(1));
    (even(w), even(u32::try_from(h).unwrap_or(MAX_SIDE)))
}

fn encode_jpeg(frame: &ffmpeg::frame::Video, max_width: u32) -> Result<Vec<u8>, ThumbnailError> {
    let failed = |e: ffmpeg::Error| ThumbnailError::Write(e.to_string());
    let (w, h) = scaled_size(frame.width(), frame.height(), max_width);
    let mut scaler = scaling::Context::get(
        frame.format(),
        frame.width(),
        frame.height(),
        Pixel::YUVJ420P,
        w,
        h,
        scaling::Flags::BILINEAR,
    )
    .map_err(failed)?;
    let mut small = ffmpeg::frame::Video::empty();
    scaler.run(frame, &mut small).map_err(failed)?;
    small.set_pts(Some(0));

    let codec = ffmpeg::encoder::find(ffmpeg::codec::Id::MJPEG)
        .ok_or_else(|| ThumbnailError::Write("this FFmpeg has no JPEG encoder".into()))?;
    let mut encoder = ffmpeg::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .map_err(failed)?;
    encoder.set_width(w);
    encoder.set_height(h);
    encoder.set_format(Pixel::YUVJ420P);
    encoder.set_time_base((1, 25));
    let mut encoder = encoder.open_as(codec).map_err(failed)?;
    encoder.send_frame(&small).map_err(failed)?;
    encoder.send_eof().map_err(failed)?;
    let mut packet = ffmpeg::Packet::empty();
    encoder.receive_packet(&mut packet).map_err(failed)?;
    packet
        .data()
        .map(<[u8]>::to_vec)
        .filter(|jpeg| jpeg.starts_with(&[0xFF, 0xD8]))
        .ok_or_else(|| ThumbnailError::Write("the encoder gave no picture".into()))
}

/// Writes `bytes` beside `out`, syncs, renames onto `out`; nothing is left behind on failure.
fn write_whole(out: &Path, bytes: &[u8]) -> Result<(), ThumbnailError> {
    let mut part = out.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let written = (|| {
        let mut file = std::fs::File::create(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&part, out)
    })();
    written.map_err(|e| {
        // Ours, just made; a missing file is fine.
        let _ = std::fs::remove_file(&part);
        ThumbnailError::Write(e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_keeps_its_shape_with_even_sides_and_never_grows() {
        assert_eq!(scaled_size(1920, 1080, 640), (640, 360));
        assert_eq!(
            scaled_size(320, 180, 640),
            (320, 180),
            "smaller than the limit: kept"
        );
        assert_eq!(scaled_size(1919, 1079, 640), (640, 358));
        assert_eq!(scaled_size(3, 3, 640), (2, 2));
        assert_eq!(scaled_size(16_384, 1, 640), (640, 2));
    }
}
