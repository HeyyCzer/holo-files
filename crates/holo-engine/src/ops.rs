//! Local → remote operation journal. Ops are persisted before execution, re-check the
//! current local state when they run (so they are idempotent), and survive crashes.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use chrono::Utc;
use holo_core::{
    ProviderError, RelPath, RemoteItem, RemoteItemId, UploadRequest, UploadTarget,
    ignore_rules::IGNORE_FILE,
};
use holo_local::LocalEvent;
use holo_state::{ItemRecord, OpRecord, OpState, StateStore};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch, task::JoinSet};

use crate::{
    adaptive::Controller,
    context::{RootContext, is_ignore_file},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalOp {
    Upload {
        path: RelPath,
    },
    CreateFolder {
        path: RelPath,
    },
    /// Fetch a file's cloud version (mirrors only). The item's current path is what
    /// counts; `path` is where it was when queued.
    Download {
        id: RemoteItemId,
        path: RelPath,
    },
    Move {
        id: RemoteItemId,
        to: RelPath,
    },
    Delete {
        id: RemoteItemId,
        path: RelPath,
    },
}

impl LocalOp {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Upload { .. } => "upload",
            Self::CreateFolder { .. } => "create_folder",
            Self::Download { .. } => "download",
            Self::Move { .. } => "move",
            Self::Delete { .. } => "delete",
        }
    }
}

/// Run later without counting as a failure (file busy, remote not caught up, …).
#[derive(Debug, thiserror::Error)]
#[error("deferred: {reason}")]
pub struct Defer {
    pub reason: String,
    pub delay: Duration,
}

pub(crate) fn defer(reason: impl Into<String>, delay: Duration) -> anyhow::Error {
    Defer {
        reason: reason.into(),
        delay,
    }
    .into()
}

pub fn enqueue(ctx: &RootContext, op: &LocalOp) -> anyhow::Result<i64> {
    let id = ctx
        .state
        .enqueue_op(ctx.id(), op.kind(), &serde_json::to_string(op)?)?;
    ctx.wake_ops.notify_one();
    Ok(id)
}

/// Enqueue but block until the user confirms (`holo ops release`).
pub fn enqueue_held(ctx: &RootContext, op: &LocalOp, reason: &str) -> anyhow::Result<i64> {
    Ok(ctx
        .state
        .enqueue_held_op(ctx.id(), op.kind(), &serde_json::to_string(op)?, reason)?)
}

/// Enqueue the move of an item that was found at `to`, unless the cloud already refused
/// that for good (`false`): then trying again is up to the user.
pub(crate) fn enqueue_found_move(
    ctx: &RootContext,
    id: &RemoteItemId,
    to: &RelPath,
) -> anyhow::Result<bool> {
    let op = LocalOp::Move {
        id: id.clone(),
        to: to.clone(),
    };
    let payload = serde_json::to_string(&op)?;
    let refused = ctx.state.ops_in(ctx.id(), op.kind(), OpState::Failed)?;
    if refused.iter().any(|r| r.payload == payload) {
        return Ok(false);
    }
    enqueue(ctx, &op)?;
    Ok(true)
}

/// Deletions waiting for the user's confirmation.
pub(crate) struct Held(HashSet<RemoteItemId>);

pub(crate) fn held_deletes(ctx: &RootContext) -> anyhow::Result<Held> {
    let ops = ctx.state.ops_in(ctx.id(), "delete", OpState::Held)?;
    let id = |rec: &OpRecord| match serde_json::from_str(&rec.payload) {
        Ok(LocalOp::Delete { id, .. }) => Some(id),
        _ => None,
    };
    Ok(Held(ops.iter().filter_map(id).collect()))
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the item or a folder it is in is among them.
    pub fn covers(&self, ctx: &RootContext, item: &ItemRecord) -> anyhow::Result<bool> {
        let mut path = Some(item.rel_path.clone());
        while let Some(p) = path.filter(|p| !p.is_root()) {
            if let Some(i) = ctx.state.item_by_path(ctx.id(), &p)?
                && self.0.contains(&i.remote_id)
            {
                return Ok(true);
            }
            path = p.parent();
        }
        Ok(self.0.contains(&item.remote_id))
    }

    /// Whether something below `folder` is among them.
    pub fn any_in(&self, ctx: &RootContext, folder: &RelPath) -> anyhow::Result<bool> {
        let items = ctx.state.subtree(ctx.id(), folder)?;
        Ok(items.iter().any(|i| self.0.contains(&i.remote_id)))
    }
}

/// How often to wait for the poller to bring the item whose name an upload or move wants.
const NAME_RETRIES: u32 = 8;

/// Something in the cloud that we don't know has the name of `path`. Normally the poller
/// is about to bring it. If not, it was skipped at some point (ignored then, or failed to
/// apply), which only a full listing makes up for.
fn name_taken(ctx: &RootContext, path: &RelPath) -> anyhow::Error {
    ctx.wake_remote.notify_one();
    let times = {
        let mut all = ctx.name_conflicts.lock().unwrap_or_else(|p| p.into_inner());
        let n = all.entry(path.key()).or_default();
        *n += 1;
        *n
    };
    if times == 3
        && let Err(e) = crate::remote::Relist::now(ctx)
    {
        return e;
    }
    if times > NAME_RETRIES {
        return anyhow::anyhow!(
            "the cloud has something else with this name, which can't be synced here"
        );
    }
    defer(
        "name exists remotely; waiting for remote sync",
        Duration::from_secs(15),
    )
}

/// How long to wait before looking again at a file another process is writing.
const IN_USE_RETRY: Duration = Duration::from_secs(60);
const RULES_RETRY: Duration = Duration::from_secs(10);

fn backoff(attempts: u32) -> Duration {
    Duration::from_secs((5u64 << attempts.min(7)).min(600))
}

/// What the executor is doing right now; published to the state store (kv
/// `progress/<root id>`) so `holo status --stream` / `holo ops --stream` can show it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecProgress {
    /// Ops finished (completed or given up) since the daemon started.
    pub done: u64,
    pub failed: u64,
    pub running: Vec<RunningOp>,
    /// Ops allowed to run at once right now, its upper bound, and why.
    #[serde(default)]
    pub workers: usize,
    #[serde(default)]
    pub max_workers: usize,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    pub workers_reason: String,
    /// Sync paused by the user: running ops finish, no new ones start.
    #[serde(default)]
    pub paused: bool,
    /// Unix ms of the last update.
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningOp {
    pub id: i64,
    pub kind: String,
    pub path: String,
    pub started_ms: i64,
}

pub fn progress_key(root_id: &str) -> String {
    format!("progress/{root_id}")
}

