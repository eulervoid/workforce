//! Runs an agent harness over ACP and records everything that crosses the connection.

mod background;
mod permission;
mod run;
mod scrub;
mod transcript;
pub mod usage;

pub use agent_client_protocol::v1::schema::ToolKind;
pub use agent_client_protocol::{AcpAgentConfig, BoxFuture};
pub use background::{Background, BackgroundKind, BackgroundWork};
pub use permission::{
    Decider, Decision, MissingOption, Permission, PermissionRequest, Permissions,
};
pub use run::{
    AgentSessionId, BLOCK_CALLS, CancelHandle, Conversation, Error, KnownHarness, Launch, Model,
    Opening, Protocol, Settled, StopReason, UsageLimit, models,
};
pub use transcript::{Direction, TranscriptEntry, TranscriptLine, scrubbed_in};
pub use usage::UsageUpdate;
