//! Wiring: build a root's context, connect its local backend, spawn its tasks.

use std::{
    path::PathBuf,
    sync::{Arc, RwLock, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use holo_core::{CloudProvider, ignore_rules::IgnoreRules};
use holo_local::{CallbackHandler, Connection, LocalBackend, LocalEvent, ProviderState};
use holo_state::{RootRecord, StateStore};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
};

use crate::{
    EngineConfig,
    context::{RootContext, Suppressor},
    local, ops, remote,
};

/// How often a paused root checks whether it was resumed.
const PAUSE_CHECK: Duration = Duration::from_secs(2);
/// How often to look whether an unmounted drive is back.
const RECONNECT: Duration = Duration::from_secs(30);
/// How soon to connect again if that worked but the watcher stops once more: likely for
/// a reason that stays, like the system's limit of watched folders.
const RECONNECT_LATER: Duration = Duration::from_secs(15 * 60);

pub struct RootHandle {
    pub ctx: Arc<RootContext>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    backend: Arc<dyn LocalBackend>,
    handler: Arc<dyn CallbackHandler>,
    /// `None` while the backend can't be reached (drive not mounted).
    connection: Option<Box<dyn Connection>>,
    /// When to try again if `ctx.unwatched`.
    reconnect_at: Instant,
}

pub async fn start_root(
    root: RootRecord,
    provider: Arc<dyn CloudProvider>,
    state: Arc<StateStore>,
    backend: Arc<dyn LocalBackend>,
    cfg: EngineConfig,
    // Machine load source for adaptive concurrency.
    load: Option<Arc<dyn crate::adaptive::LoadProbe>>,
) -> anyhow::Result<RootHandle> {
    let local_root = PathBuf::from(&root.local_path);
    let ignore = IgnoreRules::load(&local_root, cfg.use_default_ignores, &cfg.ignore)
        .map_err(|e| anyhow::anyhow!("invalid ignore rules: {e}"))?;
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(RootContext {
        root,
        local_root,
        provider,
        state,
        tree: backend.tree(),
        ignore: RwLock::new(Arc::new(ignore)),
        cfg,
        suppress: Suppressor::default(),
        wake_remote: Notify::new(),
        wake_ops: Notify::new(),
        events: events_tx,
        pull_failures: Default::default(),
        dir_lock: Default::default(),
        tree_lock: Default::default(),
        unwatched: Default::default(),
        stopping: Default::default(),
        name_conflicts: Default::default(),
        uploading: Default::default(),
        load,
    });

    let handler: Arc<dyn CallbackHandler> = Arc::new(crate::hydrate::Handler::new(
        ctx.clone(),
        tokio::runtime::Handle::current(),
    ));
    let connection = backend
        .connect(handler.clone(), ctx.cfg.min_fetch)
        .with_context(|| format!("connecting sync root {}", ctx.local_root.display()))?;
    connection.set_status(ProviderState::Populating);

    // Nested `.holoignore` files (after connecting: reading one may hydrate it).
    {
        let ctx = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || ctx.load_known_ignore_files()).await;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = watch::channel(false);

    let poller = {
        let ctx = ctx.clone();
        let mut shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                if ctx.paused() {
                    tokio::select! {
                        _ = tokio::time::sleep(PAUSE_CHECK) => continue,
                        _ = shutdown.changed() => return,
                    }
                }
                // A full listing can take minutes; don't make shutdown wait for it
                // (the cursor is only saved after a complete pull).
                let pulled = tokio::select! {
                    r = remote::pull(&ctx) => r,
                    _ = shutdown.changed() => return,
                };
                match pulled {
                    Ok(0) => tracing::debug!(root = ctx.id(), "no remote changes"),
                    Ok(n) => tracing::info!(root = ctx.id(), changes = n, "remote changes"),
                    Err(e) => {
                        tracing::warn!(root = ctx.id(), error = %format!("{e:#}"), "remote pull failed")
                    }
                }
                let _ = ready_tx.send(true);
                tokio::select! {
                    _ = tokio::time::sleep(ctx.cfg.poll_interval) => {}
                    _ = ctx.wake_remote.notified() => {}
                    _ = shutdown.changed() => return,
                }
            }
        })
    };
    let local = tokio::spawn(local::run(
        ctx.clone(),
        events_rx,
        ready_rx,
        shutdown_rx.clone(),
    ));
    let executor = tokio::spawn(ops::run(ctx.clone(), shutdown_rx));

    Ok(RootHandle {
        ctx,
        shutdown: shutdown_tx,
        tasks: vec![poller, local, executor],
        backend,
        handler,
        connection: Some(connection),
        reconnect_at: Instant::now(),
    })
}

impl RootHandle {
    /// Request a remote poll now.
    pub fn sync_now(&self) {
        self.ctx.wake_remote.notify_one();
        self.ctx.wake_ops.notify_one();
    }

    /// Restore a mirror's lost connection. Call regularly.
    pub fn keep_connected(&mut self) {
        let lost = self.ctx.unwatched.load(Ordering::Relaxed) && !self.ctx.tree.on_demand();
        if !lost || Instant::now() < self.reconnect_at {
            return;
        }
        self.connection = None;
        // First: connecting may already report that watching failed again.
        self.ctx.unwatched.store(false, Ordering::Relaxed);
        match self
            .backend
            .connect(self.handler.clone(), self.ctx.cfg.min_fetch)
        {
            Ok(c) => {
                self.connection = Some(c);
                self.reconnect_at = Instant::now() + RECONNECT_LATER;
                self.handler.notify(LocalEvent::Rescan);
            }
            Err(e) => {
                tracing::debug!(root = self.ctx.id(), error = %e, "not connected yet");
                self.ctx.unwatched.store(true, Ordering::Relaxed);
                self.reconnect_at = Instant::now() + RECONNECT;
            }
        }
    }

    /// Stop tasks, then disconnect (files and registration remain).
    pub async fn shutdown(self) {
        self.ctx.stopping.store(true, Ordering::Relaxed);
        let _ = self.shutdown.send(true);
        for t in self.tasks {
            let _ = t.await;
        }
    }
}