/// Moves and deletes rewrite paths other ops depend on, so they run alone and in
/// journal order. Everything else runs in parallel, never two ops on the same path.
fn exclusive(op: &LocalOp) -> bool {
    matches!(op, LocalOp::Move { .. } | LocalOp::Delete { .. })
}

fn op_path(op: &LocalOp) -> &RelPath {
    match op {
        LocalOp::Upload { path }
        | LocalOp::CreateFolder { path }
        | LocalOp::Download { path, .. } => path,
        LocalOp::Move { to, .. } => to,
        LocalOp::Delete { path, .. } => path,
    }
}

type Finished = (OpRecord, LocalOp, anyhow::Result<()>);

/// How often adaptive concurrency is re-evaluated.
const ADAPT_EVERY: Duration = Duration::from_secs(2);

/// Executor loop for one root; how many ops run at once comes from `cfg.concurrency`.
pub async fn run(ctx: Arc<RootContext>, mut shutdown: watch::Receiver<bool>) {
    let mut control = Controller::new(ctx.cfg.concurrency);
    let mut adapt = tokio::time::interval(ADAPT_EVERY);
    adapt.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tasks: JoinSet<Finished> = JoinSet::new();
    let mut running: HashMap<i64, (RelPath, RunningOp)> = HashMap::new();
    let mut barrier = false;
    let mut progress = ExecProgress {
        max_workers: ctx.cfg.concurrency.max(),
        auto: control.is_auto(),
        ..Default::default()
    };
    let publish = |p: &mut ExecProgress, running: &HashMap<i64, (RelPath, RunningOp)>| {
        p.running = running.values().map(|(_, r)| r.clone()).collect();
        p.running.sort_by_key(|r| r.id);
        p.updated_ms = Utc::now().timestamp_millis();
        if let Ok(json) = serde_json::to_string(p) {
            let _ = ctx.state.kv_set(&progress_key(ctx.id()), &json);
        }
    };
    let adjust = |control: &mut Controller, progress: &mut ExecProgress| {
        if control.is_auto() {
            let backlog = ctx
                .state
                .op_counts(ctx.id())
                .map(|c| c.pending)
                .unwrap_or(0);
            let load = ctx.load.as_ref().and_then(|p| p.sample());
            let before = control.workers();
            let now = control.update(
                std::time::Instant::now(),
                backlog,
                ctx.provider.throttle_count(),
                load,
            );
            if now != before {
                tracing::debug!(workers = now, reason = control.reason(), "concurrency");
            }
        }
        progress.workers = control.workers();
        progress.workers_reason = control.reason().to_string();
    };
    adjust(&mut control, &mut progress);
    publish(&mut progress, &running);

    loop {
        if *shutdown.borrow() {
            break;
        }
        let workers = control.workers();
        let paused = ctx.paused();
        progress.paused = paused;
        // Fill free slots, oldest ops first.
        if !paused && !barrier && tasks.len() < workers {
            let started = tasks.len();
            match ctx.state.due_ops(ctx.id(), workers * 4 + running.len()) {
                Ok(recs) => {
                    for rec in recs {
                        if tasks.len() >= workers {
                            break;
                        }
                        if running.contains_key(&rec.id) {
                            continue;
                        }
                        let op: LocalOp = match serde_json::from_str(&rec.payload) {
                            Ok(op) => op,
                            Err(e) => {
                                let _ = ctx.state.set_op_state(
                                    rec.id,
                                    OpState::Failed,
                                    Some(&format!("bad payload: {e}")),
                                );
                                continue;
                            }
                        };
                        let path = op_path(&op).clone();
                        if exclusive(&op) {
                            if !tasks.is_empty() {
                                break; // let earlier ops finish first
                            }
                            barrier = true;
                        } else if running.values().any(|(p, _)| *p == path) {
                            continue;
                        }
                        running.insert(
                            rec.id,
                            (
                                path.clone(),
                                RunningOp {
                                    id: rec.id,
                                    kind: op.kind().to_string(),
                                    path: path.as_str().to_string(),
                                    started_ms: Utc::now().timestamp_millis(),
                                },
                            ),
                        );
                        let c = ctx.clone();
                        tasks.spawn(async move {
                            let r = execute(&c, &op).await;
                            (rec, op, r)
                        });
                        if barrier {
                            break;
                        }
                    }
                }
                Err(e) => tracing::error!(error = %e, "failed to read op journal"),
            }
            if tasks.len() != started {
                publish(&mut progress, &running);
            }
        }

        if tasks.is_empty() {
            let wait = ctx
                .state
                .next_op_due(ctx.id())
                .ok()
                .flatten()
                .and_then(|due| (due - Utc::now()).to_std().ok())
                .unwrap_or(Duration::from_secs(30))
                .min(Duration::from_secs(30));
            let wait = if paused { ADAPT_EVERY } else { wait };
            tokio::select! {
                _ = ctx.wake_ops.notified() => {}
                _ = tokio::time::sleep(wait) => {}
                _ = adapt.tick() => {
                    adjust(&mut control, &mut progress);
                    publish(&mut progress, &running);
                }
                _ = shutdown.changed() => break,
            }
            continue;
        }

        tokio::select! {
            joined = tasks.join_next() => {
                let Some(joined) = joined else { continue };
                match joined {
                    Ok((rec, op, result)) => {
                        running.remove(&rec.id);
                        if exclusive(&op) {
                            barrier = false;
                        }
                        match finish(&ctx, &rec, &op, result) {
                            Some(true) => progress.done += 1,
                            Some(false) => { progress.done += 1; progress.failed += 1; }
                            None => {}
                        }
                    }
                    Err(e) => {
                        // A panicking op: forget what was running; the journal row stays
                        // pending and is picked up again.
                        tracing::error!(error = %e, "op task panicked");
                        running.clear();
                        barrier = false;
                    }
                }
                publish(&mut progress, &running);
            }
            _ = ctx.wake_ops.notified() => {}
            _ = adapt.tick() => {
                adjust(&mut control, &mut progress);
                publish(&mut progress, &running);
            }
            _ = shutdown.changed() => break,
        }
    }
    // Ops are idempotent and still journaled: dropping in-flight ones is safe.
    tasks.shutdown().await;
    running.clear();
    publish(&mut progress, &running);
}

/// Whether trying again would fail the same way.
fn is_hopeless(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref(),
        Some(ProviderError::InvalidName(_) | ProviderError::Forbidden(_))
    )
}

/// Whether every op would fail now, whatever it does: offline, throttled, signed out.
/// That can last for days and says nothing against the op.
fn is_outage(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref(),
        Some(
            ProviderError::Network(_)
                | ProviderError::Throttled { .. }
                | ProviderError::Unauthorized(_)
        )
    )
}

