//! Versioned JSON wire messages exchanged over the broker's Unix domain socket.

use crate::auth::{CallerSummary, ClientHandshake};
use omasium_protocol::{ActionRequest, ActionResponse, ActionStatus, EventEnvelope};
use serde::{Deserialize, Serialize};

/// Messages sent from a [`crate::BrokerClient`] to [`crate::BrokerServer`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireClientMessage {
    /// First message on every connection: declares protocol version and credentials.
    Authenticate {
        protocol_version: u32,
        handshake: ClientHandshake,
    },
    /// Dispatch a typed catalog action under the authenticated caller identity.
    Request(Box<ActionRequest>),
    /// Request cancellation of an in-flight request by ID.
    Cancel { request_id: String },
}

/// Messages sent from [`crate::BrokerServer`] to [`crate::BrokerClient`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireServerMessage {
    /// Connection authenticated under `caller`.
    Authenticated {
        protocol_version: u32,
        caller: CallerSummary,
    },
    /// Authentication rejected (connection is closed immediately; never opens a human window).
    AuthRejected {
        protocol_version: u32,
        status: ActionStatus,
        exit_code: i32,
        reason: String,
    },
    /// Response to an [`ActionRequest`].
    Response(Box<ActionResponse>),
    /// Asynchronous event notification.
    Event(Box<EventEnvelope>),
}
