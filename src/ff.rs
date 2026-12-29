//! The few `FFmpeg` fields ffmpeg-next has no safe accessor for, read through its raw pointers (the only `unsafe`
//! here besides [`crate::ass`]): a subtitle decoder's ASS header and canvas size, and a bitmap subtitle's pixels.

#![allow(
    unsafe_code,
    reason = "reads and sets FFmpeg struct fields ffmpeg-next doesn't wrap; every block says why"
)]

use ffmpeg_next as ffmpeg;

/// The ASS script header the decoder made (`AVCodecContext::subtitle_header`): an ASS track's own, or `FFmpeg`'s
/// default style for SRT, `WebVTT` and other text formats. `None` for bitmap formats, which have none.
pub fn subtitle_header(decoder: &ffmpeg::decoder::Subtitle) -> Option<Vec<u8>> {
    // SAFETY: `decoder` owns an open AVCodecContext for as long as the borrow lasts; avcodec sets
    // subtitle_header (and its size) when opening a text subtitle decoder and doesn't change it while we hold `&`.
    unsafe {
        let context = decoder.as_ptr();
        let header = (*context).subtitle_header;
        let size = usize::try_from((*context).subtitle_header_size).ok()?;
        if header.is_null() || size == 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(header, size).to_vec())
    }
}

/// The picture size bitmap subtitles are placed in (`AVCodecContext` width and height: PGS's composition size, a
/// DVD track's `size:`), if the decoder knows it yet.
pub fn canvas_size(decoder: &ffmpeg::decoder::Subtitle) -> Option<(u32, u32)> {
    // SAFETY: as above; width and height are plain ints of the open context.
    let (w, h) = unsafe {
        let context = decoder.as_ptr();
        ((*context).width, (*context).height)
    };
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)).filter(|&(w, h)| w > 0 && h > 0)
}

/// One bitmap subtitle rectangle in straight-alpha BGRA, at `(x, y)` in the subtitle's canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    /// Left edge in the canvas.
    pub x: u32,
    /// Top edge in the canvas.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height` BGRA pixels.
    pub bgra: Vec<u8>,
}

/// The largest bitmap rectangle we take, per side: subtitle canvases are at most a 4K/8K frame.
const MAX_SIDE: usize = 8192;

/// A bitmap rectangle's palette-indexed pixels as BGRA. `None` if they're missing or don't hold the size.
pub fn bitmap(rect: &ffmpeg::subtitle::Bitmap<'_>) -> Option<Bitmap> {
    // SAFETY: `rect` borrows an AVSubtitleRect inside a decoded AVSubtitle that outlives the borrow; for
    // SUBTITLE_BITMAP rects avcodec sets data[0] to `linesize[0] * h` palette indices and data[1] to `nb_colors`
    // native-endian 0xAARRGGBB words (AV_PIX_FMT_PAL8). Lengths are checked against those fields before use.
    unsafe {
        let raw = &*rect.as_ptr();
        let (w, h, stride) = (
            usize::try_from(raw.w).ok()?,
            usize::try_from(raw.h).ok()?,
            usize::try_from(raw.linesize[0]).ok()?,
        );
        let colours = usize::try_from(raw.nb_colors).ok()?.min(256);
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || stride < w {
            return None;
        }
        if raw.data[0].is_null() || raw.data[1].is_null() {
            return None;
        }
        let indices = std::slice::from_raw_parts(raw.data[0], stride * h);
        let palette: Vec<[u8; 4]> = std::slice::from_raw_parts(raw.data[1], colours * 4)
            .as_chunks::<4>()
            .0
            .iter()
            // 0xAARRGGBB in native order, so little-endian bytes are B, G, R, A.
            .map(|&word| u32::from_ne_bytes(word).to_le_bytes())
            .collect();
        let mut bgra = Vec::with_capacity(w * h * 4);
        for row in indices.chunks(stride) {
            for &index in row.iter().take(w) {
                bgra.extend(palette.get(usize::from(index)).unwrap_or(&[0; 4]));
            }
        }
        Some(Bitmap {
            x: u32::try_from(raw.x).ok()?,
            y: u32::try_from(raw.y).ok()?,
            width: u32::try_from(w).ok()?,
            height: u32::try_from(h).ok()?,
            bgra,
        })
    }
}

/// Lets the muxer choose the stream's codec tag: a tag copied from another container can be refused (an MP4 muxer
/// refuses most Matroska tags), and every muxer knows its own for the codec id.
pub(crate) fn clear_codec_tag(stream: &mut ffmpeg::format::stream::StreamMut) {
    // SAFETY: `stream` borrows a live AVStream of an output context we own; avformat allocates its codecpar with
    // it, and nothing else reads it until the header is written.
    unsafe {
        let stream = stream.as_mut_ptr();
        if !(*stream).codecpar.is_null() {
            (*(*stream).codecpar).codec_tag = 0;
        }
    }
}
