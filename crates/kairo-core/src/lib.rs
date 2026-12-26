//! Core types shared across the kairo workspace.
//!
//! This crate is deliberately dependency-light and free of I/O so that it can
//! be used from the protocol, crypto, client, media and UI crates alike.

pub mod audio;
pub mod controller;
pub mod error;
pub mod profile;
pub mod seq;
pub mod target;

pub use audio::AudioHeader;
pub use controller::{
    Button, ControllerState, ControllerTouch, TOUCHES_MAX,
};
pub use error::{Error, Result};
pub use profile::{Codec, FpsPreset, ResolutionPreset, VideoProfile};
pub use target::Target;
