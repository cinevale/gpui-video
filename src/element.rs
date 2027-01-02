//! `VideoView`: a GPUI view that owns a [`Player`] and draws its frames.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Bounds, ContentMask, Context, Corners, DevicePixels, ImageFrame, IntoElement, ParentElement,
    Pixels, Render, RenderImage, Size, Styled, VideoSurface, Window, canvas, div, point, px, size,
};

use crate::convert::VideoFrame;
use crate::player::{Player, State};
use crate::subtitles::SubtitleImage;

/// The picture being shown: a YUV surface, or a BGRA image for the RGBA frames lumina makes of other formats.
#[derive(Clone)]
enum Picture {
    Surface(VideoSurface),
    Image(Arc<RenderImage>),
}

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
    /// Time spent repacking frames into surfaces, in total.
    pub convert_total: Duration,
    /// The slowest frame's repack.
    pub convert_max: Duration,
    /// When the latest frame was drawn.
    pub last_frame_at: Option<Instant>,
    /// The longest wall-clock wait between two drawn frames (a stall or a dropped run shows up here).
    pub max_frame_gap: Duration,
}

/// A player drawn into a GPUI window with `paint_surface`, scaled to fit with its aspect ratio kept (black bars).
///
/// Every repaint polls the player; a new frame is repacked once into a [`VideoSurface`] (RGBA frames, which lumina
/// makes of 4:2:2, 4:4:4, 12-bit and full-range video, into a BGRA image instead) and kept, so a repaint
/// without a new frame draws a clone of it (GPUI then doesn't upload it again). While the player is opening or
/// playing, it asks GPUI for the next frame.
///
/// With `hwdec`, open its player with `Player::open_with(.., decoding_for(window, cx).await)`: frames that are dmabufs
/// go to the renderer as they are.
///
/// Open its window with `WindowOptions { inactive_frame_interval: None, .. }`: GPUI otherwise repaints an
/// unfocused window at about 30 fps, and lumina, polled below the video's frame rate, hands out every frame in
/// turn instead of skipping, so the picture falls behind the sound (seen with 30 fps media under Xvfb).
pub struct VideoView {
    player: Player,
    frame: Option<Picture>,
    // A seek while paused: keep polling until its frame arrives.
    awaiting_frame: bool,
    error: Option<String>,
    stats: Stats,
    // Width:height shapes for cropping and for the picture's aspect, like the C++ player's crop and aspect menus.
    crop: Option<f32>,
    aspect: Option<f32>,
    adjust: gpui::PictureAdjust,
    // The subtitles shown (the primary's, the secondary's), and the GPUI images made of them.
    subtitle: Option<(SubtitleImage, Arc<RenderImage>)>,
    subtitle_secondary: Option<(SubtitleImage, Arc<RenderImage>)>,
    // The size the picture was last painted at, in device pixels: what subtitles are rendered for. Written by the
    // paint closure, read by the next render (one repaint late after a resize).
    display: Rc<Cell<(u32, u32)>>,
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
            crop: None,
            aspect: None,
            adjust: gpui::PictureAdjust::NONE,
            subtitle: None,
            subtitle_secondary: None,
            display: Rc::default(),
        }
    }

    /// Cuts the picture to a width:height shape (e.g. `2.35`), keeping its middle, like mpv's `video-crop` as
    /// the C++ player sets it; `None`, zero, negative or not-a-number shows it whole. Call `cx.notify()` after.
    pub fn set_crop(&mut self, shape: Option<f32>) {
        self.crop = self::shape(shape);
    }

    /// Shows the picture in a width:height shape (e.g. `4.0 / 3.0`), stretching it, like mpv's
    /// `video-aspect-override`; `None` (or an unusable number) keeps the picture's own. Call `cx.notify()` after.
    pub fn set_aspect(&mut self, shape: Option<f32>) {
        self.aspect = self::shape(shape);
    }

    /// Adjusts the picture as it's drawn (VLC's Adjust Image: brightness, contrast, saturation, hue, gamma), on the
    /// GPU. Frames drawn as images (RGBA sources, rare) aren't adjusted. Call `cx.notify()` after.
    pub fn set_picture_adjust(&mut self, adjust: gpui::PictureAdjust) {
        self.adjust = adjust.clamped();
    }

    /// The picture's adjustment.
    #[must_use]
    pub fn picture_adjust(&self) -> gpui::PictureAdjust {
        self.adjust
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

    /// Prepares `frame` for drawing; an image it replaces goes back in `replaced`, to drop from GPUI's atlas.
    fn show(
        &mut self,
        frame: &VideoFrame,
        replaced: &mut Option<Arc<RenderImage>>,
    ) -> Result<(), String> {
        let started = Instant::now();
        let picture = if frame.format.is_yuv() {
            Picture::Surface(frame.to_surface().map_err(|e| e.to_string())?)
        } else {
            let bgra = frame.to_bgra().map_err(|e| e.to_string())?;
            let image = ImageFrame::from_bgra(frame.width, frame.height, bgra, Duration::ZERO)
                .map_err(|e| e.to_string())?;
            Picture::Image(Arc::new(RenderImage::from_frames([image])))
        };
        if let Some(Picture::Image(old)) = self.frame.replace(picture) {
            *replaced = Some(old);
        }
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

    /// Takes the subtitles showing now from the player, as GPUI images (each made again only when it changed; the
    /// one it replaces is freed from GPUI's atlas).
    fn update_subtitle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.player.subtitles(self.display.get());
        update_image(&mut self.subtitle, wanted.primary, window, cx);
        update_image(&mut self.subtitle_secondary, wanted.secondary, window, cx);
    }
}

