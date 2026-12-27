//! Threaded PlayStation Remote Play client.
//!
//! [`Session::connect`] performs the full connection flow on background
//! threads and reports progress through a channel of [`Event`]s:
//!
//! ```text
//! session-init (TCP 9295) -> CTRL handshake + PIN + session id (TCP 9295)
//!     -> Takion handshake + BIG/BANG/STREAMINFO (UDP 9296) -> streaming
//! ```
//!
//! Video frames are delivered as complete Annex-B access units
//! ([`Event::Video`]), audio as Opus packets ([`Event::Audio`]). Controller
//! input is sent with [`Session::set_controller_state`].
//!
//! ## Example
//!
//! ```no_run
//! use kairo_client::{ConnectConfig, Credentials, Event, Session};
//! use kairo_core::VideoProfile;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let creds: Credentials = serde_json::from_str(&std::fs::read_to_string("kairo.json")?)?;
//! let mut cfg = ConnectConfig::from_credentials(&creds);
//! cfg.video_profile = VideoProfile::default(); // 1080p60
//! let session = Session::connect(cfg)?;
//! while let Some(event) = session.recv() {
//!     match event {
//!         Event::PinRequest { .. } => session.send_pin("12345678"),
//!         Event::Connected { .. } => break,
//!         Event::Disconnected { reason } => {
//!             eprintln!("disconnected: {reason}");
//!             return Ok(());
//!         }
//!         _ => {}
//!     }
//! }
//! # Ok(()) }
//! ```

pub mod config;
mod ctrl;
pub mod gamepad;
pub mod ops;
pub mod psn;
pub mod psn_holepunch;
mod senkusha;
mod session;
mod stream;
pub mod upnp;

pub use config::{ConnectConfig, Credentials, PsnConnectConfig};
pub use kairo_protocol::receiver::{AudioEvent, VideoEvent, VideoProfileHeader};
pub use kairo_protocol::tkproto::ConnectionQualityPayload;
pub use ops::{ProbeResult, probe_session, register};
pub use senkusha::{SenkushaResult, probe as probe_senkusha};
pub use session::{Command, Event, Session, TriggerEffects};

/// Errors surfaced synchronously by [`Session::connect`].
pub use kairo_core::Error;
