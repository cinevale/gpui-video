//! **DRAFT** `VideoFrame` contract between the player (lumina-video) and the renderer (Cinevale's GPUI fork).
//!
//! Not final: to be agreed with whoever adds the cross-platform `paint_surface` to the GPUI fork. What it says
//! today: a frame is a presentation time, its size and format, the colour it was encoded in, and its pixels as
//! either CPU planes or a GPU surface (an `IOSurface` on macOS, dmabuf planes on Linux), borrowed from lumina's
//! decoded frame without a copy. The renderer picks the YUV→RGB matrix, range and transfer from [`Colour`].
//!
//! Until the fork's surface path exists off macOS, [`VideoFrame::to_bgra`] converts CPU frames to the BGRA
//! pixels GPUI's `paint_image` takes.

use std::sync::Arc;
use std::time::Duration;

use lumina_video_core::colour::{self, ColourInfo};
use lumina_video_core::video::{DecodedFrame, VideoFrame as LuminaFrame};

pub use lumina_video_core::video::{PixelFormat, Plane};

/// Why a frame couldn't be described or converted.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ConvertError {
    /// A pixel format this crate doesn't convert yet.
    #[error("unsupported pixel format {0:?}")]
    UnsupportedFormat(PixelFormat),
    /// A GPU surface with no CPU copy, asked for CPU pixels.
    #[error("the frame is a GPU surface with no CPU copy")]
    NoCpuPixels,
    /// A conversion thread couldn't start, or stopped with a panic.
    #[error("a conversion thread failed to start or finish")]
    NoThread,
    /// Planes missing, too short for the frame's size, or a stride narrower than a row.
    #[error("malformed frame: {0}")]
    Malformed(&'static str),
}

/// The YUV→RGB matrix (ITU-R BT.601, BT.709, BT.2020 non-constant luminance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    /// SD video.
    Bt601,
    /// HD video.
    Bt709,
    /// UHD and HDR video.
    Bt2020,
}

/// Whether samples use the whole code range or the "video" (studio) range, e.g. 16–235 for 8-bit luma.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Studio range: most video.
    Limited,
    /// Full range: JPEG-style sources, some screen recordings.
    Full,
}

/// The transfer function: how code values map to light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    /// SDR gamma (BT.709/BT.1886, sRGB).
    Sdr,
    /// HDR10 (SMPTE ST 2084).
    Pq,
    /// Hybrid log-gamma (ARIB STD-B67).
    Hlg,
}

/// The colour primaries (gamut).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Primaries {
    /// SD (SMPTE 170M / BT.601).
    Bt601,
    /// HD and sRGB.
    Bt709,
    /// Wide gamut UHD.
    Bt2020,
    /// Display P3.
    DisplayP3,
}

/// How a frame's samples become colours. Static per stream in this draft (HDR10+/Dolby Vision per-frame metadata
/// isn't carried yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    /// YUV→RGB matrix.
    pub matrix: Matrix,
    /// Sample range.
    pub range: Range,
    /// Transfer function.
    pub transfer: Transfer,
    /// Colour primaries.
    pub primaries: Primaries,
}

impl Colour {
    /// The usual guess for an untagged stream: BT.709 for HD (720 lines and up), BT.601 below; limited range, SDR.
    #[must_use]
    pub fn guess(height: u32) -> Self {
        let (matrix, primaries) = if height >= 720 {
            (Matrix::Bt709, Primaries::Bt709)
        } else {
            (Matrix::Bt601, Primaries::Bt601)
        };
        Self {
            matrix,
            range: Range::Limited,
            transfer: Transfer::Sdr,
            primaries,
        }
    }

