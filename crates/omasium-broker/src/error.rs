//! Typed errors for `omasium-broker` transport, framing, pairing, and IPC.

use omasium_protocol::ActionStatus;
use std::io;
use thiserror::Error;

/// Errors returned by [`crate::BrokerServer`] and [`crate::BrokerClient`].
#[derive(Debug, Error)]
pub enum BrokerError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON framing error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame exceeds maximum allowed size ({max} bytes)")]
    FrameTooLarge { max: usize },
    #[error("broker authentication denied: {0}")]
    AuthDenied(String),
    #[error("protocol version mismatch: expected {expected}, got {actual}")]
    ProtocolVersionMismatch { expected: u32, actual: u32 },
    #[error("request timed out")]
    Timeout,
    #[error("broker connection closed")]
    Disconnected,
    #[error("unexpected wire message: {0}")]
    UnexpectedMessage(String),
    #[error("peer credential check failed: {0}")]
    PeerAuthFailed(String),
    #[error("unknown pending decision '{0}'")]
    UnknownDecision(String),
    #[error("decision '{0}' has already been resolved")]
    DecisionAlreadyResolved(String),
    #[error("random token generation failed: {0}")]
    Rng(String),
}

impl BrokerError {
    /// Map a transport/broker error to its closest stable [`ActionStatus`].
    #[must_use]
    pub const fn to_action_status(&self) -> ActionStatus {
        match self {
            Self::AuthDenied(_) | Self::PeerAuthFailed(_) => ActionStatus::Denied,
            Self::ProtocolVersionMismatch { .. } => ActionStatus::Unsupported,
            Self::Timeout => ActionStatus::Timeout,
            Self::Disconnected => ActionStatus::Disconnected,
            Self::Io(_)
            | Self::Json(_)
            | Self::FrameTooLarge { .. }
            | Self::UnexpectedMessage(_)
            | Self::UnknownDecision(_)
            | Self::DecisionAlreadyResolved(_)
            | Self::Rng(_) => ActionStatus::Disconnected,
        }
    }
}
