//! `wf-core` is pure: no IO, no async, no clock or randomness except through parameters.

pub mod activity;
pub mod activity_index;
pub mod autonomy;
pub mod body;
pub mod brief;
pub mod claims;
pub mod commits;
pub mod continuation;
pub mod crdt;
pub mod dispatch;
pub mod encoding;
mod error_chain;
pub mod event;
mod fold;
pub mod fork;
pub mod graph;
pub mod history;
pub mod hlc;
pub mod hold;
pub mod id;
pub mod identity;
pub mod inbox;
pub mod invite;
pub mod item;
pub mod lifecycle;
pub mod name;
mod owners;
pub mod placement;
pub mod policy;
pub mod recovery;
pub mod refs;
pub mod remedy;
pub mod removal;
pub mod resign;
pub mod resolve;
pub mod review;
pub mod search;
pub mod session;
pub mod shown;
pub mod state;
pub mod stats;
pub mod supervision;
pub mod sync;
pub mod target;
pub mod told;
pub mod usage;
pub mod validate;

pub use error_chain::{error_chain, error_messages};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;
