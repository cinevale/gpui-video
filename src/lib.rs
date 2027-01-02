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
pub mod network;
pub mod player;
mod record;
pub mod subtitle_timing;
pub mod subtitles;
pub mod thumbnail;
#[cfg(feature = "torrents")]
pub mod torrent;

pub use convert::{ScreenshotError, VideoFrame};
pub use element::VideoView;
/// VLC's Adjust Image, Sharpen and Transform, for [`VideoView::set_picture_adjust`].
pub use gpui::{PictureAdjust, PictureTransform};
/// The audio output devices as (stable id, name), and the one new players open on (`None`: the system's default; a
/// device that's gone falls back to it). A player already open keeps its device: reopen to switch.
pub use lumina_video_core::audio::{
    output_devices, preferred_output_device, set_preferred_output_device,
};
/// VLC's equalizer: its bands, presets and settings ([`Player::set_equalizer`]).
pub use lumina_video_core::audio_effects::{AudioEffects, StereoMode};
pub use lumina_video_core::audio_mix::MixMode;
pub use lumina_video_core::equalizer::{EQ_BANDS, EQ_BANDS_HZ, EQ_MAX_DB, EQ_PRESETS, Equalizer};
pub use lumina_video_core::media_backend::Deinterlace;
pub use network::{Failure, FailureKind, NetworkOptions};
#[cfg(feature = "hwdec")]
pub use player::Decoding;
pub use player::{
    CacheState, Chapter, DecodePath, DecodePathInfo, MAX_SUBTITLE_DELAY_MS, MAX_VOLUME, Player,
    PlayerError, Program, STEP_BACK_RETRIES, Source, State, StepBack, Variant, VideoOptions,
    VideoTrack,
};
pub use record::{RecordError, Recorded, RecordingFinish};
pub use subtitle_timing::SubtitleDuration;
pub use subtitles::{
    SecondaryPlace, SubtitleError, SubtitleImage, SubtitleImages, SubtitleStyle, SubtitleTrack,
};
pub use thumbnail::{ThumbnailError, save_thumbnail};
#[cfg(feature = "torrents")]
pub use torrent::TorrentFile;