/// `shown` becomes `wanted`, its GPUI image made again only when the pixels changed; the one it replaces is freed
/// from GPUI's atlas.
fn update_image(
    shown: &mut Option<(SubtitleImage, Arc<RenderImage>)>,
    wanted: Option<SubtitleImage>,
    window: &mut Window,
    cx: &mut Context<VideoView>,
) {
    let same = match (&wanted, &*shown) {
        (Some(new), Some((old, _))) => Arc::ptr_eq(&new.bgra, &old.bgra) && new == old,
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    let image = wanted.and_then(|sub| {
        let frame =
            ImageFrame::from_bgra(sub.width, sub.height, sub.bgra.to_vec(), Duration::ZERO).ok()?;
        Some((sub, Arc::new(RenderImage::from_frames([frame]))))
    });
    if let Some((_, old)) = std::mem::replace(shown, image) {
        cx.drop_image(old, Some(window));
    }
}

/// When the frame being painted reaches the screen. GPUI keeps the last frame's target between frame callbacks, so a
/// paint outside one (the first paint, input) can be handed a time already past: that would anchor a silent clip's
/// clock early and make it race to catch up.
fn shown_at(target: Option<Instant>, now: Instant) -> Instant {
    target.map_or(now, |target| target.max(now))
}

impl Render for VideoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut replaced = None;
        #[cfg(feature = "hwdec")]
        if needs_cpu_frames(self.player.decoding(), window.gpu_specs().as_ref()) {
            self.player.use_cpu_frames();
        }
        let shown_at = shown_at(window.next_frame_target(), Instant::now());
        match self.player.poll_at(shown_at) {
            Ok(Some(frame)) => {
                self.awaiting_frame = false;
                self.error = self.show(&frame, &mut replaced).err();
            }
            Ok(None) => {}
            Err(e) => self.error = Some(e.to_string()),
        }
        // Each RGBA frame is a new image in GPUI's sprite atlas: free the one it replaced.
        // shortcut: the last image stays in the atlas after the view is dropped (Drop has no window), until the
        // window closes; free it there if views come and go in a long-lived window.
        if let Some(old) = replaced {
            cx.drop_image(old, Some(window));
        }
        self.update_subtitle(window, cx);
        let state = self.player.state();
        if matches!(state, State::Opening | State::Playing | State::Buffering)
            || (self.awaiting_frame && state == State::Paused)
        {
            window.request_animation_frame();
        }

        // A canvas, not GPUI's `surface()`: that element only fits the frame into its own bounds, while crop draws the
        // whole frame past the shown rectangle under a content mask, and subtitles and the display size need the
        // bounds the picture was painted at.
        let frame = self.frame.clone();
        let subtitle = self.subtitle.clone();
        let subtitle_secondary = self.subtitle_secondary.clone();
        let display = Rc::clone(&self.display);
        let (crop, aspect, adjust) = (self.crop, self.aspect, self.adjust);
        div().size_full().bg(gpui::black()).child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    let Some(frame) = frame else { return };
                    let size = match &frame {
                        Picture::Surface(surface) => turned(surface.size(), adjust.transform),
                        Picture::Image(image) => image.size(0),
                    };
                    let (shown, whole) = layout(bounds, size, crop, aspect);
                    match frame {
                        // The whole frame is drawn scaled so its cropped part fills `shown`; the mask cuts the rest.
                        Picture::Surface(surface) => window.with_content_mask(
                            Some(ContentMask { bounds: shown }),
                            |window| {
                                window.paint_adjusted_surface(whole, surface, adjust);
                            },
                        ),
                        Picture::Image(image) => {
                            // An image the atlas can't take is skipped; the next frame tries again.
                            let _ = window.paint_image(
                                shown,
                                whole,
                                Corners::default(),
                                image,
                                0,
                                false,
                            );
                        }
                    }
                    // Subtitles are drawn for the size the picture is shown at; the next repaint uses it.
                    let scale = window.scale_factor();
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "on-screen sizes, rounded, far below u32::MAX and never negative"
                    )]
                    let device = |p: Pixels| (f32::from(p) * scale).round().max(0.0) as u32;
                    display.set((device(shown.size.width), device(shown.size.height)));
                    // The secondary after the primary, over it where they'd meet.
                    for (placed, image) in subtitle.into_iter().chain(subtitle_secondary) {
                        let bounds = place(shown, &placed);
                        // As for frames: skipped if the atlas can't take it.
                        let _ =
                            window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
                    }
                },
            )
            .size_full(),
        )
    }
}

