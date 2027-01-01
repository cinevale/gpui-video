//! Decoded frames from lumina-video, and their conversion to the GPUI fork's [`VideoSurface`].
//!
//! A [`VideoFrame`] is a presentation time, its size and format, the colour it was encoded in, and its pixels as
//! either CPU planes or a GPU surface (an `IOSurface` on macOS, dmabuf planes on Linux), borrowed from lumina's
//! decoded frame without a copy. [`VideoFrame::to_surface`] turns CPU frames into the tightly packed planes GPUI's
//! renderer draws (NV12 for 8-bit, P010 for 10-bit), tagged with the colour from [`Colour`]. The RGBA frames lumina
//! makes of other formats go to GPUI's image path instead, as BGRA ([`VideoFrame::to_bgra`]).
//!
//! The renderer tone maps PQ and HLG to SDR itself. What `VideoSurface` can't carry: Display P3 primaries (drawn as
//! BT.709), BT.2020 constant luminance (drawn as non-constant), and HDR metadata (it assumes a 1000-nit peak).

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    ColorPrimaries, CpuFormat, CpuPlanes, DevicePixels, Size, TransferFunction, VideoColor,
    VideoImage, VideoSurface, YCbCrMatrix, YCbCrRange,
};
use lumina_video_core::colour::{self, ColourInfo};
use lumina_video_core::video::{DecodedFrame, VideoFrame as LuminaFrame};

pub use lumina_video_core::video::{PixelFormat, Plane};

/// Why a frame couldn't be described or converted.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ConvertError {
    /// Neither 4:2:0 YUV nor 8-bit RGBA/BGRA.
    #[error("can't show {0:?} frames")]
    UnsupportedFormat(PixelFormat),
    /// A GPU surface with no CPU copy, asked for CPU pixels.
    #[error("the frame is a GPU surface with no CPU copy")]
    NoCpuPixels,
    /// Planes missing, too short for the frame's size, or a stride narrower than a row.
    #[error("malformed frame: {0}")]
    Malformed(&'static str),
    /// A hardware frame's dmabufs don't describe the frame (GPUI's check says why).
    #[error("can't draw this hardware frame: {0}")]
    DmaBuf(String),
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

/// How a frame's samples become colours. Static per stream (HDR10+/Dolby Vision per-frame metadata isn't carried).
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
            // shortcut: SMPTE 240M, FCC and YCgCo are already "unspecified" in lumina (colour.rs:67-77) and get the
            // guess, as do Identity (GBR, which lumina decodes to RGBA anyway) and IPT (Dolby Vision profile 5);
            // read the H.273 codes ourselves if such files turn up.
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

    /// The colour as GPUI's renderer takes it: BT.601 primaries go as BT.709 (close enough to draw as is) and so
    /// does Display P3 (undersaturated); BT.2020 constant luminance as non-constant.
    #[must_use]
    pub fn video_color(&self) -> VideoColor {
        VideoColor {
            matrix: match self.matrix {
                Matrix::Bt601 => YCbCrMatrix::Bt601,
                Matrix::Bt709 => YCbCrMatrix::Bt709,
                Matrix::Bt2020 => YCbCrMatrix::Bt2020Ncl,
            },
            range: match self.range {
                Range::Limited => YCbCrRange::Limited,
                Range::Full => YCbCrRange::Full,
            },
            primaries: match self.primaries {
                Primaries::Bt2020 => ColorPrimaries::Bt2020,
                Primaries::Bt601 | Primaries::Bt709 | Primaries::DisplayP3 => ColorPrimaries::Bt709,
            },
            transfer: match self.transfer {
                Transfer::Sdr => TransferFunction::Sdr,
                Transfer::Pq => TransferFunction::Pq,
                Transfer::Hlg => TransferFunction::Hlg,
            },
        }
    }
}

/// One decoded frame. Cheap to clone: the pixels are shared, not copied.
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
    // Owns the pixels (CPU planes, or the IOSurface/dmabuf keep-alive) for as long as the frame is held.
    source: Arc<LuminaFrame>,
}

