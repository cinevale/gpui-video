//! libass, the ASS/SSA renderer mpv uses, through a small binding of our own (the only `unsafe` here besides
//! [`crate::ff`]). One [`Ass`] owns a libass library, renderer and track; events go in as the decoder produces them
//! and [`Ass::render`] draws the ones showing at a time into one straight-alpha BGRA image.
//!
//! Owner and thread: the [`Player`](crate::Player) that shows the subtitle track, on whichever thread drives it
//! (libass has no thread affinity, but isn't thread-safe: `Ass` is `Send`, not `Sync`).

#![allow(unsafe_code, reason = "FFI to libass; every block says why it holds")]

use std::ffi::{c_char, c_int, c_longlong};
use std::ptr::NonNull;

#[repr(C)]
struct AssLibrary {
    _opaque: [u8; 0],
}

#[repr(C)]
struct AssRenderer {
    _opaque: [u8; 0],
}

#[repr(C)]
struct AssTrack {
    _opaque: [u8; 0],
}

/// `ASS_Image` from ass.h (libass 0.17, ABI-stable; later releases only add fields at the end).
#[repr(C)]
struct AssImage {
    w: c_int,
    h: c_int,
    stride: c_int,
    bitmap: *const u8,
    color: u32,
    dst_x: c_int,
    dst_y: c_int,
    next: *const AssImage,
    kind: c_int,
}

// Linked by build.rs through pkg-config (libass).
unsafe extern "C" {
    fn ass_library_init() -> *mut AssLibrary;
    fn ass_library_done(library: *mut AssLibrary);
    fn ass_renderer_init(library: *mut AssLibrary) -> *mut AssRenderer;
    fn ass_renderer_done(renderer: *mut AssRenderer);
    fn ass_set_frame_size(renderer: *mut AssRenderer, w: c_int, h: c_int);
    fn ass_set_storage_size(renderer: *mut AssRenderer, w: c_int, h: c_int);
    fn ass_set_pixel_aspect(renderer: *mut AssRenderer, par: f64);
    fn ass_set_font_scale(renderer: *mut AssRenderer, font_scale: f64);
    fn ass_set_fonts(
        renderer: *mut AssRenderer,
        default_font: *const c_char,
        default_family: *const c_char,
        provider: c_int,
        config: *const c_char,
        update: c_int,
    );
    fn ass_new_track(library: *mut AssLibrary) -> *mut AssTrack;
    fn ass_free_track(track: *mut AssTrack);
    fn ass_flush_events(track: *mut AssTrack);
    fn ass_process_codec_private(track: *mut AssTrack, data: *const c_char, size: c_int);
    fn ass_process_chunk(
        track: *mut AssTrack,
        data: *const c_char,
        size: c_int,
        timecode: c_longlong,
        duration: c_longlong,
    );
    fn ass_render_frame(
        renderer: *mut AssRenderer,
        track: *mut AssTrack,
        now: c_longlong,
        detect_change: *mut c_int,
    ) -> *const AssImage;
}

/// `ASS_FONTPROVIDER_AUTODETECT`: fontconfig on Linux, CoreText on macOS, DirectWrite on Windows.
const FONT_PROVIDER_AUTODETECT: c_int = 1;

/// The largest picture we render subtitles into, per side (an 8K display).
const MAX_SIDE: u32 = 8192;

/// A libass track and the renderer that draws it.
// Freed in Drop in the order libass needs: the track and renderer before the library they came from.
pub struct Ass {
    library: NonNull<AssLibrary>,
    renderer: NonNull<AssRenderer>,
    track: NonNull<AssTrack>,
    font_scale: f64,
}

// SAFETY: libass objects aren't tied to the thread that made them; `Ass` owns these three exclusively and every
// use goes through `&mut self`, so moving it to another thread can't race. It's deliberately not Sync.
unsafe impl Send for Ass {}

