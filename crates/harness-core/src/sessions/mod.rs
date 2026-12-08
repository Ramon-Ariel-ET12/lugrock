//! Sessions: the isolated execution contexts the runtime switches between.
//!
//! A session owns its conversation, its compaction checkpoint, its persisted
//! transcript and metadata, and its private temporary workspace. Switching
//! sessions writes the one being left, claims the one being entered, and moves
//! the execution context to that session's own directory, so one session's tool
//! calls, scratch files or compaction never leak into another.
//!
//! [`store`] is the on-disk store (`session.json` + `meta.json` per session),
//! [`name`] is the naming tool and its prompt, and [`workspace`] is the private
//! scratch directory with its ownership lock.

pub mod name;
pub mod store;
pub mod workspace;

pub use self::name::{SESSION_NAME_TOOL_NAME, SessionNameTool, SessionNamer};
pub use self::store::{
    SESSION_FILE, SessionFile, SessionStore, claim, fresh_id, held_by_another, is_active, release,
};
pub use self::workspace::{SessionError, SessionWorkspace};
