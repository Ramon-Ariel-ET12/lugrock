//! The agent runtime: the execution loop, its state, the event bus, queues,
//! interaction routing, compaction and the harness facade.
//!
//! [`harness::Harness`] is the runtime's public face: it builds the pieces,
//! exposes [`harness::HarnessBuilder`], starts the frontends and provides the
//! [`crate::api::FrontendApi`] surface. [`agent_loop::Agent`] is the executor an embedding
//! caller can use without the facade.

pub mod compaction;
pub mod context_dump;
pub mod harness;
pub mod interaction;
pub mod queue;
pub mod state;

#[path = "loop.rs"]
pub mod agent_loop;

pub use self::agent_loop::{Agent, RuntimeSettings};
pub use self::harness::{AgentHandle, Harness, HarnessBuilder};
pub use self::interaction::{InteractionHub, InteractionSupport};
pub use self::queue::PendingQueue;
pub use self::state::AgentState;
