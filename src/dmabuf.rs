//! Hardware frames in dmabufs, handed to GPUI's renderer as they are, with no copy (Linux, feature `hwdec`).
//!
//! Who owns what: GPUI's `DmaBufImage` holds lumina's frame as its owner; the frame holds hwmedia's exported surface
//! and its fds. GPUI drops the image only after the last GPU submission that sampled it has finished, so the decoder
//! can't reuse the surface while it's read. Nothing here opens or closes an fd.

#![allow(
    unsafe_code,
    reason = "GPUI's DmaBufImage::new takes the caller's word for the fds; the one block says why it holds"
)]

use std::any::Any;
use std::sync::Arc;

use gpui::{CpuFormat, DmaBufImage, DmaBufPlane, VideoImage};
use lumina_video_core::video::{LinuxGpuSurface, PixelFormat, VideoFrame as LuminaFrame};

use crate::convert::{ConvertError, cpu_planes, gpui_size};

/// `surface`, part of `frame`, as GPUI's dmabuf image, with the decoder's CPU copy (if it made one) as the fallback
/// a renderer that can't import it draws.
pub(crate) fn image(
    surface: &LinuxGpuSurface,
    frame: &Arc<LuminaFrame>,
) -> Result<VideoImage, ConvertError> {
    let format = match surface.format {
        PixelFormat::Nv12 => CpuFormat::Nv12,
        PixelFormat::P010 => CpuFormat::P010,
        other => return Err(ConvertError::UnsupportedFormat(other)),
    };
    let plane = |index: usize| -> Result<DmaBufPlane, ConvertError> {
        let plane = surface
            .planes
            .get(index)
            .ok_or(ConvertError::Malformed("a dmabuf plane is missing"))?;
        Ok(DmaBufPlane {
            fd: plane.fd,
            offset: u32::try_from(plane.offset)
                .map_err(|_| ConvertError::Malformed("a dmabuf plane starts past 4 GiB"))?,
            stride: plane.stride,
        })
    };
    let planes = [plane(0)?, plane(1)?];
    let fallback = surface
        .cpu_fallback
        .as_ref()
        .map(|cpu| cpu_planes(cpu.format, cpu.width, cpu.height, &cpu.planes))
        .transpose()?;
    let owner: Arc<dyn Any + Send + Sync> = frame.clone();
    // SAFETY: the fds are `surface`'s, which `owner` (lumina's frame) keeps open for as long as GPUI holds the image;
    // lumina's one dmabuf producer, hwmedia's VA-API decoder, exports a surface only after vaSyncSurface
    // (hwmedia d65b54e, the rev pinned in Cargo.toml: src/vaapi/decoder.rs:831 for H.264, hevc_decoder.rs:725,
    // vp9_decoder.rs:263), so the decoder has finished writing it.
    let image = unsafe {
        DmaBufImage::new(
            format,
            gpui_size(surface.width, surface.height)?,
            surface.modifier,
            planes,
            owner,
            fallback,
        )
    }
    .map_err(|e| ConvertError::DmaBuf(format!("{e:#}")))?;
    Ok(VideoImage::DmaBuf(image))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use lumina_video_core::video::{CpuFrame, DecodedFrame, DmaBufPlane as LuminaPlane, Plane};

    use crate::convert::{Colour, VideoFrame};

    /// A 4x2 frame "in a dmabuf" with planes at (offset, stride). A plain file of `len` bytes stands in for the
    /// dmabuf: building the image only reads its size.
    fn frame(
        format: PixelFormat,
        len: u64,
        planes: &[(u64, u32)],
        fallback: Option<CpuFrame>,
    ) -> (Arc<LuminaFrame>, std::fs::File) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("gpui-video-dmabuf-{}-{n}", std::process::id()));
        let file = std::fs::File::create(&path).expect("scratch file");
        file.set_len(len).expect("sized");
        std::fs::remove_file(&path).expect("unlinked; the fd stays open");
        let planes = planes
            .iter()
            .map(|&(offset, stride)| LuminaPlane {
                fd: file.as_raw_fd(),
                offset,
                stride,
                size: 0,
            })
            .collect();
        // SAFETY: the file outlives every use of the surface in these tests (it's returned beside the frame), and
        // nothing maps it.
        let surface =
            unsafe { LinuxGpuSurface::new(planes, 4, 2, format, 0, true, fallback, Arc::new(())) };
        let frame = Arc::new(LuminaFrame::new(
            Duration::ZERO,
            DecodedFrame::Linux(surface),
        ));
        (frame, file)
    }

    fn surface(frame: &Arc<LuminaFrame>) -> &LinuxGpuSurface {
        frame.frame.as_linux_surface().expect("a Linux surface")
    }

    #[test]
    fn a_dmabuf_frame_becomes_gpuis_image_and_keeps_the_frame_alive() {
        // NV12 4x2: Y rows of 4 bytes at 0, CbCr (2 pairs per row, 1 row) at 8.
        let (source, _file) = frame(PixelFormat::Nv12, 12, &[(0, 4), (8, 4)], None);
        let frame = VideoFrame::from_lumina(Arc::clone(&source), Colour::guess(2)).expect("yuv");
        let surface = frame.to_surface().expect("converts");
        let VideoImage::DmaBuf(image) = &surface.image else {
            panic!("a dmabuf frame becomes a dmabuf image")
        };
        assert_eq!(image.format(), CpuFormat::Nv12);
        assert_eq!((image.size().width.0, image.size().height.0), (4, 2));
        assert_eq!(
            image.planes().map(|p| (p.offset, p.stride)),
            [(0, 4), (8, 4)]
        );
        assert!(image.fallback().is_none());
        // GPUI holds lumina's frame (and so the decoder's surface) until it drops the image.
        let held = Arc::strong_count(&source);
        drop(surface);
        assert_eq!(Arc::strong_count(&source), held - 1);
    }

    #[test]
    fn the_decoders_cpu_copy_becomes_the_fallback() {
        let i420 = CpuFrame::new(
            PixelFormat::Yuv420p,
            4,
            2,
            vec![
                Plane {
                    data: vec![16; 8],
                    stride: 4,
                },
                Plane {
                    data: vec![128; 2],
                    stride: 2,
                },
                Plane {
                    data: vec![130; 2],
                    stride: 2,
                },
            ],
        );
        let (source, _file) = frame(PixelFormat::Nv12, 12, &[(0, 4), (8, 4)], Some(i420));
        let VideoImage::DmaBuf(image) = image(surface(&source), &source).expect("converts") else {
            panic!("a dmabuf image")
        };
        let fallback = image.fallback().expect("the CPU copy");
        assert_eq!(fallback.format(), CpuFormat::Nv12);
        assert_eq!(&fallback.cb_cr()[..], &[128, 130, 128, 130]);
    }

    #[test]
    fn p010_dmabufs_stay_ten_bit() {
        let (source, _file) = frame(PixelFormat::P010, 24, &[(0, 8), (16, 8)], None);
        let VideoImage::DmaBuf(image) = image(surface(&source), &source).expect("converts") else {
            panic!("a dmabuf image")
        };
        assert_eq!(image.format(), CpuFormat::P010);
    }

    #[test]
    fn dmabufs_that_dont_hold_the_frame_are_refused() {
        let refused = |format, len, planes: &[(u64, u32)]| {
            let (source, _file) = frame(format, len, planes, None);
            image(surface(&source), &source).err()
        };
        assert_eq!(
            refused(PixelFormat::Yuv420p, 12, &[(0, 4), (8, 2), (10, 2)]),
            Some(ConvertError::UnsupportedFormat(PixelFormat::Yuv420p))
        );
        assert_eq!(
            refused(PixelFormat::Nv12, 12, &[(0, 4)]),
            Some(ConvertError::Malformed("a dmabuf plane is missing"))
        );
        assert_eq!(
            refused(PixelFormat::Nv12, 12, &[(0, 4), (1 << 32, 4)]),
            Some(ConvertError::Malformed("a dmabuf plane starts past 4 GiB"))
        );
        // A stride shorter than a row, and a CbCr plane past the end of the buffer: GPUI's checks, with its words.
        let short = refused(PixelFormat::Nv12, 12, &[(0, 2), (8, 4)]);
        assert!(
            matches!(&short, Some(ConvertError::DmaBuf(why)) if why.contains("stride")),
            "{short:?}"
        );
        let past = refused(PixelFormat::Nv12, 11, &[(0, 4), (8, 4)]);
        assert!(
            matches!(&past, Some(ConvertError::DmaBuf(why)) if why.contains("past the dmabuf")),
            "{past:?}"
        );
    }
}
