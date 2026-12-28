use std::{io, sync::Arc};

use crate::{CallbackHandler, LocalTree};

/// The local side of one sync root.
pub trait LocalBackend: Send + Sync {
    fn tree(&self) -> Arc<dyn LocalTree>;

    /// Start delivering events (and, for on-demand trees, hydration requests) to
    /// `handler` until the returned connection is dropped.
    ///
    /// `min_fetch` = minimum bytes fetched per hydration request (read-ahead).
    fn connect(
        &self,
        handler: Arc<dyn CallbackHandler>,
        min_fetch: u64,
    ) -> io::Result<Box<dyn Connection>>;
}

/// A live connection; dropping it stops the events.
pub trait Connection {
    /// Show the sync state in the system's file manager, where there is such a thing.
    fn set_status(&self, _status: ProviderState) {}
}

#[derive(Debug, Clone, Copy)]
pub enum ProviderState {
    Idle,
    Syncing,
    Populating,
    Offline,
    Error,
}