    /// The stream's tagged colour from lumina, with untagged parts filled by [`Colour::guess`].
    #[must_use]
    pub fn from_lumina(info: &ColourInfo, height: u32) -> Self {
        let guess = Self::guess(height);
        Self {
            // shortcut: Identity (GBR) and IPT (Dolby Vision profile 5) fall back to the guess, until Phase 2's
            // colour work handles them.
            matrix: match info.matrix {
                colour::Matrix::Bt601 => Matrix::Bt601,
                colour::Matrix::Bt709 => Matrix::Bt709,
                colour::Matrix::Bt2020NonConstant | colour::Matrix::Bt2020Constant => {
                    Matrix::Bt2020
                }
                _ => guess.matrix,
            },
            range: match info.range {
                colour::Range::Full => Range::Full,
                _ => Range::Limited,
            },
            transfer: match info.transfer {
                colour::Transfer::Pq => Transfer::Pq,
                colour::Transfer::Hlg => Transfer::Hlg,
                _ => Transfer::Sdr,
            },
            primaries: match info.primaries {
                colour::Primaries::Bt601 => Primaries::Bt601,
                colour::Primaries::Bt709 => Primaries::Bt709,
                colour::Primaries::Bt2020 => Primaries::Bt2020,
                colour::Primaries::DisplayP3 => Primaries::DisplayP3,
                colour::Primaries::Unspecified => guess.primaries,
            },
        }
    }
}

/// One decoded frame, ready for the renderer. Cheap to clone: the pixels are shared, not copied.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// When to show it, on the media's timeline.
    pub pts: Duration,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Sample layout of the planes (or of the GPU surface).
    pub format: PixelFormat,
    /// How the samples become colours.
    pub colour: Colour,
    // Owns the pixels (CPU planes, or the IOSurface/dmabuf keep-alive) for as long as the renderer holds the frame.
    source: Arc<LuminaFrame>,
}

impl VideoFrame {
    /// Describes a lumina frame, sharing its pixels.
    ///
    /// # Errors
    /// [`ConvertError::UnsupportedFormat`] for formats other than NV12, I420, P010 and 10-bit I420.
    pub fn from_lumina(source: Arc<LuminaFrame>, colour: Colour) -> Result<Self, ConvertError> {
        let format = source.frame.format();
        if !format.is_yuv() {
            return Err(ConvertError::UnsupportedFormat(format));
        }
        let (width, height) = source.dimensions();
        Ok(Self {
            pts: source.pts,
            width,
            height,
            format,
            colour,
            source,
        })
    }

    /// CPU planes (Y then UV, or Y, U, V), if the decoder produced them; for a GPU surface, its CPU copy if any.
    #[must_use]
    pub fn planes(&self) -> Option<&[Plane]> {
        let cpu = match &self.source.frame {
            DecodedFrame::Cpu(cpu) => Some(cpu),
            #[cfg(target_os = "macos")]
            DecodedFrame::MacOS(surface) => surface.cpu_fallback.as_ref(),
            #[cfg(target_os = "linux")]
            DecodedFrame::Linux(surface) => surface.cpu_fallback.as_ref(),
            #[allow(
                unreachable_patterns,
                reason = "GPU variants that exist only on other platforms"
            )]
            _ => None,
        };
        cpu.map(|c| c.planes.as_slice())
    }

    /// The IOSurface to draw with no copy (macOS hardware decoding).
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn io_surface(&self) -> Option<&lumina_video_core::video::MacOSGpuSurface> {
        self.source.frame.as_macos_surface()
    }

    /// The dmabuf planes to import with no copy (Linux hardware decoding; lumina has no producer yet).
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn dmabuf(&self) -> Option<&lumina_video_core::video::LinuxGpuSurface> {
        self.source.frame.as_linux_surface()
    }

    /// The frame as tightly packed BGRA8 (opaque), honouring its matrix and range. The transfer isn't applied:
    /// PQ/HLG frames come out as their code values, looking washed out.
    ///
    /// # Errors
    /// [`ConvertError::NoCpuPixels`] for a GPU-only frame, [`ConvertError::Malformed`] when the planes don't
    /// hold the frame's size.
    pub fn to_bgra(&self) -> Result<Vec<u8>, ConvertError> {
        let planes = self.planes().ok_or(ConvertError::NoCpuPixels)?;
        yuv_to_bgra(self.format, self.width, self.height, planes, self.colour)
    }
}