/// Record an op's outcome. `Some(true)` done, `Some(false)` failed for good, `None` retried later.
pub(crate) fn finish(
    ctx: &RootContext,
    rec: &OpRecord,
    op: &LocalOp,
    result: anyhow::Result<()>,
) -> Option<bool> {
    let mut failed_with = None;
    let (outcome, status) = match result {
        Ok(()) => {
            let mut conflicts = ctx.name_conflicts.lock().unwrap_or_else(|p| p.into_inner());
            conflicts.remove(&op_path(op).key());
            drop(conflicts);
            tracing::trace!(?op, "op done");
            (ctx.state.complete_op(rec.id), Some(true))
        }
        Err(e) => match e.downcast_ref::<Defer>() {
            Some(d) => {
                tracing::debug!(op = ?op, reason = %d.reason, "op deferred");
                (
                    ctx.state.defer_op(rec.id, &d.reason, Utc::now() + d.delay),
                    None,
                )
            }
            None if is_hopeless(&e)
                || (rec.attempts + 1 >= ctx.cfg.max_op_attempts && !is_outage(&e)) =>
            {
                let msg = format!("{e:#}");
                tracing::error!(op = ?op, error = %msg, "op failed permanently");
                let r = ctx.state.set_op_state(rec.id, OpState::Failed, Some(&msg));
                failed_with = Some(msg);
                (r, Some(false))
            }
            None => {
                let delay = backoff(rec.attempts);
                tracing::warn!(op = ?op, error = %format!("{e:#}"), retry_in = ?delay, "op failed");
                (
                    ctx.state
                        .retry_op(rec.id, &format!("{e:#}"), Utc::now() + delay),
                    None,
                )
            }
        },
    };
    if let Err(e) = outcome {
        tracing::error!(error = %e, "failed to update op journal");
    }
    if status.is_some() {
        record(ctx, op, failed_with.as_deref());
    }
    status
}

/// Add a finished op to the activity list (`error`: it failed for good).
fn record(ctx: &RootContext, op: &LocalOp, error: Option<&str>) {
    use holo_state::{ActivityKind, NewActivity};
    let (kind, path) = match op {
        LocalOp::Upload { path } => (ActivityKind::Uploaded, path),
        LocalOp::CreateFolder { path } => (ActivityKind::FolderCreated, path),
        // Successes are recorded by the download itself, which may have had nothing to do.
        LocalOp::Download { .. } if error.is_none() => return,
        LocalOp::Download { path, .. } => (ActivityKind::Downloaded, path),
        LocalOp::Move { to, .. } => (ActivityKind::Moved, to),
        LocalOp::Delete { path, .. } => (ActivityKind::Deleted, path),
    };
    let bytes = matches!(op, LocalOp::Upload { .. })
        .then(|| std::fs::metadata(ctx.local(path)).ok().map(|m| m.len()))
        .flatten();
    let path = path.to_string();
    ctx.activity(NewActivity {
        kind,
        path: &path,
        detail: None,
        bytes,
        error,
    });
}

pub(crate) async fn blocking<T: Send + 'static>(
    ctx: &Arc<RootContext>,
    f: impl FnOnce(&RootContext) -> std::io::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let c = ctx.clone();
    Ok(tokio::task::spawn_blocking(move || f(&c)).await??)
}

/// Where the user moved `item`, if they did.
async fn moved_to(ctx: &Arc<RootContext>, item: &ItemRecord) -> anyhow::Result<Option<RelPath>> {
    let (c, id, path) = (ctx.clone(), item.remote_id.clone(), item.rel_path.clone());
    tokio::task::spawn_blocking(move || crate::local::whereabouts(&c, &id, &path)).await?
}

pub async fn execute(ctx: &Arc<RootContext>, op: &LocalOp) -> anyhow::Result<()> {
    // Ops are queued in the middle of applying a cloud change: they need its outcome.
    blocking(ctx, |c| {
        drop(c.lock_tree());
        Ok(())
    })
    .await?;
    match op {
        LocalOp::Upload { path } => {
            rules_known(ctx, path).await?;
            upload(ctx, path).await
        }
        LocalOp::CreateFolder { path } => {
            rules_known(ctx, path).await?;
            // Deleted or moved since (by the cloud, too): not at this path any more.
            let l = ctx.local(path);
            let st = blocking(ctx, move |c| c.tree.state(&l)).await?;
            if st.is_none_or(|st| !st.is_dir) {
                return Ok(());
            }
            let id = ensure_remote_dir(ctx, path).await?;
            let path = path.clone();
            blocking(ctx, move |c| link_folder(c, &path, &id)).await
        }
        LocalOp::Download { id, .. } => crate::download::run(ctx, id).await,
        LocalOp::Move { id, to } => move_item(ctx, id, to).await,
        LocalOp::Delete { id, path } => delete(ctx, id, path).await,
    }
}