/// How to decode for players shown in `window` (feature `hwdec`): on the GPU with frames handed to the renderer as
/// dmabufs when it can import them, else on the GPU with frames copied to CPU memory. Call it with the window a
/// [`VideoView`] goes in, await the task (off the UI thread: it may probe the decoder), and open its player with
/// [`Player::open_with`]. The task is ready at once when there's nothing to probe (macOS, or a renderer that can't
/// import dmabufs).
///
/// "Can import" is the renderer saying it imports dmabufs (`GpuSpecs::supports_dmabuf_video`) and running on a GPU
/// of the same maker as the one VA-API decodes on: another GPU can't sample the decoder's tiled memory (NVIDIA's
/// Vulkan driver refuses Intel's VA-API surfaces), and hwmedia's dmabuf frames carry no CPU copy to fall back on.
#[cfg(feature = "hwdec")]
pub fn decoding_for(window: &Window, cx: &gpui::App) -> gpui::Task<crate::Decoding> {
    #[cfg(target_os = "linux")]
    let vendor = crate::player::vaapi_vendor;
    #[cfg(not(target_os = "linux"))]
    let vendor = || None;
    match decide(window.gpu_specs(), vendor) {
        Ok(decoding) => gpui::Task::ready(decoding),
        Err(probe) => cx.background_executor().spawn(async move { probe() }),
    }
}

/// Starts the hardware decoder's one-time setup on a worker; call it when the app starts and keep the task. On macOS
/// hwmedia probes every codec the first time a player opens (about 0.56 s on an M-series Mac: trial sessions for
/// each codec, the encoders and audio), and every later player opens in milliseconds; started early, that wait is
/// over before the user picks a video. Nothing to do elsewhere: on Linux [`decoding_for`] probes off the UI thread.
#[cfg(feature = "hwdec")]
pub fn prepare_hardware_decoding(cx: &gpui::App) -> gpui::Task<()> {
    #[cfg(target_os = "macos")]
    return cx.background_executor().spawn(async {
        // Cached by hwmedia for the process (apple::backend's probe), so lumina's providers reuse it.
        drop(hwmedia::default_backend());
    });
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cx;
        gpui::Task::ready(())
    }
}

/// [`decoding_for`]'s answer when it needs no decoder probe, else the probe as a job for a worker: the first vendor
/// ask opens VA-API (milliseconds to longer, depending on the driver), so it never runs on the caller's thread.
#[cfg(feature = "hwdec")]
fn decide<V: FnOnce() -> Option<u16> + Send + 'static>(
    specs: Option<gpui::GpuSpecs>,
    vendor: V,
) -> Result<crate::Decoding, impl FnOnce() -> crate::Decoding + Send + 'static> {
    if !specs.as_ref().is_some_and(|s| s.supports_dmabuf_video) {
        return Ok(crate::Decoding::Hardware);
    }
    Err(move || choose(specs.as_ref(), vendor))
}

