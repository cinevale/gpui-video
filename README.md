# gpui-video

Video playback for [GPUI](https://github.com/cinevale/gpui), for the Rust implementation of
[Cinevale](https://github.com/cinevale/cinevale).

lumina-video decodes (audio, A/V sync, seeking, tracks); Cinevale's GPUI fork draws the frames on its own renderer
(Metal, wgpu-Vulkan, Direct3D 11), with the player's controls and subtitles as ordinary GPUI elements on top. This
crate is the glue: the GPUI video element, the player API (the C++ app's player behaviour is the specification), and
Cinevale's own lumina providers (a torrent byte source, hardware decoding, colour info, subtitles).

**Status:** started, nothing built yet. First step: agree the `VideoFrame` type (a hardware frame or CPU planes,
plus timestamp and colour info) with the GPUI renderer side. Order: macOS 8-bit H.264/HEVC end to end, then every
format and 10-bit/HDR on macOS, then Linux and Windows.

## Building

```sh
cargo build
cargo test
```

Contributing: read [AGENTS.md](AGENTS.md) first.

## Licence

[GPL-3.0](LICENSE), source code only.
