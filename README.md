# gpui-video

Video playback for [GPUI](https://github.com/cinevale/gpui), for the Rust implementation of
[Cinevale](https://github.com/cinevale/cinevale).

lumina-video decodes (audio, A/V sync, seeking, tracks); Cinevale's GPUI fork draws the frames on its own renderer
(Metal, wgpu-Vulkan, Direct3D 11), with the player's controls and subtitles as ordinary GPUI elements on top. This
crate is the glue: the GPUI video element, the player API (the C++ app's player behaviour is the specification), and
Cinevale's own lumina providers (a torrent byte source, hardware decoding, colour info, subtitles).

**Status:** phase 3, Linux first. `Player` plays files and http(s) URLs through lumina (play, pause, seek, speed,
volume, mute, start/end range, audio tracks) and tags every frame with the stream's colour (matrix, range, transfer,
primaries); `VideoView` draws it in a GPUI window with the fork's `paint_surface`: each frame is repacked into NV12
(8-bit) or P010 (10-bit) `CpuPlanes` and the renderer converts it to RGB with the frame's colour, tone mapping PQ and
HLG to SDR (BT.2390, 203-nit white, 1000-nit peak assumed). Checked on Linux (wgpu) with
H.264, HEVC 8 and 10-bit, VP9, AV1, MP4/WebM/MKV, BT.601 SD, PQ and HLG. Phase 3 adds the C++ player's rules:
subtitles, paused-for-cache, recording, screenshots, crop and aspect, the RGBA fallback, and real-time pacing for
clips without sound. Phase 4 (feature `torrents`) plays torrents while they download, through librqbit. Feature
`hwdec` decodes H.264 and 8-bit HEVC on the GPU through lumina's hwmedia provider: `Player::open_with(..,
Decoding::Hardware)` (NVDEC, then VA-API, then V4L2) copies frames to CPU memory and works with any renderer;
`Decoding::HardwareZeroCopy` (VA-API, Linux) hands GPUI the decoder's dmabufs, drawn with no copy by its wgpu
renderer on Vulkan. `element::decoding_for(window)` picks zero copy only when the window's renderer imports dmabufs and
runs on the decoder's GPU (on a laptop whose Vulkan default is another GPU, that's hardware with copies). Other streams
(VP9, AV1, 10-bit) decode in software, `Player::open` stays software, and `Player::decode_path` says which decoder
runs. Screenshots of zero-copy frames are refused (the pixels are only in the GPU's tiled memory). Not yet: request
headers, Windows, macOS.

What doesn't show right yet, and why:
- HDR is shown tone mapped to SDR on every display (no HDR output yet), assuming a 1000-nit peak: the stream's
  mastering metadata isn't read or passed on. Display P3 primaries are drawn as BT.709 and BT.2020 constant luminance
  as non-constant (`VideoSurface` has neither).
- Screenshots (`VideoFrame::save_png`) of PQ and HLG frames are their code values, not tone mapped (washed out).
- 10-bit frames cost a CPU repack to P010 every frame: 2.2-2.3 ms at 1080p, 8.4-9.2 ms at 4K here (`examples/play`
  under Xvfb, against 1.05 and 3.9-4.05 ms for the 8-bit rounding it replaces).
- Video that isn't 4:2:0 YUV at 8 or 10 bits (4:2:2, 4:4:4, 12-bit, and full-range "JPEG-style" streams) comes out
  of lumina as RGBA, converted with BT.601 whatever the stream says (its swscale context ignores the matrix,
  ffmpeg_media.rs:750-764); `VideoView` draws it through GPUI's image path (BGRA), so it plays, a copy per frame.

### The C++ player's rules, mapped

| mpv / `MpvPlayer` | Here |
|---|---|
| `aid` | `select_audio_track`; with an audio device lumina reopens the decoder on the new stream (tested). |
| `sid`, `sub-add`, `sub-auto` | `select_subtitle_track` (`None` = off), `add_subtitle`; files named like the video (`film.srt`, `film.en.srt`, `.ass`, `.ssa`, `.vtt`, `.sup`) load at open. |
| subtitle rendering | libass for ASS/SSA (full styling) and SRT/WebVTT (FFmpeg's default style); PGS/DVD/DVB decoded by FFmpeg into images. `Player::subtitle` gives a BGRA image for the current position at the shown size; `VideoView` draws it. |
| `paused-for-cache`, `cache-pause` | `State::Buffering`: playing with no frame to show for `STALL` (500 ms), the clock held; resumes when frames come. Frames lumina holds back because its audio clock stopped (no audio data) count as none. lumina's Linux decoder never reports buffering itself (`buffering_percent` is always 100, video.rs:1210). |
| `cache-pause-initial` | Same state before the first frame of a slow source. |
| `cache-pause-wait` (10 s cushion for live TV) | Gap: playback resumes on the first frame; lumina has no read-ahead fill to wait on for this path (`PacketPlayer::fill`, packet_player.rs:143, belongs to a player nothing uses yet). |
| `cache`, `demuxer-max-bytes`, `demuxer-max-back-bytes`, `demuxer-readahead-secs`, `cache-on-disk`, `demuxer-seekable-cache` | Gap: lumina's Linux decoder reads packets on demand to fill its frame queue, with no demuxer cache; its `ReadAhead` buffer (32 MiB, read_ahead.rs:7-8) is only used by `PacketPlayer`. No back buffer, no disk cache, no setting. For torrents, the downloaded file is the cache. |
| `user-agent`, `referrer`, `http-header-fields` | Gap: lumina opens network sources with only timeouts set (`open_cancellable`, ffmpeg_media.rs:352-379) and `CorePlayer::new(url)` (player.rs:181) takes no options; adding them needs a lumina change. |
| `stream-record` | `start_recording` / `stop_recording`: packets remuxed by FFmpeg into the extension's container, written as `.part` and renamed when finished (also on drop). |
| `screenshot-to-file` | `current_frame()` then `VideoFrame::save_png` (off the UI thread). |
| `video-crop`, `video-aspect-override` | `VideoView::set_crop`, `set_aspect` (width:height), applied when drawing. Subtitles keep their shape, as mpv draws them: text at square pixels in the shown area, bitmaps scaled to its height and centred. |
| torrent streams (`TorrentStreams`, mpv's stream callbacks) | `Source::Torrent(TorrentFile)` (feature `torrents`), see below. |

Subtitles and recording open the source a second time (lumina doesn't hand out its demuxer's packets): a network
source is fetched twice. libass is a C library: building needs `libass-dev` (0.17 or newer) found by pkg-config.

### Torrents (feature `torrents`)

`Player::open(&Source::Torrent(TorrentFile::new(handle, file)), ..)` plays a file of a librqbit torrent (our fork,
`cinevale/rqbit` at `d1d66124`) while it downloads. librqbit's seekable stream fetches the pieces at the read
position first; a read waits for them, which shows as `State::Buffering` once no frame has come for `STALL`.

How the bytes reach lumina: a loopback HTTP server per player, on `127.0.0.1` with a random port and a random
128-bit path (anything else gets 404; GET and HEAD only; one byte range per request; requests over 8 KiB or slower
than 10 s are refused; at most 6 connections), stopped and joined when the `Player` drops, which also ends every
read waiting for a piece. Not an FFmpeg custom I/O context behind a `DemuxerProvider`: lumina builds its providers
itself (`default_providers()` in `CorePlayer::init_decoder`, player.rs:369, and again in its audio thread,
audio_decoder.rs:83), so no provider of ours reaches it, and `CorePlayer::with_decoder` (player.rs:230) leaves
`audio_thread` `None` (player.rs:263): no sound. FFmpeg also has no public way to add a URL protocol. Over HTTP,
lumina's own path is used, sound included, and the subtitle reader, the probe and recordings open the same URL.
(That was lumina upstream; our fork takes providers, `CorePlayer::with_providers`, so a byte-source provider can
replace the server later.)

Measured on loopback (this machine, `tests/torrent.rs`, the 12 MB 1080p H.264 clip, 256 KiB pieces, moov at the
end): first frame from a fresh torrent 213-225 ms unlimited, 591-600 ms with the seeder at 2 MiB/s; a seek to 25 s
past the download's edge (3.2 of 12.6 MB here) shows a frame from there after 2.9-4.5 s at 2 MiB/s (0.20-0.21 s
once everything is here). Why the seek takes 3 s at 2 MiB/s (about 6 MB's worth) wasn't looked into.

What doesn't match the C++ player yet:
- No ready cushion (its `cache-pause-wait` of 30 s for torrents): playback resumes on the first frame, so a
  download slower than the bitrate alternates `Buffering` and short runs of `Playing` (seen at 192 KiB/s for a
  3.4 Mbit/s clip).
- FFmpeg gives up on a read after 15 s without data (lumina's `rw_timeout`), then reconnects and the server waits
  again; the player stays `Buffering` meanwhile. In the test where the seeder leaves for 20 s, playback resumed
  6.7 s after it came back (one run); in an earlier run the picture then jumped from 2.3 s to 9.3 s (cause not
  looked into).
- librqbit doesn't redial a seeder that left and came back by itself; finding it again is up to DHT or trackers.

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
cargo test --features torrents  # also the torrent tests (offline: seeder and downloader on 127.0.0.1)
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