/// Fixed per-frame constants of the YUV→RGB conversion, in normalised (0..1 luma, ±0.5 chroma) units.
struct Coefficients {
    y_offset: f32,
    y_scale: f32,
    c_offset: f32,
    c_scale: f32,
    r_from_v: f32,
    g_from_u: f32,
    g_from_v: f32,
    b_from_u: f32,
}

impl Coefficients {
    fn new(colour: Colour, bits: u8) -> Self {
        let (kr, kb) = match colour.matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        // 2^(bits-8): limited-range code values scale with bit depth (BT.2100 table 9).
        let step = f32::from(1u16 << (bits - 8));
        let max = f32::from((1u16 << bits) - 1);
        let (y_offset, y_range, c_range) = match colour.range {
            Range::Limited => (16.0 * step, 219.0 * step, 224.0 * step),
            Range::Full => (0.0, max, max),
        };
        Self {
            y_offset,
            y_scale: 1.0 / y_range,
            c_offset: 128.0 * step,
            c_scale: 1.0 / c_range,
            r_from_v: 2.0 * (1.0 - kr),
            g_from_u: 2.0 * kb * (1.0 - kb) / kg,
            g_from_v: 2.0 * kr * (1.0 - kr) / kg,
            b_from_u: 2.0 * (1.0 - kb),
        }
    }

    fn bgra(&self, luma: u16, cb: u16, cr: u16) -> [u8; 4] {
        let luma = (f32::from(luma) - self.y_offset) * self.y_scale;
        let cb = (f32::from(cb) - self.c_offset) * self.c_scale;
        let cr = (f32::from(cr) - self.c_offset) * self.c_scale;
        let red = luma + self.r_from_v * cr;
        let green = luma - self.g_from_u * cb - self.g_from_v * cr;
        let blue = luma + self.b_from_u * cb;
        [unit_to_u8(blue), unit_to_u8(green), unit_to_u8(red), 255]
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0..=255 before the cast"
)]
fn unit_to_u8(v: f32) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// `len` bytes of row `row` of a plane, or an error if the plane doesn't hold them.
fn plane_row(plane: Option<&Plane>, row: usize, len: usize) -> Result<&[u8], ConvertError> {
    let plane = plane.ok_or(ConvertError::Malformed("a plane is missing"))?;
    if plane.stride < len {
        return Err(ConvertError::Malformed("stride narrower than a row"));
    }
    let start = row
        .checked_mul(plane.stride)
        .ok_or(ConvertError::Malformed("plane too large"))?;
    plane
        .data
        .get(start..start.saturating_add(len))
        .ok_or(ConvertError::Malformed("plane shorter than the frame"))
}

fn unpack8(row: &[u8], out: &mut Vec<u16>) {
    out.clear();
    out.extend(row.iter().map(|&b| u16::from(b)));
}

/// Little-endian 16-bit samples; `shift` drops P010's low padding bits.
fn unpack16(row: &[u8], shift: u32, out: &mut Vec<u16>) {
    out.clear();
    out.extend(
        row.as_chunks::<2>()
            .0
            .iter()
            .map(|&s| u16::from_le_bytes(s) >> shift),
    );
}

