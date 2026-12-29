//! Video playback for GPUI, for Cinevale.
//!
//! The glue between lumina-video (decoding, audio, A/V sync) and Cinevale's GPUI fork (drawing frames with
//! colour info on Metal, wgpu-Vulkan and Direct3D 11). [`Player`] plays a source, [`convert`] turns its frames
//! into the fork's `VideoSurface`, and [`VideoView`] shows a player in a GPUI window.

pub mod convert;
pub mod element;
pub mod player;

pub use convert::{ScreenshotError, VideoFrame};
pub use element::VideoView;
pub use player::{Player, PlayerError, Source, State};
