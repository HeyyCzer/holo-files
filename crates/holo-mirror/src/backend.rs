use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use holo_core::RemoteItemId;
use holo_local::{CallbackHandler, Connection, LocalBackend, LocalTree};
use holo_state::StateStore;

use crate::{MirrorTree, control, watch};

/// A sync root of ordinary files. The folder must have been set up with
/// [`crate::init_root`].
pub struct MirrorBackend {
    root: PathBuf,
    tree: Arc<MirrorTree>,
    /// Leftovers of an earlier run are gone; what is there now are our own downloads.
    cleaned: AtomicBool,
}

impl MirrorBackend {
    pub fn new(
        root_path: impl Into<PathBuf>,
        root_id: impl Into<String>,
        remote_root_id: RemoteItemId,
        state: Arc<StateStore>,
    ) -> Self {
        let root = root_path.into();
        Self {
            tree: Arc::new(MirrorTree::new(
                root.clone(),
                root_id.into(),
                remote_root_id,
                state,
            )),
            root,
            cleaned: AtomicBool::new(false),
        }
    }
}

impl LocalBackend for MirrorBackend {
    /// Always the same tree: its operations exclude each other where they have to.
    fn tree(&self) -> Arc<dyn LocalTree> {
        self.tree.clone()
    }

    fn connect(
        &self,
        handler: Arc<dyn CallbackHandler>,
        _min_fetch: u64,
    ) -> io::Result<Box<dyn Connection>> {
        control::check(&self.root)?;
        if !self.cleaned.load(Ordering::Relaxed) {
            control::clean_tmp(&self.root)?;
            self.cleaned.store(true, Ordering::Relaxed);
        }
        Ok(Box::new(watch::start(
            &self.root,
            handler,
            watch::ROOT_CHECK_INTERVAL,
        )?))
    }
}
