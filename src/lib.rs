//! Video playback for GPUI, for Cinevale.
//!
//! The glue between lumina-video (decoding, audio, A/V sync) and Cinevale's GPUI fork (drawing frames with
//! colour info on Metal, wgpu-Vulkan and Direct3D 11). [`Player`] plays a source and [`convert`] is the draft
//! `VideoFrame` contract with the renderer side.

pub mod convert;
pub mod player;

pub use convert::VideoFrame;
pub use player::{Player, PlayerError, Source, State};