/// Converts 4:2:0 YUV planes to tightly packed BGRA8, in horizontal bands on scoped threads.
///
/// # Errors
/// [`ConvertError`] for a non-YUV format, a zero size, or planes that don't hold the frame.
pub fn yuv_to_bgra(
    format: PixelFormat,
    width: u32,
    height: u32,
    planes: &[Plane],
    colour: Colour,
) -> Result<Vec<u8>, ConvertError> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return Err(ConvertError::Malformed("zero width or height"));
    }
    if !format.is_yuv() {
        return Err(ConvertError::UnsupportedFormat(format));
    }
    let out_len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or(ConvertError::Malformed("frame too large"))?;
    let mut out = vec![0u8; out_len];
    let coefficients = Coefficients::new(colour, format.bit_depth());
    let band = Band {
        format,
        w,
        planes,
        coefficients: &coefficients,
    };
    // A 1080p frame took ~20 ms on one core; bands of whole rows split it with no shared writes.
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(8);
    let rows_per_band = h.div_ceil(threads);
    std::thread::scope(|scope| {
        let mut running = Vec::with_capacity(threads);
        for (i, chunk) in out.chunks_mut(rows_per_band * w * 4).enumerate() {
            let first_row = i * rows_per_band;
            let band = &band;
            // Scoped: every band thread is joined before this function returns.
            let handle = std::thread::Builder::new()
                .spawn_scoped(scope, move || band.convert(first_row, chunk))
                .map_err(|_| ConvertError::NoThread)?;
            running.push(handle);
        }

        running
            .into_iter()
            .try_for_each(|handle| handle.join().unwrap_or(Err(ConvertError::NoThread)))
    })?;
    Ok(out)
}

/// What every band of one frame's conversion shares.
struct Band<'a> {
    format: PixelFormat,
    w: usize,
    planes: &'a [Plane],
    coefficients: &'a Coefficients,
}

