//! Sync roots with ordinary, fully downloaded files (macOS and Linux).
//!
//! Windows keeps the link between a file and its cloud item inside the placeholder. Here
//! it lives in the state store (`local_files`): the inode finds the item again wherever
//! the file was moved, and size + mtime tell whether it was edited since.
//!
//! The crate is empty on Windows, which uses `holo-cfapi`.

#![cfg(unix)]

mod backend;
mod control;
mod disk;
mod tree;
mod watch;

pub use backend::MirrorBackend;
pub use control::{CONTROL_DIR, forget_root, init_root};
pub use tree::MirrorTree;

#[cfg(test)]
mod tests;
