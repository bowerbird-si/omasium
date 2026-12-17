//! Local Unix-socket IPC broker, explicit owner pairing, scoped caller
//! identities, and authority-enforced action dispatch for Omasium
//! (`docs/cli.md`, `docs/implementation.md` Phase 4.3).

pub mod auth;
pub mod dispatch;
pub mod error;
pub mod ipc;
pub mod wire;

pub use auth::{
    CallerIdentity, CallerSummary, ClientHandshake, DecisionOutcome, DecisionStatus,
    ExternalClientScope, GrantToken, LoanScope, LoanToken, OrganizeGrantScope, OwnerScope,
    PairingToken, PendingDecision,
};
pub use dispatch::BrokerHost;
pub use error::BrokerError;
pub use ipc::{BrokerClient, BrokerServer, MAX_FRAME_BYTES, default_socket_path};
pub use wire::{WireClientMessage, WireServerMessage};