impl Band<'_> {
    /// Converts the rows of `out` (whole BGRA rows), the first being frame row `first_row`.
    fn convert(&self, first_row: usize, out: &mut [u8]) -> Result<(), ConvertError> {
        let (w, format, coefficients) = (self.w, self.format, self.coefficients);
        let cw = w.div_ceil(2);
        let (mut ys, mut us, mut vs) = (
            Vec::with_capacity(w),
            Vec::with_capacity(cw),
            Vec::with_capacity(cw),
        );
        let (luma, chroma1, chroma2) =
            (self.planes.first(), self.planes.get(1), self.planes.get(2));
        for (i, out_row) in out.chunks_exact_mut(w * 4).enumerate() {
            let row = first_row + i;
            let crow = row / 2;
            match format {
                PixelFormat::Nv12 => {
                    unpack8(plane_row(luma, row, w)?, &mut ys);
                    let uv = plane_row(chroma1, crow, cw * 2)?.as_chunks::<2>().0;
                    us.clear();
                    vs.clear();
                    us.extend(uv.iter().map(|&[u, _]| u16::from(u)));
                    vs.extend(uv.iter().map(|&[_, v]| u16::from(v)));
                }
                PixelFormat::Yuv420p => {
                    unpack8(plane_row(luma, row, w)?, &mut ys);
                    unpack8(plane_row(chroma1, crow, cw)?, &mut us);
                    unpack8(plane_row(chroma2, crow, cw)?, &mut vs);
                }
                PixelFormat::P010 => {
                    unpack16(plane_row(luma, row, w * 2)?, 6, &mut ys);
                    let uv = plane_row(chroma1, crow, cw * 4)?.as_chunks::<4>().0;
                    us.clear();
                    vs.clear();
                    us.extend(
                        uv.iter()
                            .map(|&[a, b, _, _]| u16::from_le_bytes([a, b]) >> 6),
                    );
                    vs.extend(
                        uv.iter()
                            .map(|&[_, _, a, b]| u16::from_le_bytes([a, b]) >> 6),
                    );
                }
                PixelFormat::Yuv420p10 => {
                    unpack16(plane_row(luma, row, w * 2)?, 0, &mut ys);
                    unpack16(plane_row(chroma1, crow, cw * 2)?, 0, &mut us);
                    unpack16(plane_row(chroma2, crow, cw * 2)?, 0, &mut vs);
                }
                other => return Err(ConvertError::UnsupportedFormat(other)),
            }
            // Each chroma sample covers two luma samples across.
            let chroma = us.iter().zip(&vs).flat_map(|pair| [pair, pair]);
            for (pixel, (&y, (&u, &v))) in out_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(ys.iter().zip(chroma))
            {
                *pixel = coefficients.bgra(y, u, v);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::many_single_char_names,
    reason = "y, u, v, w, h: the standard names in YUV maths"
)]
mod tests {
    use super::*;
    use lumina_video_core::video::CpuFrame;

    const LIMITED_601: Colour = Colour {
        matrix: Matrix::Bt601,
        range: Range::Limited,
        transfer: Transfer::Sdr,
        primaries: Primaries::Bt601,
    };
    const LIMITED_709: Colour = Colour {
        matrix: Matrix::Bt709,
        primaries: Primaries::Bt709,
        ..LIMITED_601
    };
    const FULL_601: Colour = Colour {
        range: Range::Full,
        ..LIMITED_601
    };
    const FULL_709: Colour = Colour {
        range: Range::Full,
        ..LIMITED_709
    };

    fn plane(data: Vec<u8>, stride: usize) -> Plane {
        Plane { data, stride }
    }

    /// A uniform I420 frame of one YUV value.
    fn i420(w: usize, h: usize, (y, u, v): (u8, u8, u8)) -> Vec<Plane> {
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        vec![
            plane(vec![y; w * h], w),
            plane(vec![u; cw * ch], cw),
            plane(vec![v; cw * ch], cw),
        ]
    }

    fn convert(
        format: PixelFormat,
        w: u32,
        h: u32,
        planes: &[Plane],
        colour: Colour,
    ) -> Vec<[u8; 4]> {
        let bgra = yuv_to_bgra(format, w, h, planes, colour).expect("converts");
        bgra.as_chunks::<4>().0.to_vec()
    }

    #[track_caller]
    fn assert_rgb(pixel: [u8; 4], rgb: [u8; 3]) {
        let [b, g, r, a] = pixel;
        let close = |x: u8, y: u8| x.abs_diff(y) <= 2;
        assert!(
            close(r, rgb[0]) && close(g, rgb[1]) && close(b, rgb[2]) && a == 255,
            "got rgb({r}, {g}, {b}) alpha {a}, want rgb{rgb:?}"
        );
    }

    fn one(colour: Colour, yuv: (u8, u8, u8)) -> [u8; 4] {
        convert(PixelFormat::Yuv420p, 2, 2, &i420(2, 2, yuv), colour)[0]
    }

    #[test]
    fn limited_range_black_and_white() {
        for colour in [LIMITED_601, LIMITED_709] {
            assert_rgb(one(colour, (16, 128, 128)), [0, 0, 0]);
            assert_rgb(one(colour, (235, 128, 128)), [255, 255, 255]);
            assert_rgb(one(colour, (126, 128, 128)), [128, 128, 128]);
        }
    }

    #[test]
    fn full_range_black_and_white() {
        for colour in [FULL_601, FULL_709] {
            assert_rgb(one(colour, (0, 128, 128)), [0, 0, 0]);
            assert_rgb(one(colour, (255, 128, 128)), [255, 255, 255]);
        }
    }

    // Primaries encoded with each matrix (values from the BT.601/BT.709 equations, rounded).
    #[test]
    fn bt601_limited_primaries() {
        assert_rgb(one(LIMITED_601, (81, 90, 240)), [255, 0, 0]);
        assert_rgb(one(LIMITED_601, (145, 54, 34)), [0, 255, 0]);
        assert_rgb(one(LIMITED_601, (41, 240, 110)), [0, 0, 255]);
    }

    #[test]
    fn bt709_limited_primaries() {
        assert_rgb(one(LIMITED_709, (63, 102, 240)), [255, 0, 0]);
        assert_rgb(one(LIMITED_709, (173, 42, 26)), [0, 255, 0]);
        assert_rgb(one(LIMITED_709, (32, 240, 118)), [0, 0, 255]);
    }

    #[test]
    fn full_range_primaries() {
        assert_rgb(one(FULL_601, (76, 85, 255)), [255, 0, 0]);
        assert_rgb(one(FULL_709, (54, 99, 255)), [255, 0, 0]);
        assert_rgb(one(FULL_709, (182, 30, 12)), [0, 255, 0]);
    }

    #[test]
    fn the_matrix_matters() {
        // BT.709 red decoded as BT.601 is visibly wrong: the matrix is honoured, not fixed.
        let [_, g, r, _] = one(LIMITED_601, (63, 102, 240));
        assert!(r < 245 || g > 10, "rgb({r}, {g}, _)");
    }

    #[test]
    fn nv12_matches_i420() {
        let (w, h) = (4, 2);
        let nv12 = vec![plane(vec![63; 8], 4), plane(vec![102, 240, 102, 240], 4)];
        for px in convert(PixelFormat::Nv12, w, h, &nv12, LIMITED_709) {
            assert_rgb(px, [255, 0, 0]);
        }
    }

    #[test]
    fn ten_bit_formats() {
        // 10-bit limited BT.709 red is the 8-bit code values times four.
        let (y, u, v) = (63u16 * 4, 102u16 * 4, 240u16 * 4);
        let le = |s: u16, n: usize| s.to_le_bytes().repeat(n);
        let i420_10 = vec![plane(le(y, 4), 4), plane(le(u, 1), 2), plane(le(v, 1), 2)];
        assert_rgb(
            convert(PixelFormat::Yuv420p10, 2, 2, &i420_10, LIMITED_709)[3],
            [255, 0, 0],
        );
        // P010 keeps its 10 bits at the top of each 16-bit word.
        let mut uv = (u << 6).to_le_bytes().to_vec();
        uv.extend((v << 6).to_le_bytes());
        let p010 = vec![plane(le(y << 6, 4), 4), plane(uv, 4)];
        assert_rgb(
            convert(PixelFormat::P010, 2, 2, &p010, LIMITED_709)[0],
            [255, 0, 0],
        );
        assert_rgb(
            convert(
                PixelFormat::P010,
                1,
                1,
                &[
                    plane(le(940 << 6, 1), 2),
                    plane([le(512 << 6, 2)].concat(), 4),
                ],
                LIMITED_709,
            )[0],
            [255, 255, 255],
        );
    }

    #[test]
    fn odd_sizes_and_padded_strides() {
        // 3x3: chroma is 2x2 and the last column/row share the edge chroma sample. Padding is 0xAA garbage.
        let (w, h, stride, cstride) = (3usize, 3usize, 8usize, 5usize);
        let mut y = vec![0xAA; stride * h];
        let mut u = vec![0xAA; cstride * 2];
        let mut v = vec![0xAA; cstride * 2];
        for row in 0..h {
            y[row * stride..row * stride + w].fill(63);
        }
        for row in 0..2 {
            u[row * cstride..row * cstride + 2].fill(102);
            v[row * cstride..row * cstride + 2].fill(240);
        }
        let planes = [plane(y, stride), plane(u, cstride), plane(v, cstride)];
        let pixels = convert(PixelFormat::Yuv420p, 3, 3, &planes, LIMITED_709);
        assert_eq!(pixels.len(), w * h);
        for px in pixels {
            assert_rgb(px, [255, 0, 0]);
        }
        // The last row needs only `width` bytes, not a whole stride.
        let mut short = planes.clone();
        short[0].data.truncate(stride * 2 + w);
        assert_eq!(
            convert(PixelFormat::Yuv420p, 3, 3, &short, LIMITED_709).len(),
            9
        );
    }

    #[test]
    fn every_band_converts_its_own_rows() {
        // Rows of a tall frame (several threads' bands) each get their own luma: row r is 16 + r.
        let (w, h) = (5usize, 101usize);
        let y: Vec<u8> = (0..h)
            .flat_map(|r| [16 + u8::try_from(r).unwrap(); 5])
            .collect();
        let c = vec![128; 3 * h.div_ceil(2)];
        let planes = [plane(y, w), plane(c.clone(), 3), plane(c, 3)];
        let pixels = convert(PixelFormat::Yuv420p, 5, 101, &planes, FULL_709);
        for (r, row) in pixels.chunks(w).enumerate() {
            let want = 16 + u8::try_from(r).unwrap();
            assert!(
                row.iter().all(|&px| px == [want, want, want, 255]),
                "row {r}: {row:?}"
            );
        }
    }

    #[test]
    fn malformed_planes_are_errors() {
        let good = i420(4, 4, (16, 128, 128));
        let malformed = ConvertError::Malformed("plane shorter than the frame");

        let mut short_luma = good.clone();
        short_luma[0].data.truncate(10);
        assert_eq!(
            yuv_to_bgra(PixelFormat::Yuv420p, 4, 4, &short_luma, LIMITED_709),
            Err(malformed.clone())
        );

        let mut short_chroma = good.clone();
        short_chroma[2].data.truncate(3);
        assert_eq!(
            yuv_to_bgra(PixelFormat::Yuv420p, 4, 4, &short_chroma, LIMITED_709),
            Err(malformed)
        );

        assert!(yuv_to_bgra(PixelFormat::Yuv420p, 4, 4, &good[..2], LIMITED_709).is_err());
        assert!(yuv_to_bgra(PixelFormat::Nv12, 4, 4, &[], LIMITED_709).is_err());
        let mut narrow = good.clone();
        narrow[0].stride = 2;
        assert!(yuv_to_bgra(PixelFormat::Yuv420p, 4, 4, &narrow, LIMITED_709).is_err());
        assert!(yuv_to_bgra(PixelFormat::Yuv420p, 0, 4, &good, LIMITED_709).is_err());
        assert!(yuv_to_bgra(PixelFormat::P010, 4, 4, &good, LIMITED_709).is_err());
        assert!(yuv_to_bgra(PixelFormat::Yuv420p, u32::MAX, u32::MAX, &good, LIMITED_709).is_err());
        assert_eq!(
            yuv_to_bgra(PixelFormat::Rgba, 4, 4, &good, LIMITED_709),
            Err(ConvertError::UnsupportedFormat(PixelFormat::Rgba))
        );
    }

    #[test]
    fn from_lumina_shares_the_frame() {
        let cpu = CpuFrame::new(PixelFormat::Yuv420p, 2, 2, i420(2, 2, (235, 128, 128)));
        let source = Arc::new(LuminaFrame::new(
            Duration::from_millis(40),
            DecodedFrame::Cpu(cpu),
        ));
        let frame = VideoFrame::from_lumina(Arc::clone(&source), LIMITED_709).expect("yuv");
        assert_eq!(
            (frame.pts, frame.width, frame.height),
            (Duration::from_millis(40), 2, 2)
        );
        assert_eq!(frame.to_bgra().expect("cpu"), vec![255; 16]);

        let rgba = CpuFrame::new(PixelFormat::Rgba, 1, 1, vec![plane(vec![0; 4], 4)]);
        let source = Arc::new(LuminaFrame::new(Duration::ZERO, DecodedFrame::Cpu(rgba)));
        assert!(VideoFrame::from_lumina(source, LIMITED_709).is_err());
    }

    #[test]
    fn colour_from_lumina_fills_untagged_parts() {
        let untagged = ColourInfo::default();
        assert_eq!(Colour::from_lumina(&untagged, 1080), Colour::guess(1080));
        assert_eq!(Colour::from_lumina(&untagged, 480).matrix, Matrix::Bt601);
        let hdr = ColourInfo {
            matrix: colour::Matrix::Bt2020NonConstant,
            transfer: colour::Transfer::Pq,
            primaries: colour::Primaries::Bt2020,
            range: colour::Range::Full,
            ..ColourInfo::default()
        };
        assert_eq!(
            Colour::from_lumina(&hdr, 2160),
            Colour {
                matrix: Matrix::Bt2020,
                range: Range::Full,
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020
            }
        );
    }
}
