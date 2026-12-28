//! Provider-agnostic sync engine.
//!
//! ```text
//!            ┌────────────── remote poller ──────────────┐
//! provider ──┤ changes() → plan (pure) → apply to LocalTree├── state (SQLite)
//!            └───────────────────────────────────────────┘
//!  watcher / callbacks ───► LocalEvent ─► debounce/classify ─► op journal ─► executor ─► provider
//!  on-demand reads ────────► hydrate (ranged download) ─► placeholder
//! ```
//!
//! The engine only talks to the filesystem through [`holo_local::LocalTree`], so all logic
//! can be tested with an in-memory tree and a fake provider. In a mirror (macOS/Linux)
//! there are no callbacks to hydrate from: content is downloaded by journal ops, and
//! renames and deletes are inferred from the watcher's hints (see [`local`]).

pub mod adaptive;
pub mod config;
pub mod context;
pub mod decide;
pub mod download;
pub mod hydrate;
pub mod local;
pub mod ops;
pub mod plan;
pub mod preview;
pub mod remote;
pub mod runtime;

pub use config::EngineConfig;
pub use context::RootContext;
pub use runtime::RootHandle;

#[cfg(test)]
mod tests;
