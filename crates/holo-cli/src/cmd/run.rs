use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use holo_core::CloudProvider;
use holo_engine::runtime::RootHandle;
use holo_state::RootRecord;

use super::Ctx;
use crate::{config::Config, lock, platform, providers};

/// How often the daemon re-reads the root list, so `add-root` / `remove-root`
/// take effect without restarting it.
pub const RELOAD_INTERVAL: Duration = Duration::from_secs(2);
/// Back-off before retrying a root that failed to start.
const RETRY_FAILED: Duration = Duration::from_secs(60);

/// Only one daemon runs per user.
fn single_instance(ctx: &Ctx) -> anyhow::Result<std::fs::File> {
    lock::acquire(&ctx.paths.lock()).context("another `holo run` is already running")
}

/// The lock, first stopping the running daemon if `holo service start --replace` asked
/// for it. This process was started by the same task as that daemon, so it can reach a
/// stop event that is closed to the user's own session.
async fn acquire(ctx: &Ctx) -> anyhow::Result<std::fs::File> {
    let takeover = ctx.paths.takeover();
    let mut lock = single_instance(ctx);
    if lock.is_err() && takeover.exists() {
        let signal = super::service::signal_stop(ctx)?;
        tracing::info!(?signal, "replacing the running daemon");
        let deadline = Instant::now() + super::service::STOP_TIMEOUT;
        while lock.is_err() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            lock = single_instance(ctx);
        }
        if lock.is_err() {
            tracing::error!("the running daemon didn't stop; not replaced");
        }
    }
    let lock = lock?;
    if takeover.exists() {
        std::fs::remove_file(&takeover).context("removing the takeover request")?;
    }
    Ok(lock)
}

/// Accounts of a service configured after this process started must work too. The other
/// settings stay what the engine was started with.
fn provider_config(ctx: &Ctx) -> anyhow::Result<Config> {
    let now = Config::load(&ctx.paths)?;
    Ok(Config {
        onedrive: now.onedrive,
        gdrive: now.gdrive,
        ..ctx.cfg.clone()
    })
}

struct Daemon<'a> {
    ctx: &'a Ctx,
    engine_cfg: holo_engine::EngineConfig,
    load: Option<Arc<dyn holo_engine::adaptive::LoadProbe>>,
    providers: HashMap<String, Arc<dyn CloudProvider>>,
    running: HashMap<String, RootHandle>,
    failed: HashMap<String, Instant>,
}

impl Daemon<'_> {
    /// Keep the roots running; returns only if that can't even begin. Safe to drop at any
    /// point: what was started by then is in `running`.
    async fn serve(&mut self) -> anyhow::Result<()> {
        self.reconcile().await?;
        if self.running.is_empty() {
            tracing::warn!("no sync root running yet; waiting for `holo add-root`");
        }
        // Windows, no SESSIONNAME: started by the --always task, outside any logon session.
        let session = std::env::var("SESSIONNAME").ok();
        tracing::info!(
            roots = self.running.len(),
            session,
            "holo is running; press Ctrl+C to stop"
        );
        let mut tick = tokio::time::interval(RELOAD_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.running
                .values_mut()
                .for_each(RootHandle::keep_connected);
            if let Err(e) = self.reconcile().await {
                tracing::warn!(error = %format!("{e:#}"), "reloading sync roots failed");
            }
        }
    }

    /// Start enabled roots that aren't running; stop the ones removed or disabled.
    async fn reconcile(&mut self) -> anyhow::Result<()> {
        let wanted: HashMap<String, RootRecord> = self
            .ctx
            .state
            .roots()?
            .into_iter()
            .filter(|r| r.enabled)
            .map(|r| (r.id.clone(), r))
            .collect();

        let gone: Vec<String> = self
            .running
            .keys()
            .filter(|id| !wanted.contains_key(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some(h) = self.running.remove(&id) {
                tracing::info!(root = %h.ctx.root.local_path, "root removed or disabled; stopping");
                h.shutdown().await;
            }
        }
        self.failed.retain(|id, _| wanted.contains_key(id));

        for (id, root) in wanted {
            if self.running.contains_key(&id) {
                continue;
            }
            if self
                .failed
                .get(&id)
                .is_some_and(|t| t.elapsed() < RETRY_FAILED)
            {
                continue;
            }
            let path = root.local_path.clone();
            tracing::info!(root = %path, id = %id, remote = %root.remote_path, "starting root");
            match self.start(root).await {
                Ok(h) => {
                    tracing::info!(root = %path, "syncing");
                    self.failed.remove(&id);
                    self.running.insert(id, h);
                }
                Err(e) => {
                    tracing::error!(root = %path, error = %format!("{e:#}"), "failed to start root");
                    self.failed.insert(id, Instant::now());
                }
            }
        }
        Ok(())
    }

    async fn start(&mut self, root: RootRecord) -> anyhow::Result<RootHandle> {
        let provider = match self.providers.get(&root.account_id) {
            Some(p) => p.clone(),
            None => {
                let account = self.ctx.account(Some(&root.account_id))?;
                let cfg = provider_config(self.ctx)?;
                let p = providers::for_account(&cfg, &self.ctx.paths, &account).await?;
                self.providers.insert(root.account_id.clone(), p.clone());
                p
            }
        };
        let backend = platform::backend(self.ctx, &root);
        holo_engine::runtime::start_root(
            root,
            provider,
            self.ctx.state.clone(),
            backend,
            self.engine_cfg.clone(),
            self.load.clone(),
        )
        .await
    }
}

/// Until told to stop. `lock` keeps other daemons out: release it only once the runtime
/// has shut down, since work on blocking threads outlives this function.
pub async fn run(ctx: &Ctx, lock: &mut Option<std::fs::File>) -> anyhow::Result<()> {
    *lock = Some(acquire(ctx).await?);
    let mut d = Daemon {
        ctx,
        engine_cfg: ctx.cfg.engine(&ctx.paths),
        load: crate::load::probe(),
        providers: HashMap::new(),
        running: HashMap::new(),
        failed: HashMap::new(),
    };
    let stop = super::service::StopEvent::create();
    // Starting roots can take minutes without a network: a stop doesn't wait for that.
    let result = tokio::select! {
        r = tokio::signal::ctrl_c() => r.map_err(Into::into),
        () = stop.requested() => { tracing::info!("asked to stop"); Ok(()) }
        r = d.serve() => r,
    };
    tracing::info!("stopping…");
    for (_, h) in d.running.drain() {
        h.shutdown().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;

    #[test]
    fn credentials_added_later_are_seen() {
        let dir = tempfile::tempdir().unwrap();
        let paths = || Paths {
            config_file: dir.path().join("config.toml"),
            data: dir.path().join("data"),
        };
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let ctx = Ctx::new(Config::load(&paths()).unwrap(), paths()).unwrap();
        assert!(provider_config(&ctx).unwrap().gdrive.client_id.is_empty());

        let mut edited = ctx.cfg.clone();
        edited.gdrive.client_id = "id".into();
        edited.sync.concurrency_max = 3;
        edited.save(&ctx.paths).unwrap();
        let cfg = provider_config(&ctx).unwrap();
        assert_eq!(cfg.gdrive.client_id, "id");
        assert_eq!(cfg.sync, ctx.cfg.sync);
    }
}
