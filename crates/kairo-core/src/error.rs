use std::fmt;

/// Workspace-wide error type.
///
/// Protocol-level failures are represented by variants so callers can react to
/// them (for example retrying a session request with the console's RP-Version
/// after [`Error::VersionMismatch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Unknown,
    InvalidData,
    BufferTooSmall,
    Memory,
    Network,
    ConnectionRefused,
    Timeout,
    Canceled,
    Disconnected,
    InvalidResponse,
    InvalidMac,
    VersionMismatch,
    FecFailed,
    Crypto,
    HttpNonOk(u16),
    Io(String),
    Protocol(String),
    NotSupported(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unknown => f.write_str("unknown error"),
            Error::InvalidData => f.write_str("invalid data"),
            Error::BufferTooSmall => f.write_str("buffer too small"),
            Error::Memory => f.write_str("out of memory"),
            Error::Network => f.write_str("network error"),
            Error::ConnectionRefused => f.write_str("connection refused"),
            Error::Timeout => f.write_str("timed out"),
            Error::Canceled => f.write_str("canceled"),
            Error::Disconnected => f.write_str("disconnected"),
            Error::InvalidResponse => f.write_str("invalid response"),
            Error::InvalidMac => f.write_str("invalid MAC"),
            Error::VersionMismatch => f.write_str("RP-Version mismatch"),
            Error::FecFailed => f.write_str("FEC decoding failed"),
            Error::Crypto => f.write_str("cryptographic failure"),
            Error::HttpNonOk(code) => write!(f, "HTTP status {code}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Protocol(e) => write!(f, "protocol error: {e}"),
            Error::NotSupported(e) => write!(f, "not supported: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Error::Timeout,
            std::io::ErrorKind::ConnectionRefused => Error::ConnectionRefused,
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof => Error::Disconnected,
            _ => Error::Io(e.to_string()),
        }
    }
}

impl From<std::string::FromUtf8Error> for Error {
    fn from(_: std::string::FromUtf8Error) -> Self {
        Error::InvalidData
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
