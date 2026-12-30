//! Hardware decoding drawn by GPUI's wgpu renderer offscreen (feature `hwdec`, Linux): frames handed over as dmabufs
//! (`HardwareZeroCopy`) or copied to CPU memory (`Hardware`), against the same frames decoded in software.
//!
//! Ignored by default: they need VA-API and a Vulkan GPU, and zero copy needs the renderer on the GPU VA-API decodes
//! on. On a machine with two GPUs, name it: `GPUI_DEVICE_ID=0x9a68 cargo test --features hwdec --test zero_copy --
//! --ignored --test-threads=1` (0x9a68 is the Intel GPU here; GPUI picks the NVIDIA one otherwise, which can't import
//! Intel's surfaces and would draw nothing: hwmedia's dmabuf frames carry no CPU copy to fall back on). One at a
//! time: they play in real time while drawing every frame, and the lifetime test samples the whole process's GPU
//! memory.

#![cfg(all(target_os = "linux", feature = "hwdec"))]

mod common;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use common::{H264, HEVC_10BIT, PQ, UHD_HEVC, VP9, diff_stats, draw, media, scene};
use gpui::PlatformHeadlessRenderer;
use gpui_video::convert::{ConvertError, PixelFormat};
use gpui_video::{DecodePath, Decoding, Player, ScreenshotError, Source, VideoFrame};

/// Opens `name` muted with `decoding`, playing.
fn open(name: &str, decoding: Decoding) -> Player {
    let path = media(name);
    let mut player =
        Player::open_with(&Source::Path(path), None, None, decoding).expect("valid source");
    player.set_muted(true);
    player.play();
    player
}

/// Plays `name` with `decoding` and hands each of its first `count` frames to `each` as it comes (frames aren't
/// kept: the decoder has a small pool of surfaces). Returns the decode path.
fn play(
    name: &str,
    decoding: Decoding,
    count: usize,
    mut each: impl FnMut(&VideoFrame),
) -> DecodePath {
    let mut player = open(name, decoding);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = 0;
    while seen < count {
        assert!(
            Instant::now() < deadline,
            "{name}: {seen} of {count} frames after 60 s; state {:?}",
            player.state()
        );
        match player.poll().expect("frames convert") {
            Some(frame) => {
                each(&frame);
                seen += 1;
            }
            // A 250 Hz display's repaint interval; the wait is bounded by the deadline above.
            None => std::thread::sleep(Duration::from_millis(4)),
        }
    }
    player
        .decode_path()
        .expect("an open player knows its decoder")
        .path
}

