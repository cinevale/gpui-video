//! Video playback for GPUI, for Cinevale.
//!
//! The glue between lumina-video (decoding, audio, A/V sync) and Cinevale's GPUI fork (drawing frames with
//! colour info on Metal, wgpu-Vulkan and Direct3D 11). [`convert`] is the draft `VideoFrame` contract with the
//! renderer side.

pub mod convert;

pub use convert::VideoFrame;