impl Ass {
    /// A renderer for a track whose script header (`[Script Info]`, `[V4+ Styles]`: a Matroska ASS track's
    /// codec private data, or the one `FFmpeg` makes for SRT and `WebVTT`) is `header`. `None` if libass can't
    /// start.
    pub fn new(header: &[u8]) -> Option<Self> {
        let size = c_int::try_from(header.len()).ok()?;
        // SAFETY: no arguments; returns an owned library or null.
        let library = NonNull::new(unsafe { ass_library_init() })?;
        // SAFETY: `library` is a live library; the renderer and track it returns are owned by us (or null).
        let renderer = NonNull::new(unsafe { ass_renderer_init(library.as_ptr()) });
        // SAFETY: as above.
        let track = NonNull::new(unsafe { ass_new_track(library.as_ptr()) });
        let (Some(renderer), Some(track)) = (renderer, track) else {
            // SAFETY: each pointer is freed once, here, children before the library.
            unsafe {
                if let Some(track) = track {
                    ass_free_track(track.as_ptr());
                }
                if let Some(renderer) = renderer {
                    ass_renderer_done(renderer.as_ptr());
                }
                ass_library_done(library.as_ptr());
            }
            return None;
        };
        // SAFETY: renderer and track are live; `header` is valid for `size` bytes and libass copies what it keeps;
        // null font names select its defaults.
        unsafe {
            ass_set_fonts(
                renderer.as_ptr(),
                std::ptr::null(),
                c"sans-serif".as_ptr(),
                FONT_PROVIDER_AUTODETECT,
                std::ptr::null(),
                1,
            );
            ass_process_codec_private(track.as_ptr(), header.as_ptr().cast(), size);
        }
        Some(Self {
            library,
            renderer,
            track,
            font_scale: 1.0,
        })
    }

    /// Adds one event: a Matroska-style ASS line (`ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`),
    /// shown from `start_ms` for `duration_ms`. libass skips an event whose `ReadOrder` it already has.
    pub fn add_event(&mut self, line: &[u8], start_ms: i64, duration_ms: i64) {
        let Ok(size) = c_int::try_from(line.len()) else {
            return;
        };
        // SAFETY: the track is live; `line` is valid for `size` bytes and libass copies it.
        unsafe {
            ass_process_chunk(
                self.track.as_ptr(),
                line.as_ptr().cast(),
                size,
                start_ms,
                duration_ms,
            );
        }
    }

    /// Drops every event (a live caption replacing the one showing).
    pub fn clear_events(&mut self) {
        // SAFETY: the track is live; libass frees its events and keeps the track.
        unsafe { ass_flush_events(self.track.as_ptr()) };
    }

    /// How much larger (or smaller) the text is drawn than the track styles it: 1 as written.
    #[must_use]
    pub fn font_scale(&self) -> f64 {
        self.font_scale
    }

    /// Draws the text `scale` times its styled size (VLC's text size); the next render draws it so.
    pub fn set_font_scale(&mut self, scale: f64) {
        self.font_scale = scale;
        // SAFETY: the renderer is live and ours (`&mut self`); libass copies the number.
        unsafe { ass_set_font_scale(self.renderer.as_ptr(), scale) };
    }

    /// Draws what shows at `now_ms` for a picture shown at `frame` pixels from a video stored at `storage`
    /// pixels: a `frame`-sized straight-alpha BGRA image and the box its text covers in it (`x, y, width,
    /// height`), `None` if nothing shows, and whether it changed since the last call.
    pub fn render(
        &mut self,
        now_ms: i64,
        frame: (u32, u32),
        storage: (u32, u32),
    ) -> (Option<(Vec<u8>, TextBox)>, bool) {
        let side = |v: u32| c_int::try_from(v.clamp(1, MAX_SIDE)).unwrap_or(1);
        let (w, h) = (side(frame.0), side(frame.1));
        let mut changed: c_int = 0;
        // SAFETY: renderer and track are live and ours; the images returned stay valid until the next
        // ass_render_frame call or until the renderer is freed, and both need `&mut self`, which `blend` doesn't
        // outlive.
        let images = unsafe {
            ass_set_frame_size(self.renderer.as_ptr(), w, h);
            ass_set_storage_size(self.renderer.as_ptr(), side(storage.0), side(storage.1));
            // Square pixels on screen, as mpv draws text subtitles (the display's pixel aspect): libass would else
            // derive it from frame vs storage size and squash the text when the picture is cropped or reshaped.
            ass_set_pixel_aspect(self.renderer.as_ptr(), 1.0);
            ass_render_frame(
                self.renderer.as_ptr(),
                self.track.as_ptr(),
                now_ms,
                &raw mut changed,
            )
        };
        if images.is_null() {
            return (None, changed != 0);
        }
        let (w, h) = (w.unsigned_abs() as usize, h.unsigned_abs() as usize);
        let mut bgra = vec![0u8; w * h * 4];
        let mut covered: Option<(usize, usize, usize, usize)> = None;
        let mut image = images;
        while !image.is_null() {
            // SAFETY: a non-null pointer from the list libass just returned (see above).
            let current = unsafe { &*image };
            // SAFETY: libass gives `bitmap` as `stride * h` bytes (the last row may be shorter, but never shorter
            // than `w`), so this length stays inside it.
            let bitmap = unsafe { image_bytes(current) };
            blend(&mut bgra, w, h, current, bitmap);
            if let Some((x0, y0, x1, y1)) = clipped(current, w, h) {
                covered = Some(covered.map_or((x0, y0, x1, y1), |(a, b, c, d)| {
                    (a.min(x0), b.min(y0), c.max(x1), d.max(y1))
                }));
            }
            image = current.next;
        }
        let Some((x0, y0, x1, y1)) = covered else {
            // Only empty pieces: nothing to show.
            return (None, changed != 0);
        };
        // Inside the frame, which is at most MAX_SIDE a side.
        let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
        let text_box = TextBox {
            x: n(x0),
            y: n(y0),
            width: n(x1 - x0),
            height: n(y1 - y0),
        };
        (Some((bgra, text_box)), changed != 0)
    }
}

