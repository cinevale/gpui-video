# gpui-video

Video playback for [GPUI](https://github.com/cinevale/gpui), for the Rust implementation of
[Cinevale](https://github.com/cinevale/cinevale).

lumina-video decodes (audio, A/V sync, seeking, tracks); Cinevale's GPUI fork draws the frames on its own renderer
(Metal, wgpu-Vulkan, Direct3D 11), with the player's controls and subtitles as ordinary GPUI elements on top. This
crate is the glue: the GPUI video element, the player API (the C++ app's player behaviour is the specification), and
Cinevale's own lumina providers (a torrent byte source, hardware decoding, colour info, subtitles).

**Status:** phase 1, Linux first. `Player` plays files and http(s) URLs through lumina (play, pause, seek, speed,
volume, mute, start/end range, audio tracks); `VideoView` draws it in a GPUI window through a CPU stopgap
(YUV→BGRA on the CPU, `paint_image` per frame) until the GPUI fork's cross-platform `paint_surface` lands. The
`VideoFrame` type in `convert` (CPU planes or a GPU surface, plus timestamp and colour info) is a **draft** to agree
with the GPUI renderer side. Not yet: subtitles, cache/buffering states, hardware frames, HDR, macOS/Windows checks.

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

`CINEVALE_MEDIA` points the script and the tests at another media folder. In the example, space or a click plays
and pauses.

Contributing: read [AGENTS.md](AGENTS.md) first.

## Licence

[GPL-3.0](LICENSE), source code only.
