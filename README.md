# gpui-video

Video playback for [GPUI](https://github.com/cinevale/gpui), for the Rust implementation of
[Cinevale](https://github.com/cinevale/cinevale).

lumina-video decodes (audio, A/V sync, seeking, tracks); Cinevale's GPUI fork draws the frames on its own renderer
(Metal, wgpu-Vulkan, Direct3D 11), with the player's controls and subtitles as ordinary GPUI elements on top. This
crate is the glue: the GPUI video element, the player API (the C++ app's player behaviour is the specification), and
Cinevale's own lumina providers (a torrent byte source, hardware decoding, colour info, subtitles).

**Status:** phase 3, Linux first. `Player` plays files and http(s) URLs through lumina (play, pause, seek, speed,
volume, mute, start/end range, audio tracks) and tags every frame with the stream's colour (matrix, range, transfer,
primaries); `VideoView` draws it in a GPUI window with the fork's `paint_surface`: each frame is repacked into 8-bit
NV12 `CpuPlanes` and the renderer converts it to RGB with the frame's matrix and range. Checked on Linux (wgpu) with
H.264, HEVC 8 and 10-bit, VP9, AV1, MP4/WebM/MKV, BT.601 SD, PQ and HLG. Phase 3 adds the C++ player's rules:
subtitles, paused-for-cache, recording, screenshots, crop and aspect, the RGBA fallback, and real-time pacing for
clips without sound. Not yet: hardware frames, request headers, Windows, macOS.

What doesn't show right yet, and why:
- PQ and HLG frames show their code values as SDR (washed out), BT.2020 primaries show as BT.709, and 10-bit frames
  are rounded to 8 bits: GPUI's `VideoSurface` carries only the matrix and range, and 8-bit NV12 (renderer step 5).
- Video that isn't 4:2:0 YUV at 8 or 10 bits (4:2:2, 4:4:4, 12-bit, and full-range "JPEG-style" streams) comes out
  of lumina as RGBA, converted with BT.601 whatever the stream says (its swscale context ignores the matrix,
  ffmpeg_media.rs:750-764); `VideoView` draws it through GPUI's image path (BGRA), so it plays, a copy per frame.

### The C++ player's rules, mapped

| mpv / `MpvPlayer` | Here |
|---|---|
| `aid` | `select_audio_track`; with an audio device lumina reopens the decoder on the new stream (tested). |
| `sid`, `sub-add`, `sub-auto` | `select_subtitle_track` (`None` = off), `add_subtitle`; files named like the video (`film.srt`, `film.en.srt`, `.ass`, `.ssa`, `.vtt`, `.sup`) load at open. |
| subtitle rendering | libass for ASS/SSA (full styling) and SRT/WebVTT (FFmpeg's default style); PGS/DVD/DVB decoded by FFmpeg into images. `Player::subtitle` gives a BGRA image for the current position at the shown size; `VideoView` draws it. |
| `paused-for-cache`, `cache-pause` | `State::Buffering`: playing with no frame to show for `STALL` (500 ms), the clock held; resumes when frames come. lumina's Linux decoder never reports buffering itself (`buffering_percent` is always 100, video.rs:1210). |
| `cache-pause-initial` | Same state before the first frame of a slow source. |
| `cache-pause-wait` (10 s cushion for live TV) | Gap: playback resumes on the first frame; lumina has no read-ahead fill to wait on for this path (`PacketPlayer::fill`, packet_player.rs:143, belongs to a player nothing uses yet). |
| `cache`, `demuxer-max-bytes`, `demuxer-max-back-bytes`, `demuxer-readahead-secs`, `cache-on-disk`, `demuxer-seekable-cache` | Gap: lumina's Linux decoder reads packets on demand to fill its frame queue, with no demuxer cache; its `ReadAhead` buffer (32 MiB, read_ahead.rs:7-8) is only used by `PacketPlayer`. No back buffer, no disk cache, no setting. Torrent and trailer caching need a lumina provider (phase 4). |
| `user-agent`, `referrer`, `http-header-fields` | Gap: lumina opens network sources with only timeouts set (`open_cancellable`, ffmpeg_media.rs:352-379) and `CorePlayer::new(url)` (player.rs:181) takes no options; adding them needs a lumina change. |
| `stream-record` | `start_recording` / `stop_recording`: packets remuxed by FFmpeg into the extension's container, written as `.part` and renamed when finished (also on drop). |
| `screenshot-to-file` | `current_frame()` then `VideoFrame::save_png` (off the UI thread). |
| `video-crop`, `video-aspect-override` | `VideoView::set_crop`, `set_aspect` (width:height), applied when drawing. |

Subtitles and recording open the source a second time (lumina doesn't hand out its demuxer's packets): a network
source is fetched twice. libass is a C library: building needs `libass-dev` (0.17 or newer) found by pkg-config.

### Not done on macOS

Nothing here has been built or run on macOS. Phase 2 still needs there: a VideoToolbox `VideoDecoderProvider`
(FFmpeg's hwaccel, `DecodedFrame::MacOS` for H.264, HEVC 8/10-bit, AV1/VP9 where the hardware has them, P010 for
10-bit), handing its `CVPixelBuffer` to `paint_surface` without a copy; and the same format and colour checks as
on Linux (`tests/formats.rs`, `tests/vs_ffmpeg.rs`, whose renderer half is Linux-only) run against the Metal renderer.

## Building

System libraries (Debian/Ubuntu names): FFmpeg 7 development files (`libavcodec-dev libavformat-dev libavutil-dev
libswscale-dev libswresample-dev`), libass (`libass-dev`, 0.17 or newer, for subtitles), ALSA (`libasound2-dev`),
`pkg-config`, `libclang-dev` (for FFmpeg's bindings), and for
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
and pauses; `--sub FILE`, `--seek SECONDS`, `--crop W:H` and `--aspect W:H` do what they say.

Contributing: read [AGENTS.md](AGENTS.md) first.

## Licence

[GPL-3.0](LICENSE), source code only.