/// Where drawn text sits in its frame, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One libass piece's rectangle inside a `w` x `h` frame (`x0, y0, x1, y1`, ends excluded); `None` if it's empty
/// there.
fn clipped(image: &AssImage, w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let x0 = usize::try_from(image.dst_x).ok()?;
    let y0 = usize::try_from(image.dst_y).ok()?;
    let x1 = x0.saturating_add(usize::try_from(image.w).ok()?).min(w);
    let y1 = y0.saturating_add(usize::try_from(image.h).ok()?).min(h);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}

/// The alpha bytes of one libass image: `stride * (h - 1) + w`.
///
/// # Safety
/// `image` must come from the list `ass_render_frame` returned, before the next call or the renderer's end.
unsafe fn image_bytes(image: &AssImage) -> &[u8] {
    let (Ok(w), Ok(h), Ok(stride)) = (
        usize::try_from(image.w),
        usize::try_from(image.h),
        usize::try_from(image.stride),
    ) else {
        return &[];
    };
    if image.bitmap.is_null() || w == 0 || h == 0 || stride < w {
        return &[];
    }
    // SAFETY: the caller's guarantee; the length is what libass allocated (see above).
    unsafe { std::slice::from_raw_parts(image.bitmap, stride * (h - 1) + w) }
}

/// Composites one libass image (an alpha mask in one colour) over a straight-alpha BGRA canvas.
fn blend(canvas: &mut [u8], width: usize, height: usize, image: &AssImage, bitmap: &[u8]) {
    let [red, green, blue, transparency] = image.color.to_be_bytes();
    let opacity = 255 - u32::from(transparency);
    let (Ok(x0), Ok(y0), Ok(w), Ok(h), Ok(stride)) = (
        usize::try_from(image.dst_x),
        usize::try_from(image.dst_y),
        usize::try_from(image.w),
        usize::try_from(image.h),
        usize::try_from(image.stride),
    ) else {
        return;
    };
    for row in 0..h.min(height.saturating_sub(y0)) {
        for col in 0..w.min(width.saturating_sub(x0)) {
            let Some(&mask) = bitmap.get(row * stride + col) else {
                return;
            };
            let alpha = u32::from(mask) * opacity / 255;
            if alpha == 0 {
                continue;
            }
            let at = ((y0 + row) * width + x0 + col) * 4;
            let Some(pixel) = canvas.get_mut(at..at + 4) else {
                return;
            };
            over(pixel, [blue, green, red], alpha);
        }
    }
}

/// `src` at `alpha` (0-255) over a straight-alpha BGRA pixel.
fn over(pixel: &mut [u8], src: [u8; 3], alpha: u32) {
    let below = u32::from(pixel[3]) * (255 - alpha) / 255;
    let out = alpha + below;
    if out == 0 {
        return;
    }
    for (channel, &value) in pixel.iter_mut().zip(&src) {
        let mixed = (u32::from(value) * alpha + u32::from(*channel) * below) / out;
        *channel = u8::try_from(mixed).unwrap_or(u8::MAX);
    }
    pixel[3] = u8::try_from(out).unwrap_or(u8::MAX);
}