impl VideoFrame {
    /// Describes a lumina frame, sharing its pixels.
    ///
    /// # Errors
    /// [`ConvertError::UnsupportedFormat`] for formats other than NV12, I420, P010, 10-bit I420, RGBA and BGRA.
    pub fn from_lumina(source: Arc<LuminaFrame>, colour: Colour) -> Result<Self, ConvertError> {
        let format = source.frame.format();
        if !format.is_yuv() && !is_rgba(format) {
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

    /// A CPU copy of a GPU-only frame's planes (macOS: the decoder's `CVPixelBuffer`), for [`VideoFrame::to_rgb`]:
    /// once per snapshot, never per drawn frame. `None` elsewhere, or when it can't be read.
    fn read_gpu_planes(&self) -> Option<Vec<Plane>> {
        #[cfg(target_os = "macos")]
        return self
            .io_surface()
            .and_then(lumina_video_core::video::MacOSGpuSurface::read_planes);
        #[cfg(not(target_os = "macos"))]
        None
    }

    /// The `IOSurface` to draw with no copy (macOS hardware decoding).
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn io_surface(&self) -> Option<&lumina_video_core::video::MacOSGpuSurface> {
        self.source.frame.as_macos_surface()
    }

    /// The dmabuf planes to import with no copy (Linux hardware decoding with `Decoding::HardwareZeroCopy`).
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn dmabuf(&self) -> Option<&lumina_video_core::video::LinuxGpuSurface> {
        self.source.frame.as_linux_surface()
    }

    /// The frame as a surface for `Window::paint_surface`: tightly packed NV12 (8-bit) or P010 (10-bit) in new
    /// buffers, with the frame's colour. GPUI tells frames apart by buffer identity, so call this once per new frame
    /// and clone the result to draw the same frame again.
    ///
    /// # Errors
    /// [`ConvertError::NoCpuPixels`] for a GPU-only frame, [`ConvertError::Malformed`] when the planes don't
    /// hold the frame's size.
    pub fn to_surface(&self) -> Result<VideoSurface, ConvertError> {
        #[cfg(all(target_os = "linux", feature = "hwdec"))]
        if let Some(surface) = self.dmabuf() {
            return Ok(VideoSurface {
                image: crate::dmabuf::image(surface, &self.source)?,
                color: self.colour.video_color(),
            });
        }
        // VideoToolbox's own CVPixelBuffer (NV12 or P010), drawn by GPUI's Metal renderer without a copy. The colour
        // is the probe's, as for every other frame, so hardware and software frames of a file look the same.
        #[cfg(target_os = "macos")]
        if let Some(buffer) = self.io_surface().and_then(|surface| surface.pixel_buffer()) {
            return Ok(VideoSurface {
                image: VideoImage::PixelBuffer(buffer.clone()),
                color: self.colour.video_color(),
            });
        }
        let planes = self.planes().ok_or(ConvertError::NoCpuPixels)?;
        Ok(VideoSurface {
            image: VideoImage::Cpu(cpu_planes(self.format, self.width, self.height, planes)?),
            color: self.colour.video_color(),
        })
    }

    /// An RGBA or BGRA frame as tightly packed BGRA, for GPUI's image path. lumina turns decoder output that
    /// isn't 8/10-bit 4:2:0 (4:2:2, 4:4:4, 12-bit, full-range "yuvj" H.264; `ffmpeg_media.rs:744-771` at the
    /// pinned rev) into RGBA, which `VideoSurface` can't carry.
    ///
    /// # Errors
    /// [`ConvertError::UnsupportedFormat`] for YUV frames (use [`VideoFrame::to_surface`]),
    /// [`ConvertError::NoCpuPixels`] or [`ConvertError::Malformed`] as for `to_surface`.
    pub fn to_bgra(&self) -> Result<Vec<u8>, ConvertError> {
        if !is_rgba(self.format) {
            return Err(ConvertError::UnsupportedFormat(self.format));
        }
        let planes = self.planes().ok_or(ConvertError::NoCpuPixels)?;
        let (w, h) = (self.width as usize, self.height as usize);
        let row_len = w
            .checked_mul(4)
            .ok_or(ConvertError::Malformed("frame too large"))?;
        if h == 0 || row_len == 0 {
            return Err(ConvertError::Malformed("zero width or height"));
        }
        plane_row(planes.first(), h - 1, row_len)?;
        let mut bgra = Vec::with_capacity(row_len * h);
        for row in 0..h {
            let row = plane_row(planes.first(), row, row_len)?;
            if self.format == PixelFormat::Bgra {
                bgra.extend_from_slice(row);
            } else {
                bgra.extend(
                    row.as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|&[r, g, b, a]| [b, g, r, a]),
                );
            }
        }
        Ok(bgra)
    }

    /// The frame as packed 8-bit RGB, for screenshots: YUV converted with the frame's matrix and range (chroma from
    /// the nearest sample; PQ and HLG as their code values, not tone mapped), RGBA with its alpha dropped. A CPU
    /// pass over the frame.
    ///
    /// # Errors
    /// As [`VideoFrame::to_surface`].
    #[allow(
        clippy::many_single_char_names,
        reason = "y, r, g, b, w: the standard names in YUV maths"
    )]
    pub fn to_rgb(&self) -> Result<Vec<u8>, ConvertError> {
        if is_rgba(self.format) {
            let bgra = self.to_bgra()?;
            return Ok(bgra
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[b, g, r, _]| [r, g, b])
                .collect());
        }
        let read_back;
        let planes = if let Some(planes) = self.planes() {
            planes
        } else {
            read_back = self.read_gpu_planes().ok_or(ConvertError::NoCpuPixels)?;
            &read_back
        };
        let (format, y, cb_cr) = to_cpu_planes(self.format, self.width, self.height, planes)?;
        // Samples on the 8-bit scale: a P010 word is the 10-bit value << 6, so / 256.
        let samples = |bytes: &[u8]| -> Vec<f32> {
            match format {
                CpuFormat::Nv12 => bytes.iter().map(|&b| f32::from(b)).collect(),
                CpuFormat::P010 => bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&s| f32::from(u16::from_le_bytes(s)) / 256.0)
                    .collect(),
            }
        };
        let (y, cb_cr) = (samples(&y), samples(&cb_cr));
        let (kr, kb) = match self.colour.matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020 => (0.2627, 0.0593),
        };
        let (black, luma_scale, chroma_scale) = match self.colour.range {
            Range::Limited => (16.0, 255.0 / 219.0, 255.0 / 224.0),
            Range::Full => (0.0, 1.0, 1.0),
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "rounded and clamped to 0..=255 first"
        )]
        let byte = |v: f32| v.round().clamp(0.0, 255.0) as u8;
        let w = self.width as usize;
        // to_cpu_planes returned exactly w * h luma samples and one Cb Cr pair per 2x2 block, so the chunks line up.
        let chroma_rows: Vec<&[[f32; 2]]> =
            cb_cr.as_chunks::<2>().0.chunks(w.div_ceil(2)).collect();
        let mut rgb = Vec::with_capacity(y.len() * 3);
        for (row, luma_row) in y.chunks(w).enumerate() {
            let chroma = chroma_rows.get(row / 2).copied().unwrap_or_default();
            for (col, &luma) in luma_row.iter().enumerate() {
                let [cb, cr] = chroma.get(col / 2).copied().unwrap_or([128.0, 128.0]);
                let luma = (luma - black) * luma_scale;
                let (cb, cr) = ((cb - 128.0) * chroma_scale, (cr - 128.0) * chroma_scale);
                let r = luma + 2.0 * (1.0 - kr) * cr;
                let b = luma + 2.0 * (1.0 - kb) * cb;
                let g = (luma - kr * r - kb * b) / (1.0 - kr - kb);
                rgb.extend([byte(r), byte(g), byte(b)]);
            }
        }
        Ok(rgb)
    }

    /// Saves the frame as a PNG at `path` (mpv's `screenshot-to-file`), replacing what's there: written beside it
    /// as `<path>.part`, synced, then renamed, so `path` is never a half-written picture. Blocking (a conversion,
    /// an encode and a write): call it off the UI thread.
    ///
    /// # Errors
    /// [`ScreenshotError`] when the frame can't be converted or the file can't be written.
    pub fn save_png(&self, path: &std::path::Path) -> Result<(), ScreenshotError> {
        let rgb = self.to_rgb()?;
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| ScreenshotError::Encode(e.to_string()))?;
        writer
            .write_image_data(&rgb)
            .map_err(|e| ScreenshotError::Encode(e.to_string()))?;
        writer
            .finish()
            .map_err(|e| ScreenshotError::Encode(e.to_string()))?;
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        let part = std::path::PathBuf::from(part);
        let written = (|| {
            use std::io::Write;
            let mut file = std::fs::File::create(&part)?;
            file.write_all(&png)?;
            file.sync_all()?;
            std::fs::rename(&part, path)
        })();
        if let Err(e) = written {
            // Only our own .part file; a failure removing it leaves it for the next screenshot to replace.
            let _ = std::fs::remove_file(&part);
            return Err(ScreenshotError::Write(e.to_string()));
        }
        Ok(())
    }
}

