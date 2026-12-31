//! Video playback for GPUI, for Cinevale.
//!
//! The glue between lumina-video (decoding, audio, A/V sync) and Cinevale's GPUI fork (drawing frames with
//! colour info on Metal, wgpu-Vulkan and Direct3D 11). [`Player`] plays a source, [`convert`] turns its frames
//! into the fork's `VideoSurface`, and [`VideoView`] shows a player in a GPUI window, with its subtitles.
//!
//! `unsafe` is denied crate-wide and forbidden in every module but the two FFI ones, `ass` (libass) and `ff`
//! (`FFmpeg` fields ffmpeg-next doesn't wrap).

mod ass;
pub mod convert;
#[cfg(all(target_os = "linux", feature = "hwdec"))]
mod dmabuf;
pub mod element;
mod ff;
mod loopback;
pub mod player;
mod record;
#[doc(hidden)]
pub mod source_cache;
pub mod subtitles;
#[cfg(feature = "torrents")]
pub mod torrent;

pub use convert::{ScreenshotError, VideoFrame};
pub use element::VideoView;
#[cfg(feature = "hwdec")]
pub use player::Decoding;
pub use player::{DecodePath, DecodePathInfo, Player, PlayerError, Source, State};
pub use record::RecordError;
pub use subtitles::{SubtitleError, SubtitleImage, SubtitleTrack};
#[cfg(feature = "torrents")]
pub use torrent::TorrentFile;
