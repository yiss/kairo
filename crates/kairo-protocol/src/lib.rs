//! Wire protocol for PlayStation Remote Play.
//!
//! This crate is transport-agnostic: it builds and parses the byte-level
//! messages, while [`kairo-client`](../kairo_client/index.html) owns sockets and
//! threads. See `docs/protocol.md` for the full flow.
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`discovery`] | UDP broadcast discovery (`SRCH`) and wake-up (`WAKEUP`) |
//! | [`http`] | HTTP header framing/parsing used on TCP 9295 |
//! | [`session`] | session-init request and response interpretation |
//! | [`regist`] | local PIN registration payload and response |
//! | [`ctrl`] | CTRL handshake, message framing and message types |
//! | [`launchspec`] | BIG message JSON launch specification |
//! | [`tkproto`] | protobuf codec for `tkproto.TakionMessage` |
//! | [`takion`] | Takion UDP packet codec (handshake, control, AV, feedback) |
//! | [`feedback`] | controller feedback state and history formatting |

pub mod bitstream;
pub mod ctrl;
pub mod discovery;
pub mod feedback;
pub mod frame;
pub mod http;
pub mod launchspec;
pub mod receiver;
pub mod regist;
pub mod reorder;
pub mod rudp;
pub mod session;
pub mod takion;
pub mod tkproto;

pub use discovery::{DiscoveryHost, HostState};
pub use http::HttpResponse;
pub use launchspec::LaunchSpec;
pub use regist::{RegistIdentity, RegisteredHost};
pub use session::{SessionOutcome, SessionResponse};
pub use tkproto::Message as TakionProtoMessage;