/// Whether a zero-copy player must switch to CPU frames: the renderer no longer imports dmabufs (it refused one,
/// or recovered onto another GPU), and hardware decoders attach no CPU copy, so the picture would stay black.
#[cfg(feature = "hwdec")]
fn needs_cpu_frames(decoding: crate::Decoding, specs: Option<&gpui::GpuSpecs>) -> bool {
    decoding == crate::Decoding::HardwareZeroCopy
        && !specs.is_some_and(|specs| specs.supports_dmabuf_video)
}

/// [`decoding_for`]'s choice from the renderer's specs and the decoder's PCI vendor (asked only when it matters).
// shortcut: matches the maker by name in the renderer's device name, as GPUI gives no PCI id or DRM node; two GPUs
// of one maker (an iGPU and a discrete card) would pass. Compare devices once GPUI exposes one.
#[cfg(feature = "hwdec")]
fn choose(specs: Option<&gpui::GpuSpecs>, vendor: impl FnOnce() -> Option<u16>) -> crate::Decoding {
    let Some(specs) = specs.filter(|s| s.supports_dmabuf_video) else {
        return crate::Decoding::Hardware;
    };
    let maker = match vendor() {
        Some(0x8086) => "intel",
        Some(0x1002) => "amd",
        Some(0x10de) => "nvidia",
        _ => return crate::Decoding::Hardware,
    };
    if specs.device_name.to_ascii_lowercase().contains(maker) {
        crate::Decoding::HardwareZeroCopy
    } else {
        crate::Decoding::Hardware
    }
}

/// Where a subtitle image goes: its canvas scaled to the height of the area the picture is shown in, its shape
/// kept and centred across, as mpv letter-boxes bitmap subtitles (`osd_rescale_bitmaps` with a negative
/// `compensate_par`), so a crop or aspect change doesn't squash them. Text canvases already have the area's shape.
fn place(shown: Bounds<Pixels>, image: &SubtitleImage) -> Bounds<Pixels> {
    #[allow(clippy::cast_precision_loss, reason = "picture sizes are exact in f32")]
    let f = |v: u32| v as f32;
    let scale = f32::from(shown.size.height) / f(image.canvas.1.max(1));
    let left = (f32::from(shown.size.width) - f(image.canvas.0) * scale) / 2.0;
    Bounds {
        origin: point(
            shown.origin.x + px(left + f(image.x) * scale),
            shown.origin.y + px(f(image.y) * scale),
        ),
        size: size(px(f(image.width) * scale), px(f(image.height) * scale)),
    }
}

/// Where a frame of `frame` pixels goes in `bounds`: the rectangle shown (fitted with black bars, in the
/// `aspect` shape if given, else the cropped picture's own), and where the whole frame must be drawn so that
/// its middle part in the `crop` shape (if given) fills it.
// shortcut: treats pixels as square, as the C++ player's crop does; anamorphic files need the pixel aspect.
fn layout(
    bounds: Bounds<Pixels>,
    frame: Size<DevicePixels>,
    crop: Option<f32>,
    aspect: Option<f32>,
) -> (Bounds<Pixels>, Bounds<Pixels>) {
    #[allow(clippy::cast_precision_loss, reason = "video sizes are exact in f32")]
    let (w, h) = (frame.width.0.max(1) as f32, frame.height.0.max(1) as f32);
    let (cw, ch) = match crop {
        Some(shape) if shape > w / h => (w, w / shape),
        Some(shape) => (h * shape, h),
        None => (w, h),
    };
    let shape = aspect.unwrap_or(cw / ch);
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let (sw, sh) = if bw / bh > shape {
        (bh * shape, bh)
    } else {
        (bw, bw / shape)
    };
    let shown = Bounds {
        origin: point(
            bounds.origin.x + px((bw - sw) / 2.0),
            bounds.origin.y + px((bh - sh) / 2.0),
        ),
        size: size(px(sw), px(sh)),
    };
    let (sx, sy) = (sw / cw, sh / ch);
    let whole = Bounds {
        origin: point(
            shown.origin.x - px((w - cw) / 2.0 * sx),
            shown.origin.y - px((h - ch) / 2.0 * sy),
        ),
        size: size(px(w * sx), px(h * sy)),
    };
    (shown, whole)
}

/// A frame's size as drawn: sides swapped by a quarter turn or a diagonal mirror (the shader turns the picture inside
/// the box it's given).
fn turned(frame: Size<DevicePixels>, transform: gpui::PictureTransform) -> Size<DevicePixels> {
    if transform.swaps_sides() {
        size(frame.height, frame.width)
    } else {
        frame
    }
}