/// Mirrors: nothing is uploaded while a `.holoignore` that may exclude it is still to be
/// downloaded.
async fn rules_known(ctx: &Arc<RootContext>, path: &RelPath) -> anyhow::Result<()> {
    if ctx.tree.on_demand() || is_ignore_file(path) {
        return Ok(());
    }
    let path = path.clone();
    let waiting = blocking(ctx, move |c| {
        for dir in std::iter::successors(path.parent(), RelPath::parent) {
            let st = c.tree.state(&c.local(&dir.join(IGNORE_FILE)))?;
            if st.is_some_and(|s| s.placeholder.is_some_and(|p| p.partial)) {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await?;
    if waiting {
        return Err(defer("waiting for ignore rules", RULES_RETRY));
    }
    Ok(())
}

/// Mirrors: a folder deleted and made anew is the same item, but doesn't say so yet.
fn link_folder(ctx: &RootContext, path: &RelPath, id: &RemoteItemId) -> std::io::Result<()> {
    if ctx.tree.on_demand() {
        return Ok(());
    }
    let _guard = ctx.lock_tree();
    let l = ctx.local(path);
    match ctx.tree.state(&l)? {
        Some(st) if st.is_dir && st.identity().is_none() => {
            ctx.tree.mark_synced(&l, id.as_str().as_bytes(), None)
        }
        _ => Ok(()),
    }
}

/// The item known at `path`. Item paths are case-insensitive, so where the disk isn't,
/// it may be another file's: `A.txt` must not be taken for a synced `a.txt`.
fn known_at(ctx: &RootContext, path: &RelPath) -> anyhow::Result<Option<ItemRecord>> {
    let Some(item) = ctx.state.item_by_path(ctx.id(), path)? else {
        return Ok(None);
    };
    if ctx.tree.case_sensitive()
        && item.rel_path != *path
        && ctx.tree.state(&ctx.local(&item.rel_path))?.is_some()
    {
        return Err(ProviderError::InvalidName(format!(
            "{path} differs only in upper/lower case from {}, which is already synced; rename one of them",
            item.rel_path
        ))
        .into());
    }
    Ok(Some(item))
}

/// Remote id of folder `rel`, creating it (and its parents) remotely if needed.
pub async fn ensure_remote_dir(
    ctx: &Arc<RootContext>,
    rel: &RelPath,
) -> anyhow::Result<RemoteItemId> {
    if rel.is_root() {
        return Ok(ctx.remote_root().clone());
    }
    if let Some(r) = known_at(ctx, rel)?
        && r.is_dir
        && (r.rel_path == *rel || !ctx.tree.case_sensitive())
    {
        make_way_for_new(ctx, &r).await?;
        return Ok(r.remote_id);
    }
    let _guard = ctx.dir_lock.lock().await;
    create_remote_dir(ctx, rel).await
}

/// Mirrors: a new folder where `known` is recorded is taken for that one, unless the user
/// just moved that away. Then the name has to be freed first (error: try again).
async fn make_way_for_new(ctx: &Arc<RootContext>, known: &ItemRecord) -> anyhow::Result<()> {
    if ctx.tree.on_demand() {
        return Ok(());
    }
    let l = ctx.local(&known.rel_path);
    let st = blocking(ctx, move |c| c.tree.state(&l)).await?;
    if st.is_some_and(|st| st.is_dir && st.identity().is_none())
        && let Some(place) = moved_to(ctx, known).await?
    {
        make_way(ctx, known, &place).await?;
        return Err(defer("its name was just freed", Duration::ZERO));
    }
    Ok(())
}

/// `ensure_remote_dir` body; caller holds `dir_lock` (re-checks the state under it).
async fn create_remote_dir(ctx: &Arc<RootContext>, rel: &RelPath) -> anyhow::Result<RemoteItemId> {
    if rel.is_root() {
        return Ok(ctx.remote_root().clone());
    }
    if let Some(r) = known_at(ctx, rel)?
        && r.is_dir
    {
        if r.rel_path == *rel || !ctx.tree.case_sensitive() {
            make_way_for_new(ctx, &r).await?;
            return Ok(r.remote_id);
        }
        // Made anew in another upper/lower case: that is a rename.
        let (path, id) = (rel.clone(), r.remote_id);
        blocking(ctx, move |c| link_folder(c, &path, &id)).await?;
    }
    let l = ctx.local(rel);
    let st = blocking(ctx, move |c| c.tree.state(&l)).await?;
    if let Some(id) = st.as_ref().and_then(crate::decide::identity)
        && ctx.state.item(ctx.id(), &id)?.is_some()
    {
        // A known folder that was moved here: creating it again would split it in two.
        if !enqueue_found_move(ctx, &id, rel)? {
            return Ok(id);
        }
        return Err(defer(
            "waiting for its folder's move",
            Duration::from_secs(5),
        ));
    }
    let parent = Box::pin(create_remote_dir(ctx, &rel.parent().unwrap_or_default())).await?;
    let item = match ctx.provider.create_folder(&parent, rel.name()).await {
        Ok(item) => item,
        Err(ProviderError::NameConflict) => {
            // Something that made way for it here, and may even be in it now?
            if let Some(occ) = ctx.state.item_by_path(ctx.id(), rel)?
                && let Some(place) = moved_to(ctx, &occ).await?
            {
                make_way(ctx, &occ, &place).await?;
                return Err(defer("its name was just freed", Duration::ZERO));
            }
            let existing = ctx.provider.child(&parent, rel.name()).await?;
            // Adopting it would hide what it contains if the change feed only reports
            // the folder itself, so let the poller bring it in.
            if !existing.is_dir() || !ctx.provider.capabilities().scoped_changes {
                return Err(name_taken(ctx, rel));
            }
            existing
        }
        Err(e) => return Err(e.into()),
    };
    let (c, rel) = (ctx.clone(), rel.clone());
    tokio::task::spawn_blocking(move || {
        let _guard = c.lock_tree();
        let mut item = item;
        let rel = match c.state.item(c.id(), &item.id)? {
            // The change feed was faster, and may already tell of a rename.
            Some(known) => {
                item.name = known.name;
                item.parent_id = known.parent_id;
                known.rel_path
            }
            None => path_now(&c, &rel, &parent)?,
        };
        let local = c.local(&rel);
        c.suppress.add(&rel);
        if c.tree.state(&local)?.is_some() {
            c.tree
                .mark_synced(&local, item.id.as_str().as_bytes(), None)?;
        } else {
            // Deleted meanwhile, which meant nothing before it was a known item.
            let _ = c.events.send(LocalEvent::Changed(vec![local]));
        }
        c.state
            .upsert_item(&ItemRecord::from_remote(c.id(), &item, rel))?;
        Ok(item.id)
    })
    .await?
}

/// Where what was at `path`, in the folder `parent`, is by now: a cloud change may have
/// moved the folder while we were talking to the provider. Hold the tree lock.
fn path_now(ctx: &RootContext, path: &RelPath, parent: &RemoteItemId) -> anyhow::Result<RelPath> {
    Ok(match ctx.state.item(ctx.id(), parent)? {
        Some(folder) => folder.rel_path.join(path.name()),
        None => path.clone(),
    })
}

/// Marks a name in a cloud folder as being uploaded to, until dropped.
struct Uploading<'a>(&'a RootContext, (RemoteItemId, String));

impl<'a> Uploading<'a> {
    fn start(ctx: &'a RootContext, parent: &RemoteItemId, name: &str) -> Option<Self> {
        let key = (parent.clone(), name.to_owned());
        let mut all = ctx.uploading.lock().unwrap_or_else(|p| p.into_inner());
        // Not `then_some`: a guard made for nothing locks this again when dropped.
        all.insert(key.clone()).then(|| Self(ctx, key))
    }
}

impl Drop for Uploading<'_> {
    fn drop(&mut self) {
        let mut all = self.0.uploading.lock().unwrap_or_else(|p| p.into_inner());
        all.remove(&self.1);
    }
}

async fn upload(ctx: &Arc<RootContext>, path: &RelPath) -> anyhow::Result<()> {
    let local = ctx.local(path);
    let l = local.clone();
    let Some(st) = blocking(ctx, move |c| c.tree.state(&l)).await? else {
        if ctx.tree.on_demand()
            && ctx.state.item_by_path(ctx.id(), path)?.is_some()
            && blocking(ctx, |c| c.tree.state(&c.local_root))
                .await?
                .is_some()
        {
            // Replaced by a new file, and then that was deleted: Windows only reports
            // what happens to files it knows as ours.
            let _ = ctx.events.send(LocalEvent::Deleted { path: local });
        }
        return Ok(());
    };
    if ctx.is_ignored(path, st.is_dir) {
        return Ok(());
    }
    if st.is_dir {
        return ensure_remote_dir(ctx, path).await.map(|_| ());
    }
    if !st.needs_upload() {
        return Ok(());
    }
    // Content not (fully) on disk can't have been edited locally (writes hydrate first):
    // only metadata changed (e.g. a local rename clears in-sync). Reading it would fail
    // anyway, since our connection blocks self-hydration (os error 395).
    if let Some(ph) = &st.placeholder
        && ph.outdated
    {
        // A newer cloud version is due here too: the download sorts out both.
        let known = match crate::decide::identity(&st) {
            Some(id) => ctx.state.item(ctx.id(), &id)?,
            None => known_at(ctx, path)?,
        };
        if let Some(item) = known {
            crate::download::fetch(ctx, &item.remote_id, &item.rel_path)?;
        }
        return Ok(());
    }
    if let Some(ph) = &st.placeholder
        && ph.partial
        && !ph.identity.is_empty()
    {
        let (l, id) = (local.clone(), ph.identity.clone());
        blocking(ctx, move |c| c.tree.mark_synced(&l, &id, None)).await?;
        return Ok(());
    }
    if crate::local::settling(ctx, &st) {
        return Err(defer("file still being written", ctx.cfg.settle_time));
    }
    // Checked locally before any hashing or network: logs and databases held open
    // for writing would otherwise be uploaded, change mid-upload, and loop forever.
    let l = local.clone();
    if blocking(ctx, move |c| c.tree.in_use(&l)).await? {
        return Err(defer("file open by another process", IN_USE_RETRY));
    }

    let parent_id = ensure_remote_dir(ctx, &path.parent().unwrap_or_default()).await?;
    // Two ops for one new file, from before and after its folder was renamed, would make
    // two items of it.
    let Some(_uploading) = Uploading::start(ctx, &parent_id, path.name()) else {
        return Err(defer("already being uploaded", Duration::from_secs(1)));
    };
    let by_identity = match st.identity().and_then(|b| std::str::from_utf8(b).ok()) {
        Some(id) => ctx.state.item(ctx.id(), &RemoteItemId::new(id))?,
        None => None,
    };
    let mut base = match by_identity {
        Some(b) => Some(b),
        None => known_at(ctx, path)?.filter(|b| !b.is_dir),
    };
    if let Some(b) = &base
        && b.rel_path != *path
        && b.rel_path.key() != path.key()
        && refused_moves(ctx)?.destination(&b.rel_path).as_ref() != Some(path)
        && enqueue_found_move(ctx, &b.remote_id, path)?
    {
        // Recording the item here would hide that the cloud has it elsewhere.
        return Err(defer("waiting for its move", Duration::from_secs(5)));
    }

    // Taken before the content is read, so an edit during any of this is noticed.
    let l = local.clone();
    let usn = blocking(ctx, move |c| c.tree.usn(&l)).await?;

    // Unchanged content (touch, save without edits, first sync over identical files).
    if let Some(b) = &base
        && let Some(h) = b.hash.clone()
    {
        let (l, id) = (local.clone(), b.remote_id.clone());
        let same = blocking(ctx, move |c| {
            let same = c.tree.hash(&l, h.algo)?.as_ref() == Some(&h);
            if same {
                c.tree.mark_synced(&l, id.as_str().as_bytes(), usn)?;
            }
            Ok(same)
        })
        .await?;
        if same {
            return follow_respelling(ctx, b, path);
        }
    }

    loop {
        let target = match &base {
            Some(b) => UploadTarget::Replace {
                id: &b.remote_id,
                if_match: b.etag.as_deref(),
            },
            None => UploadTarget::New {
                parent: &parent_id,
                name: path.name(),
            },
        };
        let req = UploadRequest {
            target,
            source: &local,
            size: st.size,
        };
        match ctx.provider.upload(req).await {
            Ok(item) => {
                let sent = Sent {
                    path: path.clone(),
                    parent: parent_id,
                    base,
                    item,
                    usn,
                };
                let c = ctx.clone();
                return tokio::task::spawn_blocking(move || record_upload(&c, sent)).await?;
            }
            Err(ProviderError::PreconditionFailed) => {
                // Changed remotely since our base: keep both versions.
                let (c, p) = (ctx.clone(), path.clone());
                let expected = base.as_ref().map(ItemRecord::to_remote);
                tokio::task::spawn_blocking(move || {
                    let _guard = c.lock_tree();
                    crate::remote::move_aside(&c, &p, expected.as_ref().map(|i| &i.id))?;
                    // Until the poller brings the new version, the empty spot must not
                    // look like the user deleted the file.
                    if let Some(item) = expected.filter(|_| !c.tree.on_demand()) {
                        let parent = c.local(&p.parent().unwrap_or_default());
                        c.tree.create_placeholder(
                            &parent,
                            p.name(),
                            &crate::remote::spec(&item),
                        )?;
                    }
                    anyhow::Ok(())
                })
                .await??;
                ctx.wake_remote.notify_one();
                return Ok(());
            }
            Err(ProviderError::NameConflict) => {
                return Err(name_taken(ctx, path));
            }
            Err(ProviderError::NotFound) if base.is_some() => {
                // Base was deleted remotely: upload as a new file instead.
                ctx.state
                    .delete_item(ctx.id(), &base.take().expect("checked").remote_id)?;
            }
            Err(ProviderError::Io(e))
                if e.raw_os_error() == Some(32) || e.raw_os_error() == Some(33) =>
            {
                return Err(defer("file open by another process", IN_USE_RETRY));
            }
            Err(e) => return Err(e).context("upload"),
        }
    }
}

/// A finished upload.
struct Sent {
    path: RelPath,
    parent: RemoteItemId,
    /// The version it replaced.
    base: Option<ItemRecord>,
    item: RemoteItem,
    /// Of the file that was sent.
    usn: Option<i64>,
}

/// Record that the cloud has what we sent, wherever the file and the item are by now
/// (blocking).
fn record_upload(ctx: &RootContext, sent: Sent) -> anyhow::Result<()> {
    let _guard = ctx.lock_tree();
    let Sent {
        path,
        parent,
        base,
        mut item,
        usn,
    } = sent;
    let id = item.id.clone();
    let mut newer = false;
    let recorded = match ctx.state.item(ctx.id(), &id)? {
        Some(known) => {
            // Did the change feed bring an edit while we were sending? Not our base any
            // more, nor what we sent: then it came after that.
            let now = known.to_remote();
            newer = now.content_differs(&item)
                && base.is_none_or(|b| b.to_remote().content_differs(&now));
            if newer {
                item = now;
            } else {
                // Renamed or moved in the cloud meanwhile? The change feed brings that,
                // unless it looks known already.
                item.name = known.name;
                item.parent_id = known.parent_id;
            }
            if known.rel_path.key() == path.key() && !ctx.tree.case_sensitive() {
                path.clone()
            } else {
                known.rel_path
            }
        }
        None => path_now(ctx, &path, &parent)?,
    };
    // Normally the same, unless the cloud moved it or refuses to.
    let here = match ctx.tree.state(&ctx.local(&path)) {
        Ok(Some(st))
            if !st.is_dir && crate::decide::identity(&st).is_none_or(|other| other == id) =>
        {
            path
        }
        _ => recorded.clone(),
    };
    ctx.suppress.add(&here);
    let local = ctx.local(&here);
    let marked = ctx.tree.mark_synced(&local, id.as_str().as_bytes(), usn);
    let record = ItemRecord::from_remote(ctx.id(), &item, recorded);
    ctx.state.upsert_item(&record)?;
    match marked {
        Ok(()) if newer => {
            let spec = crate::remote::spec(&item);
            if ctx.tree.update_placeholder(&local, &spec, true)? {
                crate::download::fetch(ctx, &id, &here)?;
            }
        }
        Ok(()) => {}
        Err(_) if matches!(ctx.tree.state(&local), Ok(None)) => {
            // Deleted or moved away, which meant nothing before it was a known item. The
            // new place is uploaded on its own.
            tracing::info!(path = %here, "file gone during upload");
            let path = here.clone();
            enqueue(ctx, &LocalOp::Delete { id, path })?;
        }
        Err(e) => {
            tracing::info!(path = %here, error = %e, "file changed during upload; uploading again");
            // So that it is known as this item if it is deleted or moved before that.
            let _ = ctx.tree.mark_edited(&local, id.as_str().as_bytes());
            enqueue(ctx, &LocalOp::Upload { path: here.clone() })?;
        }
    }
    tracing::info!(path = %here, size = item.size, "uploaded");
    follow_respelling(ctx, &record, &here)
}

/// After the content of `item`, now at `path`: a file made anew in another upper/lower
/// case, where that makes a different file, is renamed in the cloud as well.
fn follow_respelling(ctx: &RootContext, item: &ItemRecord, path: &RelPath) -> anyhow::Result<()> {
    if ctx.tree.case_sensitive() && item.rel_path != *path && item.rel_path.key() == path.key() {
        enqueue_found_move(ctx, &item.remote_id, path)?;
    }
    Ok(())
}

async fn move_item(ctx: &Arc<RootContext>, id: &RemoteItemId, to: &RelPath) -> anyhow::Result<()> {
    let Some(current) = ctx.state.item(ctx.id(), id)? else {
        // Deleted in the cloud meanwhile, with everything in it.
        return upload_anew(ctx, to).await;
    };
    if current.rel_path == *to {
        return Ok(());
    }
    if ctx.is_ignored(to, current.is_dir) {
        return delete(ctx, id, &current.rel_path).await;
    }
    // Where the item really is now decides what the rename event meant.
    let (src, dst) = (ctx.local(&current.rel_path), ctx.local(to));
    let ours = id.clone();
    let same_file = current.rel_path.key() == to.key();
    let (still_at_src, dst_state) = blocking(ctx, move |c| {
        let still_at_src = !same_file && crate::decide::holds(c.tree.as_ref(), &src, &ours)?;
        Ok((still_at_src, c.tree.state(&dst)?))
    })
    .await?;
    if dst_state.is_none() && !still_at_src && !ctx.tree.on_demand() {
        // Moved on or deleted since: that decides, not a stop along the way.
        let src = ctx.local(&current.rel_path);
        let _ = ctx.events.send(LocalEvent::Changed(vec![src]));
        return Ok(());
    }
    let at_dst = dst_state.and_then(|s| s.identity().map(<[u8]>::to_vec));
    if still_at_src {
        // A copy that kept the placeholder data (ReplaceFile's backup, e.g. ShareX
        // config backups), not a move: moving would leave two local files claiming one
        // remote item. The copy becomes a new item.
        if at_dst.as_deref() == Some(id.as_str().as_bytes()) {
            let l = ctx.local(to);
            blocking(ctx, move |c| c.tree.detach(&l)).await?;
        }
        tracing::info!(from = %current.rel_path, to = %to, "rename kept its source: uploading as a copy");
        if !ctx.tree.on_demand() {
            return upload_anew(ctx, to).await;
        }
        enqueue(ctx, &LocalOp::Upload { path: to.clone() })?;
        return Ok(());
    }
    if let Some(other) = &at_dst
        && other.as_slice() != id.as_str().as_bytes()
    {
        // Another synced item took the target (e.g. a folder re-created while this
        // move waited): the move is stale and our item is gone locally.
        return drop_stale(ctx, &current, to).await;
    }

    let parent = ensure_remote_dir(ctx, &to.parent().unwrap_or_default()).await?;
    // Only clear the target when the file there is ours: then whatever the remote has
    // at that name was overwritten locally.
    let mut cleared = at_dst.as_deref() != Some(id.as_str().as_bytes());
    // The name here can differ from the cloud's (one that isn't valid here, or taken by
    // a sibling): only a real rename may change the latter.
    let mut name = if to.name() == current.rel_path.name() {
        current.name.as_str()
    } else {
        to.name()
    };
    loop {
        match ctx.provider.move_item(id, &parent, name).await {
            Err(ProviderError::NameConflict) if name != to.name() => name = to.name(),
            Err(ProviderError::NameConflict) if !cleared => {
                cleared = true;
                let occupant = ctx.state.item_by_path(ctx.id(), to)?;
                let Some(occ) = occupant.filter(|o| o.remote_id != *id) else {
                    return Err(name_taken(ctx, to));
                };
                if let Some(place) = moved_to(ctx, &occ).await? {
                    // Moved as well, perhaps to where this one comes from.
                    make_way(ctx, &occ, &place).await?;
                } else if !occ.is_dir {
                    // Rename over an existing file (MoveFileEx replace): the overwritten
                    // item only disappears locally, so no delete was ever queued for it.
                    delete(ctx, &occ.remote_id, to).await?;
                } else {
                    return Err(name_taken(ctx, to));
                }
            }
            r => return finish_move(ctx, &current, to, r).await,
        }
    }
}

/// Take the name of `item` off it in the cloud, for another item. The user moved it to
/// `place`, but that name may in turn depend on this one's: two that swapped names would
/// wait for each other forever.
async fn make_way(
    ctx: &Arc<RootContext>,
    item: &ItemRecord,
    place: &RelPath,
) -> anyhow::Result<()> {
    let id = item.remote_id.clone();
    let to = place.clone();
    enqueue(ctx, &LocalOp::Move { id, to })?;
    let name = format!(
        "{} (moving {:06x})",
        item.name,
        Utc::now().timestamp_micros() & 0xff_ffff
    );
    let parent = item.parent_id.as_ref().unwrap_or(ctx.remote_root());
    // Recorded first: in the change feed it must not look like somebody else's rename.
    let record = |old: &ItemRecord, name: &str, rel_path: RelPath| -> anyhow::Result<()> {
        let _guard = ctx.lock_tree();
        if old.is_dir {
            ctx.state
                .rebase_subtree(ctx.id(), &old.rel_path, &rel_path)?;
        }
        Ok(ctx.state.upsert_item(&ItemRecord {
            name: name.to_owned(),
            rel_path,
            ..old.clone()
        })?)
    };
    let aside = item.rel_path.parent().unwrap_or_default().join(&name);
    record(item, &name, aside.clone())?;
    if let Err(e) = ctx.provider.move_item(&item.remote_id, parent, &name).await {
        let moved = ItemRecord {
            rel_path: aside,
            ..item.clone()
        };
        record(&moved, &item.name, item.rel_path.clone())?;
        return Err(e).context("move");
    }
    Ok(())
}

/// Send what is at `rel` to the cloud, which knows nothing of it (any more).
async fn upload_anew(ctx: &Arc<RootContext>, rel: &RelPath) -> anyhow::Result<()> {
    enqueue(ctx, &LocalOp::Upload { path: rel.clone() })?;
    let (c, rel) = (ctx.clone(), rel.clone());
    // For a folder, the op doesn't include the contents.
    Ok(tokio::task::spawn_blocking(move || crate::local::look_again(&c, &rel)).await?)
}

/// Delete the remote item of a stale move, unless any of it still lives locally under
/// the item that replaced it (moved children keep their identities).
async fn drop_stale(
    ctx: &Arc<RootContext>,
    current: &ItemRecord,
    to: &RelPath,
) -> anyhow::Result<()> {
    let ids: Vec<Vec<u8>> = ctx
        .state
        .subtree(ctx.id(), &current.rel_path)?
        .into_iter()
        .map(|r| r.remote_id.as_str().as_bytes().to_vec())
        .chain([current.remote_id.as_str().as_bytes().to_vec()])
        .collect();
    let dst = ctx.local(to);
    let referenced = blocking(ctx, move |c| {
        let mut found = HashSet::new();
        identities_under(c.tree.as_ref(), &dst, &mut found)?;
        Ok(ids.iter().any(|i| found.contains(i)))
    })
    .await?;
    if referenced {
        tracing::warn!(from = %current.rel_path, to = %to, "stale move: target already synced, old copy still referenced; leaving it");
        return Ok(());
    }
    if let Some(place) = moved_to(ctx, current).await? {
        // It just moved on.
        enqueue_found_move(ctx, &current.remote_id, &place)?;
        return Ok(());
    }
    tracing::info!(from = %current.rel_path, to = %to, "stale move: target already synced as another item; removing the old copy");
    delete(ctx, &current.remote_id, &current.rel_path).await
}

fn identities_under(
    tree: &dyn holo_local::LocalTree,
    p: &std::path::Path,
    out: &mut HashSet<Vec<u8>>,
) -> std::io::Result<()> {
    let Some(st) = tree.state(p)? else {
        return Ok(());
    };
    if let Some(i) = st.identity() {
        out.insert(i.to_vec());
    }
    if st.is_dir {
        for name in tree.read_dir(p)? {
            identities_under(tree, &p.join(name), out)?;
        }
    }
    Ok(())
}

fn record_move(
    ctx: &RootContext,
    from: &ItemRecord,
    to: &RelPath,
    mut item: RemoteItem,
) -> anyhow::Result<()> {
    {
        let _guard = ctx.lock_tree();
        let known = ctx.state.item(ctx.id(), &item.id)?;
        if known.is_none() && matches!(ctx.tree.state(&ctx.local(to)), Ok(None)) {
            // Forgotten meanwhile, as its old folder was deleted in the cloud, and then
            // deleted here too. Nobody would notice that any more.
            let (id, path) = (item.id.clone(), to.clone());
            enqueue(ctx, &LocalOp::Delete { id, path })?;
        }
        let known = known.as_ref().unwrap_or(from).to_remote();
        if from.is_dir {
            ctx.state.rebase_subtree(ctx.id(), &from.rel_path, to)?;
        }
        // Edited in the cloud meanwhile? The change feed brings that, unless it looks
        // known already.
        if known.content_differs(&item) {
            item = RemoteItem {
                name: item.name,
                parent_id: item.parent_id,
                ..known
            };
        }
        ctx.state
            .upsert_item(&ItemRecord::from_remote(ctx.id(), &item, to.clone()))?;
    }
    tracing::info!(from = %from.rel_path, to = %to, "moved");
    if !ctx.tree.on_demand() {
        crate::local::look_again(ctx, to);
    }
    Ok(())
}

async fn finish_move(
    ctx: &Arc<RootContext>,
    current: &ItemRecord,
    to: &RelPath,
    result: Result<holo_core::RemoteItem, ProviderError>,
) -> anyhow::Result<()> {
    match result {
        Ok(item) => {
            let (c, from, to) = (ctx.clone(), current.clone(), to.clone());
            tokio::task::spawn_blocking(move || record_move(&c, &from, &to, item)).await?
        }
        Err(ProviderError::NotFound) => {
            ctx.state.delete_subtree(ctx.id(), &current.rel_path)?;
            let dst = ctx.local(to);
            blocking(ctx, move |c| c.tree.detach(&dst)).await?;
            upload_anew(ctx, to).await
        }
        Err(ProviderError::NameConflict) => Err(name_taken(ctx, to)),
        Err(e) => Err(e).context("move"),
    }
}

/// Local moves the cloud doesn't know about, as (recorded path, path on disk).
#[derive(Default)]
pub(crate) struct Moves(Vec<(RelPath, RelPath)>);

impl Moves {
    /// Where something recorded at `path` is on disk, if a move covers it.
    pub fn destination(&self, path: &RelPath) -> Option<RelPath> {
        // Its own, or that of the nearest folder it is in.
        self.0
            .iter()
            .filter(|(recorded, _)| path.starts_with(recorded))
            .max_by_key(|(recorded, _)| recorded.depth())
            .and_then(|(recorded, now)| path.rebase(recorded, now))
    }

    fn add(&mut self, recorded: RelPath, to: RelPath) {
        self.0.retain(|(r, _)| *r != recorded);
        let from = self
            .destination(&recorded)
            .unwrap_or_else(|| recorded.clone());
        // What was moved into it before goes along, unless something else had taken its
        // place by then.
        if !self.0.iter().any(|(_, now)| *now == from) {
            for (_, now) in &mut self.0 {
                if let Some(p) = now.rebase(&from, &to) {
                    *now = p;
                }
            }
        }
        self.0.push((recorded, to));
    }
}

fn moves_in(ctx: &RootContext, states: &[OpState]) -> anyhow::Result<Moves> {
    let mut ops = Vec::new();
    for state in states {
        ops.extend(ctx.state.ops_in(ctx.id(), "move", *state)?);
    }
    ops.sort_by_key(|rec| rec.id);
    let mut moves = Moves::default();
    for rec in ops {
        if let Ok(LocalOp::Move { id, to }) = serde_json::from_str(&rec.payload)
            && let Some(item) = ctx.state.item(ctx.id(), &id)?
            && item.rel_path != to
        {
            moves.add(item.rel_path, to);
        }
    }
    Ok(moves)
}

pub(crate) fn pending_moves(ctx: &RootContext) -> anyhow::Result<Moves> {
    moves_in(ctx, &[OpState::Failed, OpState::Pending])
}

/// Moves the cloud refused for good, which the user has not undone.
pub(crate) fn refused_moves(ctx: &RootContext) -> anyhow::Result<Moves> {
    moves_in(ctx, &[OpState::Failed])
}

/// Undo held deletes: forget the items, so a full listing brings them back.
pub fn discard_held(state: &StateStore) -> anyhow::Result<usize> {
    for rec in state.ops(None)? {
        if rec.state == OpState::Held
            && let Ok(LocalOp::Delete { id, .. }) = serde_json::from_str(&rec.payload)
            && let Some(item) = state.item(&rec.root_id, &id)?
        {
            forget(state, &item)?;
            state.set_cursor(&rec.root_id, None)?;
        }
    }
    Ok(state.discard_held_ops(None)?)
}

/// Drop the item, with everything in it, from the records only.
fn forget(state: &StateStore, item: &ItemRecord) -> anyhow::Result<()> {
    if item.is_dir {
        state.delete_subtree(&item.root_id, &item.rel_path)?;
    }
    Ok(state.delete_item(&item.root_id, &item.remote_id)?)
}

/// The cloud's newer version of `item` is to come back, but the user moved another item
/// over it: neither would ever get the name.
fn clear_for_download(ctx: &RootContext, item: &ItemRecord) -> anyhow::Result<()> {
    let _guard = ctx.lock_tree();
    let st = ctx.tree.state(&ctx.local(&item.rel_path))?;
    let Some(other) = st.as_ref().and_then(crate::decide::identity) else {
        return Ok(());
    };
    if other != item.remote_id
        && let Some(other) = ctx.state.item(ctx.id(), &other)?
        && other.rel_path.key() != item.rel_path.key()
    {
        crate::remote::move_aside(ctx, &item.rel_path, Some(&item.remote_id))?;
    }
    Ok(())
}

async fn delete(ctx: &Arc<RootContext>, id: &RemoteItemId, path: &RelPath) -> anyhow::Result<()> {
    // Re-check: deletes can be undone, and the item may have moved since.
    let Some(current) = ctx.state.item(ctx.id(), id)? else {
        return Ok(());
    };
    let mut places = vec![ctx.local(path), ctx.local(&current.rel_path)];
    let was_moved = pending_moves(ctx)?.destination(&current.rel_path);
    places.extend(was_moved.as_ref().map(|p| ctx.local(p)));
    let wanted = id.as_str().as_bytes().to_vec();
    let is_file = !current.is_dir;
    let still_exists = blocking(ctx, move |c| {
        for p in &places {
            if let Some(st) = c.tree.state(p)? {
                match st.identity() {
                    Some(i) if i == wanted => return Ok(true),
                    // Deleted and written anew (how some apps save): the upload of the
                    // new content replaces the item's.
                    None if is_file && !st.is_dir => return Ok(true),
                    _ => {}
                }
            }
        }
        Ok(false)
    })
    .await?;
    if still_exists {
        return Ok(());
    }
    // Moved once, and then on to somewhere we haven't heard of yet?
    if was_moved.is_some()
        && let Some(to) = moved_to(ctx, &current).await?
    {
        enqueue_found_move(ctx, id, &to)?;
        return Ok(());
    }
    let item = current.clone();
    if blocking(ctx, move |c| crate::local::respelled(c, &item)).await? {
        let _ = ctx
            .events
            .send(LocalEvent::Changed(vec![ctx.local(&current.rel_path)]));
        return Ok(());
    }
    if is_file {
        // Edited in the cloud since? That beats the deletion.
        let gone = id.clone();
        if blocking(ctx, move |c| c.tree.awaits_download(&gone)).await? {
            let (c, item) = (ctx.clone(), current.clone());
            tokio::task::spawn_blocking(move || clear_for_download(&c, &item)).await??;
            return crate::download::fetch(ctx, id, &current.rel_path);
        }
        // Even if the poller is yet to bring it.
        match ctx.provider.item(id).await {
            Ok(now) if now.content_differs(&current.to_remote()) => {
                ctx.wake_remote.notify_one();
                return Err(defer(
                    "changed in the cloud meanwhile",
                    Duration::from_secs(5),
                ));
            }
            Ok(_) | Err(ProviderError::NotFound) => {}
            Err(e) => return Err(e).context("delete"),
        }
    }
    if let Err(e) = ctx.provider.delete(id).await {
        if matches!(e, ProviderError::Forbidden(_)) {
            // Somebody else's: it comes back.
            forget(&ctx.state, &current)?;
            crate::remote::Relist::now(ctx)?;
        }
        return Err(e).context("delete");
    }
    if current.is_dir {
        ctx.state.delete_subtree(ctx.id(), &current.rel_path)?;
    }
    ctx.state.delete_item(ctx.id(), id)?;
    tracing::info!(path = %current.rel_path, "deleted remotely (recoverable from the cloud recycle bin)");
    Ok(())
}