/// Why a screenshot wasn't saved.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ScreenshotError {
    /// The frame couldn't be read as pixels.
    #[error(transparent)]
    Frame(#[from] ConvertError),
    /// The PNG encoder failed.
    #[error("couldn't encode the picture: {0}")]
    Encode(String),
    /// The file couldn't be written.
    #[error("couldn't save the picture: {0}")]
    Write(String),
}

fn is_rgba(format: PixelFormat) -> bool {
    matches!(format, PixelFormat::Rgba | PixelFormat::Bgra)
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

/// A little-endian 10-bit sample as P010: its value in the high bits. Out-of-range words (bad data) clamp.
fn p010(sample: [u8; 2]) -> [u8; 2] {
    (u16::from_le_bytes(sample).min(1023) << 6).to_le_bytes()
}

/// 4:2:0 YUV planes repacked into GPUI's `CpuPlanes` (see [`to_cpu_planes`]).
pub(crate) fn cpu_planes(
    format: PixelFormat,
    width: u32,
    height: u32,
    planes: &[Plane],
) -> Result<CpuPlanes, ConvertError> {
    let (format, y, cb_cr) = to_cpu_planes(format, width, height, planes)?;
    CpuPlanes::new(format, gpui_size(width, height)?, y.into(), cb_cr.into())
        .map_err(|_| ConvertError::Malformed("planes don't match the frame size"))
}

/// A frame size in GPUI's units.
pub(crate) fn gpui_size(width: u32, height: u32) -> Result<Size<DevicePixels>, ConvertError> {
    let pixels = |n: u32| {
        i32::try_from(n)
            .map(DevicePixels)
            .map_err(|_| ConvertError::Malformed("frame too large"))
    };
    Ok(gpui::size(pixels(width)?, pixels(height)?))
}

/// Repacks 4:2:0 YUV planes tightly for GPUI's `CpuPlanes`: 8-bit as NV12, 10-bit as P010, giving (format, Y,
/// interleaved Cb Cr).
#[allow(
    clippy::many_single_char_names,
    reason = "y, u, v, w, h: the standard names in YUV maths"
)]
///
/// # Errors
/// [`ConvertError`] for a non-YUV format, a zero size, or planes that don't hold the frame.
pub fn to_cpu_planes(
    format: PixelFormat,
    width: u32,
    height: u32,
    planes: &[Plane],
) -> Result<(CpuFormat, Vec<u8>, Vec<u8>), ConvertError> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return Err(ConvertError::Malformed("zero width or height"));
    }
    if !format.is_yuv() {
        return Err(ConvertError::UnsupportedFormat(format));
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (luma, chroma1, chroma2) = (planes.first(), planes.get(1), planes.get(2));
    let cpu = if format.bit_depth() > 8 {
        CpuFormat::P010
    } else {
        CpuFormat::Nv12
    };
    let sample = cpu.bytes_per_sample();
    // The last luma row must exist before allocating: the size comes from the decoder, the planes prove it.
    plane_row(luma, h - 1, w.saturating_mul(sample))?;
    let mut y = Vec::with_capacity(w * h * sample);
    let mut cb_cr = Vec::with_capacity(cw * ch * 2 * sample);
    for row in 0..h {
        let src = plane_row(luma, row, w * sample)?;
        if format == PixelFormat::Yuv420p10 {
            y.extend(src.as_chunks::<2>().0.iter().copied().flat_map(p010));
        } else {
            y.extend_from_slice(src);
        }
    }
    for row in 0..ch {
        match format {
            PixelFormat::Nv12 | PixelFormat::P010 => {
                cb_cr.extend_from_slice(plane_row(chroma1, row, cw * 2 * sample)?);
            }
            PixelFormat::Yuv420p => {
                let (u, v) = (plane_row(chroma1, row, cw)?, plane_row(chroma2, row, cw)?);
                cb_cr.extend(u.iter().zip(v).flat_map(|(&u, &v)| [u, v]));
            }
            PixelFormat::Yuv420p10 => {
                let (u, v) = (
                    plane_row(chroma1, row, cw * 2)?,
                    plane_row(chroma2, row, cw * 2)?,
                );
                let (u, v) = (u.as_chunks::<2>().0, v.as_chunks::<2>().0);
                cb_cr.extend(
                    u.iter()
                        .zip(v)
                        .flat_map(|(&u, &v)| [p010(u), p010(v)])
                        .flatten(),
                );
            }
            other => return Err(ConvertError::UnsupportedFormat(other)),
        }
    }
    Ok((cpu, y, cb_cr))
}

