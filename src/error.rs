//! Structured error types for `blive-proto`.

use thiserror::Error;

/// Errors that can occur while decoding compressed or nested Bilibili binary frames.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("invalid frame length or truncated frame")]
    InvalidFrame,
    #[error("invalid command JSON")]
    InvalidJson,
    #[error("invalid authentication reply")]
    InvalidAuthReply,
    #[error("WebSocket authentication rejected (code {code})")]
    AuthRejected { code: i64 },
    #[error("frame count exceeded {limit}")]
    FrameCountExceeded { limit: usize },
    #[error("unsupported message version {0}")]
    UnsupportedVersion(u16),
    #[error("decompressed payload exceeded safety limit of {limit} bytes")]
    DecompressLimitExceeded { limit: usize },
    #[error("nested frame recursion exceeded safety limit of {max_depth}")]
    MaxRecursionDepthExceeded { max_depth: usize },
    #[error("frame decompression failed: {0}")]
    DecompressFailed(String),
}

/// Unified typed error returned across HTTP, WebSocket, auth, and protocol operations.
#[derive(Debug, Error)]
pub enum BiliError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("invalid HTTP header: {0}")]
    InvalidHeader(String),
    #[error("{context} HTTP request failed: {message}")]
    Http {
        context: &'static str,
        message: String,
    },
    #[error("{context} JSON decode failed: {message}")]
    Json {
        context: &'static str,
        message: String,
    },
    #[error("Bilibili {endpoint} API failed (code {code}): {message}")]
    Api {
        endpoint: &'static str,
        code: i64,
        message: String,
    },
    #[error("authentication required: {0}")]
    AuthRequired(String),
    #[error("WebSocket error: {0}")]
    WebSocket(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame decode error: {0}")]
    Frame(#[from] FrameError),
    #[error("protobuf error: {0}")]
    Protobuf(String),
}

impl BiliError {
    /// Returns `true` when the error represents an expired/invalid login session (`-101` / `-111`).
    pub fn is_auth_expired(&self) -> bool {
        matches!(
            self,
            Self::Api {
                code: -101 | -111,
                ..
            }
        )
    }

    /// Returns `true` when the error represents Bilibili risk-control throttling (`-352` / `-412`).
    pub fn is_risk_control(&self) -> bool {
        matches!(
            self,
            Self::Api {
                code: -352 | -412,
                ..
            }
        )
    }
}

/// Structured errors returned when sending a Bilibili live danmaku message.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SendDanmakuError {
    #[error("Not logged in")]
    NotLoggedIn,
    #[error("Not connected to a live room")]
    NotConnected,
    #[error("Danmaku message is empty")]
    EmptyMessage,
    #[error("Danmaku message exceeds {max} characters")]
    MessageTooLong { max: usize },
    #[error("{}", if .0.is_empty() { "Sending too fast".to_string() } else { format!("Rate limited: {}", .0) })]
    RateLimited(String),
    #[error("{}", if .0.is_empty() { "Login session expired".to_string() } else { format!("Login session expired: {}", .0) })]
    AuthExpired(String),
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Network(String),
}

pub type Result<T> = std::result::Result<T, BiliError>;
