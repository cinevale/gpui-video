# gpui-video

Video playback for [GPUI](https://github.com/cinevale/gpui), for the Rust implementation of
[Cinevale](https://github.com/cinevale/cinevale).

lumina-video decodes (audio, A/V sync, seeking, tracks); Cinevale's GPUI fork draws the frames on its own renderer
(Metal, wgpu-Vulkan, Direct3D 11), with the player's controls and subtitles as ordinary GPUI elements on top. This
crate is the glue: the GPUI video element, the player API (the C++ app's player behaviour is the specification), and
Cinevale's own lumina providers (a torrent byte source, hardware decoding, colour info, subtitles).

**Status:** phase 2, Linux first. `Player` plays files and http(s) URLs through lumina (play, pause, seek, speed,
volume, mute, start/end range, audio tracks) and tags every frame with the stream's colour (matrix, range, transfer,
primaries); `VideoView` draws it in a GPUI window with the fork's `paint_surface`: each frame is repacked into 8-bit
NV12 `CpuPlanes` and the renderer converts it to RGB with the frame's matrix and range. Checked on Linux (wgpu) with
H.264, HEVC 8 and 10-bit, VP9, AV1, MP4/WebM/MKV, BT.601 SD, PQ and HLG. Not yet: subtitles, cache/buffering
states, hardware frames, Windows.

What doesn't show right yet, and why:
- PQ and HLG frames show their code values as SDR (washed out), BT.2020 primaries show as BT.709, and 10-bit frames
  are rounded to 8 bits: GPUI's `VideoSurface` carries only the matrix and range, and 8-bit NV12 (renderer step 5).
- Video that isn't 4:2:0 YUV at 8 or 10 bits (4:2:2, 4:4:4, 12-bit, and full-range "JPEG-style" streams, such as
  many phone and screen recordings) isn't shown: lumina converts those to RGBA, which `VideoSurface` can't carry; the
  view reports an error instead.

### Not done on macOS

Nothing here has been built or run on macOS. Phase 2 still needs there: a VideoToolbox `VideoDecoderProvider`
(FFmpeg's hwaccel, `DecodedFrame::MacOS` for H.264, HEVC 8/10-bit, AV1/VP9 where the hardware has them, P010 for
10-bit), handing its `CVPixelBuffer` to `paint_surface` without a copy; and the same format and colour checks as
on Linux (`tests/formats.rs`, `tests/vs_ffmpeg.rs`, whose renderer half is Linux-only) run against the Metal renderer.

## Building

System libraries (Debian/Ubuntu names): FFmpeg 7 development files (`libavcodec-dev libavformat-dev libavutil-dev
libswscale-dev libswresample-dev`), ALSA (`libasound2-dev`), `pkg-config`, `libclang-dev` (for FFmpeg's bindings), and for
GPUI's window `libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libfreetype-dev` and a Vulkan driver.

```sh
cargo build
scripts/fetch-media.sh        # reference media (Big Buck Bunny, CC BY 3.0) into ~/.cache/cinevale-media
cargo test                    # media tests are skipped, saying so, when the files aren't there
cargo run --release --example play -- ~/.cache/cinevale-media/bbb-1080p-h264-30s.mp4
```

`CINEVALE_MEDIA` points the script and the tests at another media folder. The script needs `curl`, `sha256sum` and
`ffmpeg` with libx264, libx265 and zscale (libzimg): some clips (10-bit SDR, PQ, HLG, BT.601, the MKV) are made
from the official release, as listed at its top. The media tests also need `ffmpeg`/`ffprobe` on the path, and
`tests/vs_ffmpeg.rs` a Vulkan or GL adapter for GPUI's offscreen renderer. In the example, space or a click plays
and pauses.

Contributing: read [AGENTS.md](AGENTS.md) first.

## Licence

[GPL-3.0](LICENSE), source code only.