#[cfg(test)]
#[allow(
    clippy::many_single_char_names,
    reason = "y, u, v, w, h: the standard names in YUV maths"
)]
mod tests {
    use super::*;
    use lumina_video_core::video::CpuFrame;

    const LIMITED_709: Colour = Colour {
        matrix: Matrix::Bt709,
        range: Range::Limited,
        transfer: Transfer::Sdr,
        primaries: Primaries::Bt709,
    };

    fn plane(data: Vec<u8>, stride: usize) -> Plane {
        Plane { data, stride }
    }

    fn le(samples: &[u16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn i420_interleaves_chroma_and_drops_padding() {
        // 3x3: chroma is 2x2 and rows are padded with 0xAA garbage.
        let (stride, cstride) = (8usize, 5usize);
        let mut y = vec![0xAA; stride * 3];
        for row in 0..3u8 {
            let start = usize::from(row) * stride;
            y[start..start + 3].copy_from_slice(&[row * 10, row * 10 + 1, row * 10 + 2]);
        }
        let u = [1, 2, 0xAA, 0xAA, 0xAA, 3, 4].to_vec();
        let v = [5, 6, 0xAA, 0xAA, 0xAA, 7, 8].to_vec();
        let planes = [plane(y, stride), plane(u, cstride), plane(v, cstride)];
        let (format, y, cb_cr) =
            to_cpu_planes(PixelFormat::Yuv420p, 3, 3, &planes).expect("converts");
        assert_eq!(format, CpuFormat::Nv12);
        assert_eq!(y, [0, 1, 2, 10, 11, 12, 20, 21, 22]);
        assert_eq!(cb_cr, [1, 5, 2, 6, 3, 7, 4, 8]);
    }

    #[test]
    fn nv12_is_copied_without_stride_padding() {
        let planes = [plane(vec![1, 2, 0, 3, 4, 0], 3), plane(vec![9, 8, 0, 0], 4)];
        let converted = to_cpu_planes(PixelFormat::Nv12, 2, 2, &planes).expect("converts");
        assert_eq!(converted, (CpuFormat::Nv12, vec![1, 2, 3, 4], vec![9, 8]));
    }

    #[test]
    fn ten_bit_becomes_p010() {
        // Limited-range black, white and grey, and the top code; padding after each row.
        let luma = [64u16, 940, 0xAAAA, 512, 1023, 0xAAAA];
        let (u, v) = (514u16, 1021u16);
        let i420_10 = [plane(le(&luma), 6), plane(le(&[u]), 2), plane(le(&[v]), 2)];
        let want = (
            CpuFormat::P010,
            le(&[64 << 6, 940 << 6, 512 << 6, 1023 << 6]),
            le(&[u << 6, v << 6]),
        );
        assert_eq!(
            to_cpu_planes(PixelFormat::Yuv420p10, 2, 2, &i420_10).expect("converts"),
            want
        );
        // P010 from the decoder already has the 10 bits at the top of each word: copied as is.
        let decoded = [plane(want.1.clone(), 4), plane(want.2.clone(), 4)];
        assert_eq!(
            to_cpu_planes(PixelFormat::P010, 2, 2, &decoded).expect("converts"),
            want
        );
        // Out-of-range words (bad data) clamp instead of wrapping.
        assert_eq!(p010(u16::MAX.to_le_bytes()), (1023u16 << 6).to_le_bytes());
        // Screenshots read P010 on the 8-bit scale: limited-range black and white, neutral chroma.
        let grey = [
            plane(le(&[64, 940, 64, 940]), 4),
            plane(le(&[512]), 2),
            plane(le(&[512]), 2),
        ];
        let cpu = CpuFrame::new(PixelFormat::Yuv420p10, 2, 2, grey.to_vec());
        let source = Arc::new(LuminaFrame::new(Duration::ZERO, DecodedFrame::Cpu(cpu)));
        let frame = VideoFrame::from_lumina(source, LIMITED_709).expect("yuv");
        assert_eq!(
            frame.to_rgb(),
            Ok([[0; 3], [255; 3], [0; 3], [255; 3]].concat())
        );
    }

    #[test]
    fn malformed_planes_are_errors() {
        let good = || {
            vec![
                plane(vec![16; 16], 4),
                plane(vec![128; 4], 2),
                plane(vec![128; 4], 2),
            ]
        };
        assert!(to_cpu_planes(PixelFormat::Yuv420p, 4, 4, &good()).is_ok());
        let mut short_luma = good();
        short_luma[0].data.truncate(10);
        assert_eq!(
            to_cpu_planes(PixelFormat::Yuv420p, 4, 4, &short_luma),
            Err(ConvertError::Malformed("plane shorter than the frame"))
        );
        let mut short_chroma = good();
        short_chroma[2].data.truncate(3);
        assert!(to_cpu_planes(PixelFormat::Yuv420p, 4, 4, &short_chroma).is_err());
        assert!(to_cpu_planes(PixelFormat::Yuv420p, 4, 4, &good()[..2]).is_err());
        assert!(to_cpu_planes(PixelFormat::Nv12, 4, 4, &[]).is_err());
        let mut narrow_stride = good();
        narrow_stride[0].stride = 2;
        assert!(to_cpu_planes(PixelFormat::Yuv420p, 4, 4, &narrow_stride).is_err());
        assert!(to_cpu_planes(PixelFormat::Yuv420p, 0, 4, &good()).is_err());
        assert!(to_cpu_planes(PixelFormat::P010, 4, 4, &good()).is_err());
        assert!(to_cpu_planes(PixelFormat::Yuv420p, u32::MAX, u32::MAX, &good()).is_err());
        assert_eq!(
            to_cpu_planes(PixelFormat::Rgba, 4, 4, &good()),
            Err(ConvertError::UnsupportedFormat(PixelFormat::Rgba))
        );
    }

    #[test]
    fn every_surface_is_a_new_frame_to_gpui() {
        let i420 = vec![
            plane(vec![235; 4], 2),
            plane(vec![128], 1),
            plane(vec![128], 1),
        ];
        let cpu = CpuFrame::new(PixelFormat::Yuv420p, 2, 2, i420);
        let source = Arc::new(LuminaFrame::new(
            Duration::from_millis(40),
            DecodedFrame::Cpu(cpu),
        ));
        let frame = VideoFrame::from_lumina(source, LIMITED_709).expect("yuv");
        assert_eq!(
            (frame.pts, frame.width, frame.height),
            (Duration::from_millis(40), 2, 2)
        );
        let surface = frame.to_surface().expect("cpu");
        #[allow(irrefutable_let_patterns, reason = "PixelBuffer exists on macOS only")]
        let VideoImage::Cpu(planes) = &surface.image else {
            unreachable!("CPU frames become CPU planes")
        };
        assert_eq!(
            (&planes.y()[..], &planes.cb_cr()[..]),
            (&[235u8; 4][..], &[128u8, 128][..])
        );
        assert_eq!(surface.color, VideoColor::BT709);
        // A clone redraws the same frame; converting again makes a new one (GPUI compares buffer identity).
        assert_eq!(surface.clone(), surface);
        assert_ne!(frame.to_surface().expect("cpu"), surface);

        let rgba = CpuFrame::new(
            PixelFormat::Rgba,
            2,
            1,
            vec![plane(vec![1, 2, 3, 4, 5, 6, 7, 8, 0xAA], 9)],
        );
        let source = Arc::new(LuminaFrame::new(Duration::ZERO, DecodedFrame::Cpu(rgba)));
        let frame =
            VideoFrame::from_lumina(source, LIMITED_709).expect("RGBA is drawn as an image");
        assert_eq!(frame.to_bgra(), Ok(vec![3, 2, 1, 4, 7, 6, 5, 8]));
        assert_eq!(
            frame.to_surface().err(),
            Some(ConvertError::UnsupportedFormat(PixelFormat::Rgba))
        );
        let rgb = CpuFrame::new(PixelFormat::Rgb24, 1, 1, vec![plane(vec![0; 3], 3)]);
        let source = Arc::new(LuminaFrame::new(Duration::ZERO, DecodedFrame::Cpu(rgb)));
        assert_eq!(
            VideoFrame::from_lumina(source, LIMITED_709).err(),
            Some(ConvertError::UnsupportedFormat(PixelFormat::Rgb24))
        );
    }

    #[test]
    fn rgb_follows_the_range_and_matrix() {
        // Black and white in limited range, and pure red (BT.709: Y 63, Cb 102, Cr 240).
        let i420 = vec![
            plane(vec![16, 235, 63, 63], 2),
            plane(vec![102], 1),
            plane(vec![240], 1),
        ];
        let cpu = CpuFrame::new(PixelFormat::Yuv420p, 2, 2, i420);
        let source = Arc::new(LuminaFrame::new(Duration::ZERO, DecodedFrame::Cpu(cpu)));
        let frame = VideoFrame::from_lumina(source, LIMITED_709).expect("yuv");
        let rgb = frame.to_rgb().expect("converts");
        // The shared chroma is red's, so black and white come out tinted; red itself is within a level.
        assert_eq!(rgb.len(), 12);
        let red = &rgb[6..9];
        assert!(red[0] >= 254 && red[1] <= 1 && red[2] <= 1, "{red:?}");
    }

    #[test]
    fn colour_maps_onto_the_renderers_tags() {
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
        let colour = Colour::from_lumina(&hdr, 2160);
        assert_eq!(
            colour,
            Colour {
                matrix: Matrix::Bt2020,
                range: Range::Full,
                transfer: Transfer::Pq,
                primaries: Primaries::Bt2020
            }
        );
        assert_eq!(
            colour.video_color(),
            VideoColor {
                matrix: YCbCrMatrix::Bt2020Ncl,
                range: YCbCrRange::Full,
                primaries: ColorPrimaries::Bt2020,
                transfer: TransferFunction::Pq,
            }
        );
        let hlg = ColourInfo {
            transfer: colour::Transfer::Hlg,
            ..hdr
        };
        assert_eq!(
            Colour::from_lumina(&hlg, 1080).video_color().transfer,
            TransferFunction::Hlg
        );
        assert_eq!(
            Colour::guess(480).video_color(),
            VideoColor {
                matrix: YCbCrMatrix::Bt601,
                ..VideoColor::BT709
            }
        );
    }
}
