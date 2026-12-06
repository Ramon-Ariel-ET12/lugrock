//! The wire between the runtime and an extension process.
//!
//! An extension is a program. It is started, it says what it is, it registers the
//! capabilities it provides, and then it answers calls. Everything it needs is on
//! its command line or on stdin, and everything it contributes goes back on
//! stdout as one JSON object per line — so an extension can be written in any
//! language, and no Rust layout, ABI or compiler version crosses the boundary.
//!
//! ```text
//! ext  → host  {"t":"hello","api":"1","extension":{…}}
//! host → ext   {"t":"welcome"}                    or {"t":"reject","reason":"…"}
//! ext  → host  {"t":"register","capabilities":[…]} then {"t":"ready"}
//! host → ext   {"t":"call","id":1,"request":{"op":"stream","params":{…}}}
//! ext  → host  {"t":"event","id":1,"event":{"type":"block_delta",…}}   (0..n)
//! ext  → host  {"t":"end","id":1}                 or {"t":"error","id":1,…}
//! ```
//!
//! **Contract version.** [`harness_api::API_VERSION`] is sent in the hello and
//! checked by the host; a mismatch is a rejection with both versions named. New
//! operations within a version are additive, so an older extension keeps working
//! against a newer runtime.
//!
//! **Stderr is not the protocol.** Logs go there and the host relays them; a
//! stray `println!` on stdout is a protocol error the host reports, rather than
//! a corrupted stream that fails later in a confusing place.
//!
//! This crate is the whole contract between the two sides: [`serve`] is what an
//! extension binary calls, and the host speaks the same frames.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod frame;
mod serve;

pub use frame::{
    AuthMethodDescriptor, Call, CallReply, CapabilityDescriptor, ExtensionIdentity, Frame,
    FrameError, ProviderState, Reject, Reply, Request, WireError, read_frame, write_frame,
};
pub use serve::{ServeError, serve, serve_on_api, serve_with_api};
