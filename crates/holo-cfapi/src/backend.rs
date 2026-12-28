use std::{io, path::PathBuf, sync::Arc};

use holo_local::{CallbackHandler, Connection, LocalBackend, LocalTree};

use crate::{CfLocalTree, root};

/// A registered Cloud Filter sync root.
pub struct CfBackend {
    path: PathBuf,
}

impl CfBackend {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl LocalBackend for CfBackend {
    fn tree(&self) -> Arc<dyn LocalTree> {
        Arc::new(CfLocalTree)
    }

    fn connect(
        &self,
        handler: Arc<dyn CallbackHandler>,
        min_fetch: u64,
    ) -> io::Result<Box<dyn Connection>> {
        Ok(Box::new(root::connect(&self.path, handler, min_fetch)?))
    }
}
