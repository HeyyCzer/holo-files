//! What the sync engine needs from the local side, independent of the platform.
//!
//! - [`LocalTree`]: blocking filesystem operations on one sync root.
//! - [`LocalBackend`]: a root's tree plus its source of change events.
//!
//! There are two families of implementation, told apart by [`LocalTree::on_demand`]:
//!
//! | | on demand (`holo-cfapi`, Windows) | mirror (`holo-mirror`, macOS/Linux) |
//! |---|---|---|
//! | New cloud file | dehydrated placeholder | downloaded by a journal op |
//! | "partial" file | content is fetched when opened | download still queued |
//! | Events | exact renames and deletes | hints: "look at this path again" |

mod backend;
mod tree;
mod types;

pub use backend::{Connection, LocalBackend, ProviderState};
pub use tree::LocalTree;
pub use types::*;