/// The first `count` frames of `name` decoded with `decoding`, each drawn as it comes, against the same frames (by
/// timestamp) decoded in software by a second player playing alongside and drawn from CPU planes. Comparing as they
/// come keeps only the few frames one player is ahead by, so hundreds of frames can be compared.
fn draws_like_software(name: &str, decoding: Decoding, count: usize) {
    let (mut software, mut tested) = (open(name, Decoding::Software), open(name, decoding));
    let (mut theirs, mut ours) = (
        HashMap::<Duration, Vec<u8>>::new(),
        HashMap::<Duration, Vec<u8>>::new(),
    );
    let (mut seen, mut compared, mut worst) = (0, 0, (0.0f64, 0, 0));
    let mut compare = |pts: Duration, ours: &[u8], theirs: &[u8]| {
        compared += 1;
        for channel in 0..3 {
            let (max, mean, p999) = diff_stats(ours, theirs, 4, channel);
            // The same renderer and shader draw both, from the same decoded samples: every pixel within 3 levels.
            assert!(
                max <= 3,
                "{name} {decoding:?} at {pts:?}, channel {channel}: mean {mean}, p99.9 {p999}, max {max} (all \
                 black is a renderer that couldn't import the frame: see this file's header)"
            );
            worst = (worst.0.max(mean), worst.1.max(p999), worst.2.max(max));
        }
    };
    let mut renderer = gpui_renderer_wgpu::WgpuHeadlessRenderer::new().expect("a GPU");
    let mut draw = |frame: &VideoFrame| {
        let (scene, size) = scene(
            frame.to_surface().expect("converts"),
            frame.width,
            frame.height,
        );
        renderer
            .render_scene_to_image(&scene, size)
            .expect("draws")
            .into_bytes()
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while seen < count {
        assert!(
            Instant::now() < deadline,
            "{name}: {seen} of {count} frames after 120 s"
        );
        let mut idle = true;
        if let Some(frame) = software.poll().expect("frames convert") {
            idle = false;
            let drawn = draw(&frame);
            match ours.remove(&frame.pts) {
                Some(ours) => compare(frame.pts, &ours, &drawn),
                None => drop(theirs.insert(frame.pts, drawn)),
            }
        }
        if let Some(frame) = tested.poll().expect("frames convert") {
            idle = false;
            seen += 1;
            if decoding == Decoding::HardwareZeroCopy {
                // Drawn from the import alone: no CPU copy that a renderer could fall back to.
                assert!(frame.dmabuf().is_some(), "{name}: not a dmabuf frame");
                assert!(
                    frame.planes().is_none(),
                    "{name}: a dmabuf frame with CPU planes"
                );
            }
            let drawn = draw(&frame);
            match theirs.remove(&frame.pts) {
                Some(theirs) => compare(frame.pts, &drawn, &theirs),
                None => drop(ours.insert(frame.pts, drawn)),
            }
        }
        // A frame one player skipped never finds its pair: forget those over a second behind.
        let latest = software.position().min(tested.position());
        theirs.retain(|&pts, _| pts + Duration::from_secs(1) >= latest);
        ours.retain(|&pts, _| pts + Duration::from_secs(1) >= latest);
        if idle {
            // A 250 Hz display's repaint interval; the wait is bounded by the deadline above.
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    let path = tested
        .decode_path()
        .expect("an open player knows its decoder")
        .path;
    assert!(
        matches!(&path, DecodePath::Hardware { backend } if backend.ends_with("vaapi")),
        "{name}: {path:?}"
    );
    assert_eq!(
        software.decode_path().map(|p| p.path),
        Some(DecodePath::Software)
    );
    eprintln!(
        "{name} {decoding:?}: {compared} of {count} frames compared with software; worst mean {:.4}, worst p99.9 \
         {}, largest difference {}",
        worst.0, worst.1, worst.2
    );
    // Both players skip a frame now and then while the test draws; most must be common to both.
    assert!(
        compared >= count * 2 / 3,
        "{name}: only {compared} of {count} frames in common"
    );
}

#[test]
#[ignore = "needs VA-API and a Vulkan GPU that imports its dmabufs"]
fn zero_copy_h264_draws_like_software() {
    // 300 frames: a frame sampled before the decoder finished it (no sync before export) would show here.
    draws_like_software(H264, Decoding::HardwareZeroCopy, 300);
}

#[test]
#[ignore = "needs VA-API and a Vulkan GPU that imports its dmabufs"]
fn zero_copy_4k_hevc_draws_like_software() {
    draws_like_software(UHD_HEVC, Decoding::HardwareZeroCopy, 60);
}

/// 10-bit HEVC (Main 10) through VA-API as P010 dmabufs (cinevale/hwmedia `vaapi-main10`), drawn without a copy:
/// 1080p SDR, and 4K PQ (tone mapped by the renderer).
#[test]
#[ignore = "needs VA-API with HEVC Main 10 and a Vulkan GPU that imports its dmabufs"]
fn zero_copy_10bit_hevc_draws_like_software() {
    for (name, count) in [(HEVC_10BIT, 150), (PQ, 30)] {
        play(name, Decoding::HardwareZeroCopy, 1, |frame| {
            assert_eq!(frame.format, PixelFormat::P010, "{name}");
        });
        draws_like_software(name, Decoding::HardwareZeroCopy, count);
    }
}

/// The fallback when the renderer can't import (`decoding_for` picks `Hardware`): any GPU draws these.
#[test]
#[ignore = "needs VA-API"]
fn hardware_with_cpu_copies_draws_like_software() {
    draws_like_software(H264, Decoding::Hardware, 100);
}

/// Streams VA-API can't take with zero copy (VP9 through lumina's hwmedia route) step down to software decoding,
/// and still play with CPU frames.
#[test]
#[ignore = "needs VA-API"]
fn zero_copy_steps_down_to_software_for_what_vaapi_cant_decode() {
    let mut formats = Vec::new();
    let path = play(VP9, Decoding::HardwareZeroCopy, 5, |frame| {
        assert!(frame.dmabuf().is_none(), "a dmabuf frame");
        frame.to_surface().expect("a CPU frame converts");
        formats.push(frame.format);
    });
    assert_eq!(path, DecodePath::Software);
    assert!(
        formats.iter().all(|&f| f == PixelFormat::Yuv420p),
        "{formats:?}"
    );
}

/// A frame GPUI still holds after its player is dropped (a window closing mid-playback) keeps its decoder surface
/// alive and draws the same pixels.
#[test]
#[ignore = "needs VA-API and a Vulkan GPU that imports its dmabufs"]
fn a_zero_copy_frame_outlives_its_player() {
    let mut player = open(H264, Decoding::HardwareZeroCopy);
    let deadline = Instant::now() + Duration::from_secs(30);
    let frame = loop {
        assert!(Instant::now() < deadline, "no frame in 30 s");
        if let Some(frame) = player.poll().expect("frames convert") {
            break frame;
        }
        std::thread::sleep(Duration::from_millis(4));
    };
    let surface = frame.to_surface().expect("converts");
    drop(frame);
    let before = draw(surface.clone(), 1920, 1080).expect("a GPU");
    drop(player);
    let after = draw(surface, 1920, 1080).expect("a GPU");
    assert_eq!(diff_stats(&before, &after, 1, 0).0, 0, "pixels changed");
    assert!(
        // Colour channels only: alpha is always 255, which made this check pass on a black frame.
        before
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[..3].iter().any(|&c| c > 32)),
        "the frame drew black: the renderer didn't import it"
    );
}

/// A screenshot of a frame that is only in the GPU's memory says so instead of saving a wrong picture.
#[test]
#[ignore = "needs VA-API"]
fn a_zero_copy_frame_refuses_a_screenshot() {
    let dir = std::env::temp_dir().join(format!("gpui-video-zc-shot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let png = dir.join("shot.png");
    play(H264, Decoding::HardwareZeroCopy, 1, |frame| {
        assert_eq!(
            frame.save_png(&png),
            Err(ScreenshotError::Frame(ConvertError::NoCpuPixels))
        );
    });
    assert_eq!(
        std::fs::read_dir(&dir).expect("listed").count(),
        0,
        "nothing written"
    );
    std::fs::remove_dir(&dir).expect("clean up");
}

/// The process's open file descriptors.
fn fds() -> usize {
    std::fs::read_dir("/proc/self/fd").expect("procfs").count()
}

/// GPU memory this process holds on i915 (every DRM client's `drm-total-system0`, KiB), or 0 on other drivers.
fn gpu_kib() -> u64 {
    std::fs::read_dir("/proc/self/fdinfo")
        .expect("procfs")
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
        .filter(|info| info.contains("drm-driver:\ti915"))
        .filter_map(|info| {
            let line = info.lines().find(|l| l.starts_with("drm-total-system0:"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .sum()
}

/// Two minutes of 4K zero copy, every frame drawn: open fds and GPU memory don't grow (sampled every 10 s after a
/// 20 s warm-up), so frames, their surfaces and the imports are all released.
#[test]
#[ignore = "needs VA-API and a Vulkan GPU that imports its dmabufs; takes 2 minutes"]
fn two_minutes_of_4k_zero_copy_hold_no_fds_or_gpu_memory() {
    let path = media(UHD_HEVC);
    let mut renderer = gpui_renderer_wgpu::WgpuHeadlessRenderer::new().expect("a GPU");
    let mut player = Player::open_with(&Source::Path(path), None, None, Decoding::HardwareZeroCopy)
        .expect("valid source");
    player.play();
    let started = Instant::now();
    let (mut frames, mut samples, mut next_sample) = (0u64, Vec::new(), Duration::from_secs(20));
    while started.elapsed() < Duration::from_secs(120) {
        if player.state() == gpui_video::State::Ended {
            player.play();
        }
        if let Some(frame) = player.poll().expect("frames convert") {
            assert!(frame.dmabuf().is_some(), "not a dmabuf frame");
            let (scene, size) = scene(
                frame.to_surface().expect("converts"),
                frame.width,
                frame.height,
            );
            renderer.render_scene(&scene, size).expect("draws");
            frames += 1;
        } else {
            std::thread::sleep(Duration::from_millis(4));
        }
        if started.elapsed() >= next_sample {
            samples.push((fds(), gpu_kib()));
            next_sample += Duration::from_secs(10);
        }
    }
    eprintln!("{frames} frames; (fds, GPU KiB) every 10 s from 20 s: {samples:?}");
    assert!(frames > 3000, "{frames} frames drawn in 2 minutes");
    // Frames in flight (each holds one exported fd and the decoder's surface) vary by a few between samples: four
    // fds and one 4K NV12 surface (12 MiB) of slack. A leak grows with every frame, 30 a second, so the second
    // minute must not go above the first by more than that.
    let (first, second) = samples.split_at(samples.len() / 2);
    let most = |half: &[(usize, u64)]| {
        half.iter()
            .fold((0, 0), |(fds, gpu), &(f, g)| (fds.max(f), gpu.max(g)))
    };
    let ((fds_before, gpu_before), (fds_after, gpu_after)) = (most(first), most(second));
    assert!(fds_after <= fds_before + 4, "open fds grew: {samples:?}");
    assert!(
        gpu_after <= gpu_before + 12 * 1024,
        "GPU memory grew: {samples:?}"
    );
}

/// This process's resident memory (KiB), from `/proc/self/statm` (4 KiB pages).
fn rss_kib() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").expect("procfs");
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .expect("resident pages");
    pages * 4
}

/// Ten minutes of mixed playback, every frame drawn: 4K HEVC 8-bit and 4K HEVC 10-bit PQ with zero copy, and the
/// 1080p H.264 clip with zero copy and its sound playing; each seeks every few seconds and loops at its end. Open fds,
/// RSS and GPU memory, sampled every 30 s after a minute's warm-up, don't grow from the first half to the second.
/// Run it with `--release`: a debug build's wgpu loads the Vulkan validation layer by default, whose bookkeeping
/// grew RSS ~10 MiB a minute here (~2.5 MiB a minute without the layer, flat in release).
#[test]
#[ignore = "needs VA-API with HEVC Main 10, a Vulkan GPU that imports its dmabufs, and a sound device; takes 10 minutes"]
fn ten_minutes_of_mixed_playback_hold_no_fds_or_memory() {
    let mut renderer = gpui_renderer_wgpu::WgpuHeadlessRenderer::new().expect("a GPU");
    // (clip, seek period, player, frames drawn)
    let mut players: Vec<(&str, Duration, Player, u64)> = [
        (UHD_HEVC, Duration::from_secs(7)),
        (PQ, Duration::from_secs(9)),
        (H264, Duration::from_secs(11)),
    ]
    .into_iter()
    .map(|(name, every)| {
        let path = media(name);
        let mut player =
            Player::open_with(&Source::Path(path), None, None, Decoding::HardwareZeroCopy)
                .expect("valid source");
        player.set_muted(name != H264);
        player.play();
        (name, every, player, 0)
    })
    .collect();
    let started = Instant::now();
    let (mut samples, mut states) = (Vec::new(), Vec::new());
    let (mut next_sample, mut seeks) = (Duration::from_secs(60), 0u32);
    let mut next_seek: Vec<Duration> = players.iter().map(|p| p.1).collect();
    while started.elapsed() < Duration::from_secs(600) {
        let mut idle = true;
        for (i, (name, every, player, frames)) in players.iter_mut().enumerate() {
            if player.state() == gpui_video::State::Ended {
                player.seek(Duration::ZERO);
                player.play();
            }
            if started.elapsed() >= next_seek[i] {
                // Somewhere in the first 8 s of each clip (the shortest is 10 s), a different place each time.
                seeks += 1;
                player.seek(Duration::from_millis(u64::from(seeks * 1_234 % 8_000)));
                next_seek[i] += *every;
            }
            if let Some(frame) = player.poll().expect("frames convert") {
                idle = false;
                assert!(frame.dmabuf().is_some(), "{name}: not a dmabuf frame");
                let (scene, size) = scene(
                    frame.to_surface().expect("converts"),
                    frame.width,
                    frame.height,
                );
                renderer.render_scene(&scene, size).expect("draws");
                *frames += 1;
            }
        }
        if started.elapsed() >= next_sample {
            samples.push((fds(), rss_kib(), gpu_kib()));
            let at = |p: &Player| format!("{:?} at {:.1}", p.state(), p.position().as_secs_f64());
            states.push(players.iter().map(|p| (at(&p.2), p.3)).collect::<Vec<_>>());
            next_sample += Duration::from_secs(30);
        }
        if idle {
            // A 250 Hz display's repaint interval.
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    let drawn: Vec<_> = players.iter().map(|p| (p.0, p.3)).collect();
    eprintln!(
        "drawn {drawn:?}, {seeks} seeks; (fds, RSS KiB, GPU KiB) every 30 s from 60 s: {samples:?}; players' \
         (state, frames) at each sample: {states:?}"
    );
    for (name, frames) in &drawn {
        // 10 minutes at 30 fps is 18,000; seeks and loops restart the clock, so ask for half.
        assert!(
            *frames > 9_000,
            "{name}: {frames} frames drawn in 10 minutes"
        );
    }
    let (first, second) = samples.split_at(samples.len() / 2);
    // Medians, not maxima: three players seeking hold a varying number of 4K surfaces at once, and one sample of a
    // run that grew nothing caught 73 MiB more GPU memory than the rest. A leak moves the median.
    let median = |half: &[(usize, u64, u64)]| {
        let pick = |mut v: Vec<u64>| {
            v.sort_unstable();
            v[v.len() / 2]
        };
        (
            pick(half.iter().map(|s| s.0 as u64).collect()),
            pick(half.iter().map(|s| s.1).collect()),
            pick(half.iter().map(|s| s.2).collect()),
        )
    };
    let (before, after) = (median(first), median(second));
    // Slack: 8 fds, 32 MiB of RSS (decoder queues refill after a seek), two 4K P010 surfaces (48 MiB) of GPU memory.
    // A leak per frame or per seek grows well past these in 5 minutes.
    assert!(after.0 <= before.0 + 8, "open fds grew: {samples:?}");
    assert!(after.1 <= before.1 + 32 * 1024, "RSS grew: {samples:?}");
    assert!(
        after.2 <= before.2 + 48 * 1024,
        "GPU memory grew: {samples:?}"
    );
}
