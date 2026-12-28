//! Networking for workforces: the sync protocol over any byte stream, and the iroh
//! transport that carries it.

mod admission;
pub mod frame;
mod git;
mod gossip;
mod join;
mod log;
mod node;
mod query;
mod sync;

pub use admission::{Refusal, admit};
pub use git::{
    GIT_ALPN, GitError, GitProcess, GitRequest, GitSource, initiate as git_initiate,
    read_git_request, respond as git_respond,
};
pub use gossip::{GOSSIP_ALPN, HeadsTopic, Heard, heads_digest, topic_id};
pub use join::JOIN_ALPN;
pub use log::{LogError, SyncLog};
pub use node::{Exchange, NetError, Network, Node, Route, SourceError, device_key, endpoint_id};
pub use query::{
    ChangesAnswer, ChangesRequest, DiffAnswer, DiffRequest, QUERY_ALPN, Query, QueryError,
    QueryRequest, QuerySource, SnapshotRequest, TRANSCRIPT_PART_LEN, TranscriptAnswer,
    TranscriptRequest, Uncommitted, Work, WorkAt, initiate as query_initiate,
    initiate_within as query_initiate_within, read_query, respond as query_respond,
    respond_within as query_respond_within,
};
pub use sync::{
    IDLE_TIMEOUT, SYNC_ALPN, SyncError, SyncReport, initiate, initiate_within, read_open, respond,
    respond_within,
};

pub use iroh::{EndpointAddr, Signature};