impl Drop for Ass {
    fn drop(&mut self) {
        // SAFETY: all three are ours and freed once, the track and renderer before their library.
        unsafe {
            ass_free_track(self.track.as_ptr());
            ass_renderer_done(self.renderer.as_ptr());
            ass_library_done(self.library.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &[u8] = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, \
Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
MarginV, Encoding\nStyle: Default,DejaVu Sans,40,&H000000FF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,\
1,0,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

    #[test]
    fn events_show_only_in_their_time_in_their_colour() {
        let mut ass = Ass::new(HEADER).expect("libass starts");
        ass.add_event(b"0,0,Default,,0,0,0,,Red text", 1000, 2000);
        let size = (640, 360);
        assert_eq!(ass.render(500, size, size).0, None, "before the event");
        let (shown, changed) = ass.render(1500, size, size);
        let (shown, text_box) = shown.expect("the event shows");
        assert!(changed);
        assert_eq!(shown.len(), 640 * 360 * 4);
        // The box covers every drawn pixel, and the text sits at the bottom.
        for (i, p) in shown.chunks(4).enumerate() {
            let (x, y) = (
                u32::try_from(i % 640).unwrap(),
                u32::try_from(i / 640).unwrap(),
            );
            if p[3] > 0 {
                assert!(
                    (text_box.x..text_box.x + text_box.width).contains(&x)
                        && (text_box.y..text_box.y + text_box.height).contains(&y),
                    "({x}, {y}) outside {text_box:?}"
                );
            }
        }
        assert!(
            text_box.y > 180 && text_box.y + text_box.height <= 360,
            "{text_box:?}"
        );
        let opaque: Vec<&[u8]> = shown.chunks(4).filter(|p| p[3] == 255).collect();
        assert!(opaque.len() > 100, "text drawn");
        // The style's primary colour is &H000000FF (ASS is BGR): red, so BGRA 0, 0, 255.
        assert!(opaque.iter().all(|p| p[..3] == [0, 0, 255]), "red text");
        assert!(!ass.render(1600, size, size).1, "unchanged");
        assert_eq!(ass.render(3500, size, size).0, None, "after the event");
        // The same event again (same ReadOrder) doesn't draw twice.
        ass.add_event(b"0,0,Default,,0,0,0,,Red text", 1000, 2000);
        let again = ass.render(1500, size, size).0.expect("still shows");
        assert_eq!(again.0, shown);
    }

    /// Columns between the first and last drawn pixel.
    fn text_width(bgra: &[u8], width: usize) -> usize {
        let columns: Vec<usize> = bgra
            .chunks(4)
            .enumerate()
            .filter(|(_, p)| p[3] > 0)
            .map(|(i, _)| i % width)
            .collect();
        columns.iter().max().unwrap_or(&0) - columns.iter().min().unwrap_or(&0)
    }

    #[test]
    fn text_keeps_its_shape_when_the_picture_is_cropped() {
        let mut ass = Ass::new(HEADER).expect("libass starts");
        ass.add_event(b"0,0,Default,,0,0,0,,Wide text", 0, 2000);
        let whole = ass.render(100, (640, 360), (640, 360)).0.expect("shows").0;
        // A 4:3 crop of the 16:9 video: shown 480x360, the video still stored at 640x360.
        let cropped = ass.render(100, (480, 360), (640, 360)).0.expect("shows").0;
        let (a, b) = (text_width(&whole, 640), text_width(&cropped, 480));
        assert!(a > 100 && a.abs_diff(b) <= 2, "{a} vs {b} columns");
    }

    #[test]
    fn blending_is_straight_alpha_over() {
        let mut pixel = [0, 0, 0, 0];
        over(&mut pixel, [10, 20, 30], 255);
        assert_eq!(pixel, [10, 20, 30, 255]);
        over(&mut pixel, [110, 120, 130], 0);
        assert_eq!(pixel, [10, 20, 30, 255]);
        let mut half = [0, 0, 0, 0];
        over(&mut half, [200, 100, 0], 128);
        assert_eq!(half, [200, 100, 0, 128]);
    }
}
