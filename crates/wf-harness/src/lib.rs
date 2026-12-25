//! Runs an agent harness over ACP and records everything that crosses the connection.

mod background;
mod permission;
mod run;
mod scrub;
mod transcript;
mod turn_end;
pub mod usage;

pub use agent_client_protocol::v1::schema::ToolKind;
pub use agent_client_protocol::{AcpAgentConfig, BoxFuture};
pub use background::{Background, BackgroundKind, BackgroundWork};
pub use permission::{
    Decider, Decision, Domain, MissingOption, Permission, PermissionRequest, Permissions,
};
pub use run::{
    AgentSessionId, BLOCK_CALLS, CancelHandle, Conversation, Error, FurtherPrompts, KnownHarness,
    Launch, Model, NotInserted, Opening, Protocol, Recorder, Settled, StopReason, UsageLimit,
    models,
};
pub use transcript::{Direction, TranscriptEntry, TranscriptLine, scrubbed_in};
pub use turn_end::{Answer, TurnEnd};
pub use usage::UsageUpdate;