/// A width:height shape that can be used: finite and positive.
fn shape(ratio: Option<f32>) -> Option<f32> {
    ratio.filter(|r| r.is_finite() && *r > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_already_past_is_shown_now() {
        let now = Instant::now();
        let later = now + std::time::Duration::from_millis(8);
        assert_eq!(super::shown_at(Some(later), now), later);
        assert_eq!(super::shown_at(None, now), now);
        let earlier = now
            .checked_sub(std::time::Duration::from_secs(5))
            .unwrap_or(now);
        assert_eq!(super::shown_at(Some(earlier), now), now);
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    fn close(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
        let n = |p: Pixels| f32::from(p);
        [
            (a.origin.x, b.origin.x),
            (a.origin.y, b.origin.y),
            (a.size.width, b.size.width),
            (a.size.height, b.size.height),
        ]
        .iter()
        .all(|&(p, q)| (n(p) - n(q)).abs() < 0.01)
    }

    #[test]
    fn subtitles_keep_their_shape_in_a_cropped_picture() {
        let image = |x, y, width, height, canvas| SubtitleImage {
            width,
            height,
            x,
            y,
            canvas,
            bgra: Arc::from([]),
        };
        // A 1920x1080 bitmap canvas in a 4:3 crop shown at 960x720 from x=160: scaled by 720/1080, centred.
        let shown = rect(160.0, 0.0, 960.0, 720.0);
        let placed = place(shown, &image(660, 900, 600, 90, (1920, 1080)));
        let s = 720.0 / 1080.0;
        let left = 160.0 + (960.0 - 1920.0 * s) / 2.0;
        assert!(
            close(
                placed,
                rect(left + 660.0 * s, 900.0 * s, 600.0 * s, 90.0 * s)
            ),
            "{placed:?}"
        );
        // Text is rendered at the shown size (here at scale 2): it lands where it was drawn, unscaled.
        let placed = place(shown, &image(100, 1300, 800, 80, (1920, 1440)));
        assert!(close(placed, rect(210.0, 650.0, 400.0, 40.0)), "{placed:?}");
    }

    #[cfg(feature = "hwdec")]
    #[test]
    fn zero_copy_switches_to_cpu_frames_when_the_renderer_stops_importing() {
        use crate::Decoding::{Hardware, HardwareZeroCopy, Software};
        let specs = |dmabuf: bool| gpui::GpuSpecs {
            is_software_emulated: false,
            device_name: "Intel(R) UHD Graphics (TGL GT1)".into(),
            driver_name: String::new(),
            driver_info: String::new(),
            supports_dmabuf_video: dmabuf,
        };
        assert!(!needs_cpu_frames(HardwareZeroCopy, Some(&specs(true))));
        assert!(needs_cpu_frames(HardwareZeroCopy, Some(&specs(false))));
        assert!(needs_cpu_frames(HardwareZeroCopy, None));
        assert!(!needs_cpu_frames(Hardware, Some(&specs(false))));
        assert!(!needs_cpu_frames(Software, None));
    }

    #[cfg(feature = "hwdec")]
    #[test]
    fn zero_copy_only_on_a_renderer_that_imports_the_decoders_dmabufs() {
        use crate::Decoding::{Hardware, HardwareZeroCopy};
        let specs = |name: &str, dmabuf: bool| gpui::GpuSpecs {
            is_software_emulated: false,
            device_name: name.into(),
            driver_name: String::new(),
            driver_info: String::new(),
            supports_dmabuf_video: dmabuf,
        };
        let intel = specs("Intel(R) UHD Graphics (TGL GT1)", true);
        let nvidia = specs("NVIDIA GeForce RTX 3060 Laptop GPU", true);
        let intel_gl = specs("Mesa Intel(R) UHD Graphics (TGL GT1)", false);
        assert_eq!(choose(Some(&intel), || Some(0x8086)), HardwareZeroCopy);
        assert_eq!(choose(Some(&nvidia), || Some(0x8086)), Hardware);
        assert_eq!(choose(Some(&intel_gl), || Some(0x8086)), Hardware);
        assert_eq!(choose(Some(&intel), || None), Hardware);
        assert_eq!(choose(Some(&intel), || Some(0x1234)), Hardware);
        assert_eq!(choose(None, || Some(0x8086)), Hardware);
        assert_eq!(
            choose(
                Some(&specs("AMD Radeon RX 6600 (RADV NAVI23)", true)),
                || Some(0x1002)
            ),
            HardwareZeroCopy
        );
        // The decoder isn't probed (VA-API opened) for a renderer that can't import anyway.
        assert_eq!(
            choose(Some(&intel_gl), || panic!("probed for a GL renderer")),
            Hardware
        );
    }

    /// The decoder probe never runs on the thread that asks (the UI thread, in an app): it comes back as a job for a
    /// worker, and a renderer that can't import dmabufs gets its answer without one.
    #[cfg(feature = "hwdec")]
    #[test]
    fn the_decoder_is_probed_off_the_calling_thread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let specs = |dmabuf: bool| gpui::GpuSpecs {
            is_software_emulated: false,
            device_name: "Intel(R) UHD Graphics (TGL GT1)".into(),
            driver_name: String::new(),
            driver_info: String::new(),
            supports_dmabuf_video: dmabuf,
        };
        let probed = Arc::new(AtomicBool::new(false));
        let decided = decide(Some(specs(true)), {
            let probed = Arc::clone(&probed);
            move || {
                probed.store(true, Ordering::SeqCst);
                Some(0x8086)
            }
        });
        assert!(
            !probed.load(Ordering::SeqCst),
            "the probe ran on the calling thread"
        );
        let Err(probe) = decided else {
            panic!("a dmabuf renderer needs the probe");
        };
        // The job runs on a worker in decoding_for; here, any other thread.
        let decoding = std::thread::spawn(probe).join().expect("the probe job");
        assert_eq!(decoding, crate::Decoding::HardwareZeroCopy);
        assert!(probed.load(Ordering::SeqCst));
        assert_eq!(
            decide(Some(specs(false)), || panic!(
                "probed for a renderer that can't import"
            ))
            .ok(),
            Some(crate::Decoding::Hardware)
        );
    }

    #[test]
    fn crop_and_aspect_place_the_picture() {
        let window = rect(0.0, 0.0, 1280.0, 720.0);
        let hd = size(DevicePixels(1920), DevicePixels(1080));
        // Nothing asked: the frame fits the window.
        let (shown, whole) = layout(window, hd, None, None);
        assert!(close(shown, window) && close(whole, window));
        // A 2.35:1 crop keeps the middle: bars above and below, the frame's full width.
        let (shown, whole) = layout(window, hd, Some(2.35), None);
        let height = 1280.0 / 2.35;
        assert!(close(
            shown,
            rect(0.0, (720.0 - height) / 2.0, 1280.0, height)
        ));
        assert!(close(whole, window), "{whole:?}");
        // A 4:3 crop of 16:9 trims the sides; the kept middle fills the window's height.
        let (shown, whole) = layout(window, hd, Some(4.0 / 3.0), None);
        assert!(close(shown, rect(160.0, 0.0, 960.0, 720.0)));
        assert!(close(whole, rect(0.0, 0.0, 1280.0, 720.0)), "{whole:?}");
        // A 4:3 aspect squeezes the whole frame into a 4:3 box.
        let (shown, whole) = layout(window, hd, None, Some(4.0 / 3.0));
        assert!(close(shown, rect(160.0, 0.0, 960.0, 720.0)) && close(whole, shown));
        // Both: the 4:3 middle, stretched to 2:1.
        let (shown, whole) = layout(window, hd, Some(4.0 / 3.0), Some(2.0));
        assert!(close(shown, rect(0.0, 40.0, 1280.0, 640.0)));
        // The 1440 px middle is scaled to 1280, so the 1920 px frame is 1706.67 wide, 213.33 left of the window.
        assert!(
            close(whole, rect(-213.333, 40.0, 1706.667, 640.0)),
            "{whole:?}"
        );
        // A quarter turn fits the frame standing up: a 9:16 box in the middle.
        let standing = turned(hd, gpui::PictureTransform::Rotate90);
        let (shown, whole) = layout(window, standing, None, None);
        let width = 720.0 * 9.0 / 16.0;
        assert!(
            close(shown, rect((1280.0 - width) / 2.0, 0.0, width, 720.0)) && close(whole, shown)
        );
        assert_eq!(turned(hd, gpui::PictureTransform::FlipHorizontal), hd);
        // Bad shapes are ignored rather than dividing by zero.
        assert_eq!(shape(Some(0.0)), None);
        assert_eq!(shape(Some(f32::NAN)), None);
        assert_eq!(shape(Some(-1.0)), None);
        assert_eq!(shape(Some(1.5)), Some(1.5));
    }
}
