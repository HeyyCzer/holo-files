//! Remote → local: pull the change feed and apply it to the local tree.

use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::Context as _;
use chrono::Utc;
use holo_core::{
    ChangeCursor, CloudProvider, ProviderError, RelPath, RemoteItem, RemoteItemId,
    ignore_rules::{IGNORE_FILE, IgnoreRules},
    naming,
};
use holo_local::{LocalEvent, PlaceholderSpec};
use holo_state::ItemRecord;
use serde::{Deserialize, Serialize};

use crate::{
    context::RootContext,
    decide::{
        ContentOutcome, CreateOutcome, DeleteOutcome, decide_content, decide_create,
        decide_delete_file, identity,
    },
    download, local,
    ops::{self, LocalOp},
    plan::{self, RemoteAction},
};

/// After this many consecutive failed applies, the cursor advances anyway so one
/// poisoned item can't make every poll re-download the whole batch.
const MAX_APPLY_RETRIES: u32 = 3;
/// Skipped changes are made up for by a full listing after this many poll intervals,
/// twice as many if that one skips something again, and so on.
const RELIST_AFTER: u32 = 20;
const MAX_RELIST_DELAY: Duration = Duration::from_secs(24 * 60 * 60);

pub fn spec(item: &RemoteItem) -> PlaceholderSpec {
    PlaceholderSpec {
        is_dir: item.is_dir(),
        size: item.size,
        modified: item.modified,
        identity: item.id.as_str().as_bytes().to_vec(),
    }
}

/// Remote changes since `cursor` (or a full enumeration when `None`).
pub struct Fetched {
    pub changes: Vec<RemoteItem>,
    /// Position to persist once the changes are applied (meaningless if `truncated`).
    pub cursor: Option<ChangeCursor>,
    /// `changes` is a complete listing (first sync, or the cursor expired).
    /// Always `false` when `truncated`.
    pub full: bool,
    /// If `full`, how many of `changes` are the listing. The rest happened meanwhile.
    pub listed: Option<usize>,
    /// Listing stopped early because of `max_items`: a sample, not the whole picture.
    pub truncated: bool,
}

/// Running totals while listing the change feed.
#[derive(Debug, Clone, Copy)]
pub struct Listed {
    pub items: usize,
    pub pages: usize,
    /// Sum of file sizes received so far (folders excluded: their size is recursive).
    pub bytes: u64,
}

/// Page through the change feed until caught up. Read-only: persists nothing.
pub async fn fetch_changes(
    provider: &dyn CloudProvider,
    scope: &RemoteItemId,
    cursor: Option<ChangeCursor>,
) -> anyhow::Result<Fetched> {
    fetch_changes_with(provider, scope, cursor, None, |_| {}).await
}

/// Like [`fetch_changes`], but stops after `max_items` items (a sample) and reports
/// progress after every page.
pub async fn fetch_changes_with(
    provider: &dyn CloudProvider,
    scope: &RemoteItemId,
    cursor: Option<ChangeCursor>,
    max_items: Option<usize>,
    mut progress: impl FnMut(Listed),
) -> anyhow::Result<Fetched> {
    let mut cursor = cursor;
    let mut full = cursor.is_none();
    let mut listed = None;
    let mut changes = Vec::new();
    let mut pages = 0;
    let mut bytes = 0u64;
    loop {
        match provider.changes(scope, cursor.as_ref()).await {
            Ok(batch) => {
                bytes += batch
                    .items
                    .iter()
                    .filter(|i| !i.deleted && !i.is_dir())
                    .map(|i| i.size)
                    .sum::<u64>();
                changes.extend(batch.items);
                cursor = Some(batch.cursor);
                pages += 1;
                progress(Listed {
                    items: changes.len(),
                    pages,
                    bytes,
                });
                if !batch.has_more && full && listed.is_none() {
                    listed = Some(changes.len());
                    // Listed folder by folder, an item moved meanwhile may have been in
                    // none of them. It must not pass for deleted.
                    if !provider.capabilities().scoped_changes {
                        continue;
                    }
                }
                if !batch.has_more {
                    return Ok(Fetched {
                        changes,
                        cursor,
                        full,
                        listed,
                        truncated: false,
                    });
                }
                if let Some(max) = max_items
                    && changes.len() >= max
                {
                    changes.truncate(max);
                    return Ok(Fetched {
                        changes,
                        cursor,
                        full: false,
                        listed: None,
                        truncated: true,
                    });
                }
            }
            Err(ProviderError::ResyncRequired) => {
                tracing::warn!("change cursor expired; re-enumerating");
                cursor = None;
                full = true;
                listed = None;
                changes.clear();
                pages = 0;
                bytes = 0;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Add the contents of folders that just appeared in the root, where the change feed
/// reports only the folder itself (moved in, or restored from the trash).
pub async fn expand_new_folders(
    provider: &dyn CloudProvider,
    root_id: &RemoteItemId,
    known: &HashMap<RemoteItemId, ItemRecord>,
    ignore: &IgnoreRules,
    fetched: &mut Fetched,
) -> anyhow::Result<()> {
    let caps = provider.capabilities();
    if fetched.truncated || caps.scoped_changes || !caps.lists_subtree {
        return Ok(());
    }
    for folder in plan::new_folders(root_id, known, &fetched.changes, fetched.listed, ignore) {
        match fetch_changes(provider, &folder, None).await {
            Ok(content) => fetched.changes.extend(content.changes),
            // Gone again; the next changes will say so.
            Err(e) if matches!(e.downcast_ref(), Some(ProviderError::NotFound)) => {}
            Err(e) => return Err(e.context("listing a folder moved into the root")),
        }
    }
    Ok(())
}

/// What the remote pull is doing; published to the state store (kv
/// `pull/<root id>`) so `holo status` can show the (possibly long) initial listing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PullProgress {
    pub phase: PullPhase,
    /// Changes received so far in this pull, and how many pages that took.
    pub items: usize,
    pub pages: usize,
    /// True when enumerating everything (initial sync or expired cursor).
    pub full: bool,
    /// Full listing only: bytes of files seen vs. the remote folder's recursive size
    /// (0 when unknown). An estimate: pages don't come ordered by size.
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub total_bytes: u64,
    pub started_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullPhase {
    #[default]
    Idle,
    Listing,
    Applying,
}

impl PullProgress {
    /// Estimated listing progress, capped at 99 until the listing ends.
    pub fn percent(&self) -> Option<u8> {
        (self.full && self.total_bytes > 0)
            .then(|| ((self.bytes as f64 / self.total_bytes as f64) * 100.0).min(99.0) as u8)
    }

    /// Remaining time from the byte rate so far, once there is enough signal.
    pub fn eta_secs(&self, elapsed_secs: f64) -> Option<u64> {
        let pct = self.percent()?;
        (pct >= 2 && elapsed_secs >= 5.0).then(|| {
            let frac = self.bytes as f64 / self.total_bytes as f64;
            (elapsed_secs * (1.0 - frac) / frac).max(0.0) as u64
        })
    }
}

pub fn pull_key(root_id: &str) -> String {
    format!("pull/{root_id}")
}

fn publish_pull(ctx: &RootContext, p: &mut PullProgress) {
    p.updated_ms = Utc::now().timestamp_millis();
    if let Ok(json) = serde_json::to_string(p) {
        let _ = ctx.state.kv_set(&pull_key(ctx.id()), &json);
    }
}

/// Fetch all pending remote changes and apply them. Returns the number of changes seen.
pub async fn pull(ctx: &Arc<RootContext>) -> anyhow::Result<usize> {
    let mut progress = PullProgress {
        phase: PullPhase::Listing,
        started_ms: Utc::now().timestamp_millis(),
        ..Default::default()
    };
    let r = pull_inner(ctx, &mut progress).await;
    progress.phase = PullPhase::Idle;
    publish_pull(ctx, &mut progress);
    r
}

async fn pull_inner(ctx: &Arc<RootContext>, progress: &mut PullProgress) -> anyhow::Result<usize> {
    let mut root = ctx.state.root(ctx.id())?.context("root no longer exists")?;
    ensure_folder_there(ctx).await?;
    let start = root.cursor.clone();
    let relist = Relist::load(ctx)?;
    if relist.as_ref().is_some_and(Relist::is_due) {
        root.cursor = None;
    }
    progress.full = root.cursor.is_none();
    publish_pull(ctx, progress);
    if progress.full {
        tracing::info!(root = ctx.id(), remote = %root.remote_path, "full cloud listing started");
    }
    let full_listing = progress.full;
    if full_listing {
        match ctx.provider.item(ctx.remote_root()).await {
            Ok(item) => progress.total_bytes = item.size,
            Err(e) => {
                tracing::debug!(root = ctx.id(), error = %e, "remote folder size unavailable")
            }
        }
    }
    // What gets uploaded while the listing runs isn't in it, but not deleted either.
    let known_before: HashSet<RemoteItemId> = known_items(ctx)?.into_keys().collect();
    let mut fetched = fetch_changes_with(
        ctx.provider.as_ref(),
        ctx.remote_root(),
        root.cursor.map(ChangeCursor),
        None,
        |l| {
            progress.items = l.items;
            progress.pages = l.pages;
            progress.bytes = l.bytes;
            if full_listing && l.pages % 25 == 0 {
                tracing::info!(
                    root = ctx.id(),
                    items = l.items,
                    pages = l.pages,
                    percent = progress.percent(),
                    "cloud listing in progress"
                );
            }
            publish_pull(ctx, progress);
        },
    )
    .await?;
    let unlisted = &fetched.changes[fetched.listed.unwrap_or(0)..];
    if unlisted.iter().any(|i| i.is_dir() && !i.deleted) {
        expand_new_folders(
            ctx.provider.as_ref(),
            ctx.remote_root(),
            &known_items(ctx)?,
            &ctx.ignore_rules(),
            &mut fetched,
        )
        .await?;
    }
    let Fetched {
        changes,
        cursor,
        full,
        ..
    } = fetched;

    let n = changes.len();
    let mut skipped = false;
    if n > 0 || full {
        progress.phase = PullPhase::Applying;
        progress.full = full;
        publish_pull(ctx, progress);
        tracing::info!(
            root = ctx.id(),
            changes = n,
            full,
            pages = progress.pages,
            "applying remote changes"
        );
        let rules: Vec<RemoteItemId> = changes
            .iter()
            .filter(|i| !i.deleted && i.name.eq_ignore_ascii_case(IGNORE_FILE))
            .map(|i| i.id.clone())
            .collect();
        let c = ctx.clone();
        let known = full.then_some(known_before);
        let result =
            tokio::task::spawn_blocking(move || apply_batch(&c, &changes, known.as_ref())).await?;
        if !ctx.tree.on_demand() {
            // Before anything they exclude is uploaded, which waits for them.
            for id in rules {
                if let Err(e) = download::run(ctx, &id).await {
                    tracing::debug!(error = %e, "ignore rules not downloaded yet");
                }
            }
        }
        if ctx.stopping.load(Ordering::Relaxed) {
            return result.map(|()| n);
        }
        if let Err(e) = result {
            // Not the changes' fault: they have to be applied once the folder is back.
            ensure_folder_there(ctx).await?;
            let failures = ctx.pull_failures.fetch_add(1, Ordering::Relaxed) + 1;
            if failures < MAX_APPLY_RETRIES {
                return Err(e.context("will retry from the same cursor"));
            }
            tracing::error!(root = ctx.id(), error = %e, "skipping failed remote changes for now; a full listing will retry them");
            skipped = true;
        }
    }
    ctx.pull_failures.store(0, Ordering::Relaxed);
    if ctx.state.root(ctx.id())?.and_then(|r| r.cursor) != start {
        // Reset meanwhile to force a full listing (see `ops::discard_held`).
        return Ok(n);
    }
    if skipped {
        Relist::schedule(ctx, relist.as_ref())?;
    } else if full && relist.is_some() {
        Relist::clear(ctx)?;
    }
    ctx.state
        .set_cursor(ctx.id(), cursor.as_ref().map(|c| c.0.as_str()))?;
    Ok(n)
}

/// A full listing planned because some changes could not be applied. Kept in the state
/// store (kv `relist/<root id>`): the cursor has moved past those changes.
#[derive(Serialize, Deserialize)]
pub(crate) struct Relist {
    due_ms: i64,
    delay_ms: u64,
}

impl Relist {
    fn key(ctx: &RootContext) -> String {
        format!("relist/{}", ctx.id())
    }

    fn load(ctx: &RootContext) -> anyhow::Result<Option<Self>> {
        let json = ctx.state.kv_get(&Self::key(ctx))?;
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    fn is_due(&self) -> bool {
        Utc::now().timestamp_millis() >= self.due_ms
    }

    fn schedule(ctx: &RootContext, previous: Option<&Self>) -> anyhow::Result<()> {
        let delay = match previous {
            // Something else was skipped while waiting: one listing covers both.
            Some(p) if !p.is_due() => return Ok(()),
            Some(p) => Duration::from_millis(p.delay_ms) * 2,
            None => ctx.cfg.poll_interval * RELIST_AFTER,
        };
        let delay_ms = delay.min(MAX_RELIST_DELAY).as_millis() as u64;
        Self {
            due_ms: Utc::now().timestamp_millis() + delay_ms as i64,
            delay_ms,
        }
        .save(ctx)
    }

    /// With the next poll.
    pub(crate) fn now(ctx: &RootContext) -> anyhow::Result<()> {
        let delay = ctx.cfg.poll_interval * RELIST_AFTER;
        Self {
            due_ms: 0,
            delay_ms: delay.as_millis() as u64,
        }
        .save(ctx)?;
        ctx.wake_remote.notify_one();
        Ok(())
    }

    fn save(&self, ctx: &RootContext) -> anyhow::Result<()> {
        let json = serde_json::to_string(self)?;
        Ok(ctx.state.kv_set(&Self::key(ctx), &json)?)
    }

    fn clear(ctx: &RootContext) -> anyhow::Result<()> {
        // Reads as "none planned".
        Ok(ctx.state.kv_set(&Self::key(ctx), "")?)
    }
}

/// Fails while the synced folder can't be reached (drive not mounted).
async fn ensure_folder_there(ctx: &Arc<RootContext>) -> anyhow::Result<()> {
    let c = ctx.clone();
    let st = tokio::task::spawn_blocking(move || c.tree.state(&c.local_root)).await??;
    anyhow::ensure!(
        st.is_some(),
        "{} doesn't exist: is the drive mounted?",
        ctx.local_root.display()
    );
    Ok(())
}

fn known_items(ctx: &RootContext) -> anyhow::Result<HashMap<RemoteItemId, ItemRecord>> {
    let items = ctx.state.all_items(ctx.id())?;
    Ok(items
        .into_iter()
        .map(|r| (r.remote_id.clone(), r))
        .collect())
}

/// What applying one change needs to know about the others.
struct Batch {
    /// Items deleted by it.
    deleting: HashSet<RemoteItemId>,
    /// Items the user moved without the cloud knowing yet, filled in when first needed.
    displaced: OnceCell<HashMap<RemoteItemId, RelPath>>,
    /// Folders that were already here, and now belong to one of the cloud's.
    merged: RefCell<Vec<RelPath>>,
}

impl Batch {
    /// Where the item is that should be at `recorded` but isn't, if the user moved it.
    /// That may have happened while nobody was watching, so look at the whole tree.
    fn find(
        &self,
        ctx: &RootContext,
        id: &RemoteItemId,
        recorded: &RelPath,
    ) -> anyhow::Result<Option<RelPath>> {
        if ctx.tree.on_demand() {
            return Ok(None);
        }
        let holds = |p: &RelPath| crate::decide::holds(ctx.tree.as_ref(), &ctx.local(p), id);
        if let Some(p) = ops::pending_moves(ctx)?.destination(recorded)
            && holds(&p)?
        {
            return Ok(Some(p));
        }
        let displaced = self.displaced.get_or_init(|| local::displaced(ctx));
        Ok(match displaced.get(id) {
            Some(p) if holds(p)? => Some(p.clone()),
            _ => None,
        })
    }
}

/// Plan and apply a batch (blocking). `full`: it is a complete listing.
pub fn apply(ctx: &RootContext, changes: &[RemoteItem], full: bool) -> anyhow::Result<()> {
    let known = match full {
        true => Some(known_items(ctx)?.into_keys().collect()),
        false => None,
    };
    apply_batch(ctx, changes, known.as_ref())
}

/// `known_before`: for a complete listing, the items known when it began.
fn apply_batch(
    ctx: &RootContext,
    changes: &[RemoteItem],
    known_before: Option<&HashSet<RemoteItemId>>,
) -> anyhow::Result<()> {
    let full = known_before.is_some();
    let mut known = known_items(ctx)?;
    if let Some(before) = known_before {
        let listed: HashSet<&RemoteItemId> = changes.iter().map(|c| &c.id).collect();
        known.retain(|id, _| before.contains(id) || listed.contains(id));
    }
    let actions = plan::plan(
        ctx.remote_root(),
        &known,
        changes,
        full,
        &ctx.ignore_rules(),
    );
    let deleting = actions
        .iter()
        .filter_map(|a| match a {
            RemoteAction::Delete { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();

    let batch = Batch {
        deleting,
        displaced: OnceCell::new(),
        merged: RefCell::default(),
    };

    let mut failed = 0usize;
    for action in &actions {
        anyhow::ensure!(!ctx.stopping.load(Ordering::Relaxed), "stopping");
        let r = {
            let _guard = ctx.lock_tree();
            apply_action(ctx, action, &batch)
        };
        // A full listing (first sync, resync) would flood the list with every item.
        if !full {
            record(ctx, action, r.as_ref().err());
        }
        if let Err(e) = r {
            failed += 1;
            tracing::warn!(root = ctx.id(), ?action, error = %e, "failed to apply remote change");
        }
    }
    if !actions.is_empty() {
        tracing::info!(
            root = ctx.id(),
            applied = actions.len() - failed,
            failed,
            "remote changes applied"
        );
    }
    if !ctx.tree.on_demand() {
        // Being synced now, they are not walked for what only exists here.
        for dir in batch.merged.take() {
            let dir = ctx.local(&dir);
            let names = ctx.tree.read_dir(&dir).unwrap_or_default();
            let found = names.iter().map(|n| dir.join(n)).collect();
            let _ = ctx.events.send(LocalEvent::Changed(found));
        }
    }
    // A `.holoignore` came from the cloud: its rules apply to the next batches.
    let mut dirs: Vec<RelPath> = actions
        .iter()
        .flat_map(|a| match a {
            RemoteAction::Create { path, .. } | RemoteAction::Delete { path, .. } => vec![path],
            RemoteAction::Change { from, to, .. } => vec![from, to],
            RemoteAction::Forget { .. } => vec![],
        })
        .filter(|p| crate::context::is_ignore_file(p))
        .filter_map(|p| p.parent())
        .collect();
    dirs.sort_by_key(|d| d.key());
    dirs.dedup_by_key(|d| d.key());
    for d in dirs {
        ctx.reload_ignore_file(&d);
    }
    anyhow::ensure!(failed == 0, "{failed} remote change(s) failed");
    Ok(())
}

/// Add an applied cloud change to the activity list.
fn record(ctx: &RootContext, action: &RemoteAction, error: Option<&anyhow::Error>) {
    use holo_state::{ActivityKind, NewActivity};
    let from;
    let (kind, path, detail, bytes) = match action {
        RemoteAction::Create { item, path } => (
            ActivityKind::CloudAdded,
            path,
            None,
            (!item.is_dir()).then_some(item.size),
        ),
        RemoteAction::Change {
            item, from: f, to, ..
        } => {
            from = (f.key() != to.key()).then(|| f.to_string());
            (
                ActivityKind::CloudChanged,
                to,
                from.as_deref(),
                (!item.is_dir()).then_some(item.size),
            )
        }
        RemoteAction::Delete { path, .. } => (ActivityKind::CloudDeleted, path, None, None),
        RemoteAction::Forget { .. } => return,
    };
    let path = path.to_string();
    let error = error.map(|e| format!("{e:#}"));
    ctx.activity(NewActivity {
        kind,
        path: &path,
        detail,
        bytes,
        error: error.as_deref(),
    });
}

fn apply_action(ctx: &RootContext, action: &RemoteAction, batch: &Batch) -> anyhow::Result<()> {
    match action {
        RemoteAction::Create { item, path } => create(ctx, item, path, batch),
        RemoteAction::Change {
            item, to, content, ..
        } => change(ctx, item, to, *content, batch),
        RemoteAction::Delete { id, is_dir, .. } => {
            // Re-read: a move earlier in this batch may have rebased the path.
            let Some(current) = ctx.state.item(ctx.id(), id)? else {
                return Ok(());
            };
            let path = &current.rel_path;
            ctx.suppress.add(path);
            let moved = moved_out(ctx, &current)?;
            remove_local(ctx, &ctx.local(path), path, batch)?;
            if *is_dir {
                ctx.state.delete_subtree(ctx.id(), path)?;
            }
            ctx.state.delete_item(ctx.id(), id)?;
            for place in moved {
                local::look_again(ctx, &place);
            }
            Ok(())
        }
        RemoteAction::Forget { id } => {
            if let Some(r) = ctx.state.item(ctx.id(), id)? {
                ctx.state.delete_subtree(ctx.id(), &r.rel_path)?;
            }
            Ok(())
        }
    }
}

/// Make room at `path` for the remote item: remove a stale occupant that is being
/// deleted in the same batch, otherwise preserve it as a conflict copy.
fn clear_occupant(ctx: &RootContext, path: &RelPath, batch: &Batch) -> anyhow::Result<()> {
    let local = ctx.local(path);
    let Some(st) = ctx.tree.state(&local)? else {
        return Ok(());
    };
    if let Some(id) = identity(&st)
        && batch.deleting.contains(&id)
    {
        remove_local(ctx, &local, path, batch)?;
        ctx.state.delete_item(ctx.id(), &id)?;
        if ctx.tree.state(&local)?.is_none() {
            return Ok(());
        }
    }
    move_aside(ctx, path, None)?;
    Ok(())
}

/// Rename a local item to a conflict name, detach it from the cloud and queue it for
/// upload as a new item. Nothing is ever overwritten silently. `replaced`: the item whose
/// cloud version takes the place.
pub fn move_aside(
    ctx: &RootContext,
    path: &RelPath,
    replaced: Option<&RemoteItemId>,
) -> anyhow::Result<RelPath> {
    let id = ctx
        .tree
        .state(&ctx.local(path))?
        .as_ref()
        .and_then(identity);
    // Another item, which the user moved here from where the cloud still has it: it stays
    // that item, and just ends up somewhere else.
    let other = match id.filter(|id| Some(id) != replaced) {
        Some(id) => ctx
            .state
            .item(ctx.id(), &id)?
            .filter(|i| i.rel_path.key() != path.key()),
        None => None,
    };
    let name = naming::conflict_name(path.name(), &ctx.cfg.machine_name, chrono::Local::now());
    let new = path.parent().unwrap_or_default().join(&name);
    ctx.suppress.add(path);
    ctx.suppress.add(&new);
    ctx.tree.rename(&ctx.local(path), &ctx.local(&new))?;
    tracing::warn!(root = ctx.id(), from = %path, to = %new, "conflict: kept local version as a copy");
    if let Some(item) = other {
        let (id, to) = (item.remote_id, new.clone());
        ops::enqueue(ctx, &LocalOp::Move { id, to })?;
    } else {
        let _ = ctx.tree.detach(&ctx.local(&new));
        ops::enqueue(ctx, &LocalOp::Upload { path: new.clone() })?;
    }
    // For a folder, the op doesn't include the contents.
    local::look_again(ctx, &new);
    Ok(new)
}

fn create(
    ctx: &RootContext,
    item: &RemoteItem,
    path: &RelPath,
    batch: &Batch,
) -> anyhow::Result<()> {
    if let Some(known) = ctx.state.item(ctx.id(), &item.id)? {
        // We uploaded it while this batch was on its way, and it may have been edited
        // in the cloud since.
        let content = known.to_remote().content_differs(item);
        return change(ctx, item, path, content, batch);
    }
    let local = ctx.local(path);
    let parent = ctx.local(&path.parent().unwrap_or_default());
    ctx.suppress.add(path);
    bring_back_parents(ctx, path, batch)?;
    let record = ItemRecord::from_remote(ctx.id(), item, path.clone());

    let st = ctx.tree.state(&local)?;
    // Before the content is read, so an edit meanwhile is noticed.
    let mut usn = None;
    let outcome = decide_create(st.as_ref(), item, &batch.deleting, |algo| {
        usn = ctx.tree.usn(&local)?;
        ctx.tree.hash(&local, algo)
    })?;
    match outcome {
        CreateOutcome::AlreadyLinked => {
            ctx.state.upsert_item(&record)?;
            let partial = st
                .and_then(|s| s.placeholder)
                .is_some_and(|p| p.in_sync && p.partial);
            if partial && !ctx.tree.on_demand() {
                download::fetch(ctx, &item.id, path)?;
            }
            return Ok(());
        }
        CreateOutcome::MergeFolder | CreateOutcome::LinkIdentical => {
            adopt_spelling(ctx, path);
            ctx.tree
                .mark_synced(&local, item.id.as_str().as_bytes(), usn)?;
            ctx.state.upsert_item(&record)?;
            if item.is_dir() {
                batch.merged.borrow_mut().push(path.clone());
            }
            return Ok(());
        }
        CreateOutcome::ReplaceStale | CreateOutcome::Conflict => {
            clear_occupant(ctx, path, batch)?;
        }
        CreateOutcome::Placeholder => {}
    }

    ctx.tree
        .create_placeholder(&parent, path.name(), &spec(item))?;
    ctx.state.upsert_item(&record)?;
    if !item.is_dir() && !ctx.tree.on_demand() {
        download::fetch(ctx, &item.id, path)?;
    }
    Ok(())
}

/// The cloud's upper/lower case wins when an existing file or folder is linked to it.
/// Otherwise the difference would read as a rename by the user.
fn adopt_spelling(ctx: &RootContext, path: &RelPath) {
    if ctx.tree.on_demand() || ctx.tree.case_sensitive() {
        return;
    }
    let parent = ctx.local(&path.parent().unwrap_or_default());
    let names = ctx.tree.read_dir(&parent).unwrap_or_default();
    let wanted = naming::name_key(path.name());
    if let Some(name) = names.iter().find(|n| naming::name_key(n) == wanted)
        && name != path.name()
        && let Err(e) = ctx.tree.rename(&parent.join(name), &ctx.local(path))
    {
        tracing::debug!(path = %path, error = %e, "spelling not adopted");
    }
}

fn change(
    ctx: &RootContext,
    item: &RemoteItem,
    to: &RelPath,
    content: bool,
    batch: &Batch,
) -> anyhow::Result<()> {
    // Re-read: an ancestor move earlier in this batch may have rebased the path.
    let Some(current) = ctx.state.item(ctx.id(), &item.id)? else {
        return create(ctx, item, to, batch);
    };
    let from = current.rel_path.clone();
    // Where the content is, if not at `to` (moved by the user).
    let mut place = to.clone();

    if from != *to {
        let (lf, lt) = (ctx.local(&from), ctx.local(to));
        ctx.suppress.add(&from);
        ctx.suppress.add(to);
        let there = ctx.tree.state(&lf)?;
        let other = there.as_ref().and_then(identity);
        let missing = there.is_none() || other.is_some_and(|id| id != item.id);
        let found = if missing {
            batch.find(ctx, &item.id, &from)?
        } else {
            None
        };
        if missing && found.is_none() {
            if current.is_dir {
                // Deleted here but moved in the cloud, which wins. The contents come back
                // with it, though the change feed doesn't mention them.
                ctx.state.delete_subtree(ctx.id(), &from)?;
                Relist::now(ctx)?;
            }
            ctx.state.delete_item(ctx.id(), &item.id)?;
            return create(ctx, item, to, batch);
        }
        // Moved on both sides: the cloud's place wins.
        let src = found.unwrap_or_else(|| from.clone());
        // Equal: our own move, which the change feed reported before we recorded it.
        if src != *to {
            ctx.suppress.add(&src);
            // Renames that only change case or how accents are encoded mostly lead to the
            // same file: don't treat as occupied.
            if (src.key() != to.key() || ctx.tree.case_sensitive())
                && let Some(st) = ctx.tree.state(&lt)?
                && (identity(&st).as_ref() != Some(&item.id) || ctx.tree.on_demand())
            {
                clear_occupant(ctx, to, batch)?;
            }
            if current.is_dir {
                free_from(ctx, &current, &src, to, batch)?;
            }
            bring_back_parents(ctx, to, batch)?;
            ctx.tree.rename(&ctx.local(&src), &lt)?;
        }
        if current.is_dir {
            ctx.state.rebase_subtree(ctx.id(), &from, to)?;
        }
        local::look_again(ctx, to);
    }

    let mut fetch = false;
    if content && !item.is_dir() {
        let parent = ctx.local(&to.parent().unwrap_or_default());
        let mut local = ctx.local(to);
        let mut st = ctx.tree.state(&local)?;
        // Another item's file, which the user put in this one's place.
        let mut replaced = st
            .as_ref()
            .and_then(identity)
            .is_some_and(|id| id != item.id);
        if (st.is_none() || replaced)
            && let Some(p) = batch.find(ctx, &item.id, to)?
        {
            local = ctx.local(&p);
            st = ctx.tree.state(&local)?;
            place = p;
            replaced = false;
        }
        if replaced {
            clear_occupant(ctx, to, batch)?;
            st = None;
        }
        let mirror = !ctx.tree.on_demand();
        let mut usn = None;
        let outcome = decide_content(st.as_ref(), item, |algo| {
            usn = ctx.tree.usn(&local)?;
            ctx.tree.hash(&local, algo)
        })?;
        match outcome {
            ContentOutcome::Recreate => {
                bring_back_parents(ctx, to, batch)?;
                ctx.tree
                    .create_placeholder(&parent, to.name(), &spec(item))?;
                fetch = mirror;
            }
            ContentOutcome::Refresh { .. } => {
                fetch = ctx.tree.update_placeholder(&local, &spec(item), true)?;
            }
            ContentOutcome::LinkIdentical => {
                ctx.tree
                    .mark_synced(&local, item.id.as_str().as_bytes(), usn)?;
            }
            ContentOutcome::Conflict => {
                move_aside(ctx, &place, Some(&item.id))?;
                ctx.tree
                    .create_placeholder(&parent, to.name(), &spec(item))?;
                fetch = mirror;
            }
        }
    }

    ctx.state
        .upsert_item(&ItemRecord::from_remote(ctx.id(), item, to.clone()))?;
    if fetch && place != *to {
        // Once the cloud knows of the move, the download goes there.
        let id = item.id.clone();
        ops::enqueue(ctx, &LocalOp::Move { id, to: place })?;
    } else if fetch {
        download::fetch(ctx, &item.id, to)?;
    }
    Ok(())
}

/// Before the cloud's `path` is put on the disk: folders it is in that the user deleted
/// come back, though not what else was in them. Fails if they are only on their way
/// elsewhere.
fn bring_back_parents(ctx: &RootContext, path: &RelPath, batch: &Batch) -> anyhow::Result<()> {
    let mut above: Vec<RelPath> = std::iter::successors(path.parent(), RelPath::parent)
        .filter(|p| !p.is_root())
        .collect();
    above.reverse();
    let mut back = None;
    for dir in above {
        let local = ctx.local(&dir);
        let there = ctx.tree.state(&local)?;
        if there.as_ref().is_some_and(|st| st.is_dir) {
            continue;
        }
        let folder = ctx.state.item_by_path(ctx.id(), &dir)?;
        let deleted = match folder.filter(|f| f.is_dir && !ctx.tree.on_demand()) {
            Some(f) if batch.find(ctx, &f.remote_id, &dir)?.is_none() => f,
            _ => anyhow::bail!("parent folder missing locally: {}", local.display()),
        };
        ctx.suppress.add(&dir);
        clear_occupant(ctx, &dir, batch)?;
        let parent = ctx.local(&dir.parent().unwrap_or_default());
        ctx.tree
            .create_placeholder(&parent, dir.name(), &spec(&deleted.to_remote()))?;
        back.get_or_insert(dir);
    }
    if let Some(dir) = back {
        tracing::info!(path = %dir, "deleted here, but the cloud put something in it: bringing it back");
        // The rest of what it contained is still deleted.
        local::look_again(ctx, &dir);
    }
    Ok(())
}

/// Before the folder at `src` is moved to `to`: if the user put a folder that `to` is in
/// into that very folder, it goes back to where the cloud has it. `item` is the folder's.
fn free_from(
    ctx: &RootContext,
    item: &ItemRecord,
    src: &RelPath,
    to: &RelPath,
    batch: &Batch,
) -> anyhow::Result<()> {
    let mut above: Vec<RelPath> = std::iter::successors(to.parent(), RelPath::parent)
        .filter(|p| !p.is_root())
        .collect();
    above.reverse();
    for path in above {
        // Two that swapped names may both be recorded at this path for a while.
        let there = ctx.tree.state(&ctx.local(&path))?;
        if let Some(id) = there.as_ref().and_then(identity)
            && let Some(i) = ctx.state.item(ctx.id(), &id)?
            && i.rel_path == path
        {
            continue;
        }
        let Some(folder) = ctx.state.item_by_path(ctx.id(), &path)? else {
            continue;
        };
        if folder.remote_id == item.remote_id {
            continue;
        }
        if let Some(place) = batch.find(ctx, &folder.remote_id, &path)?
            && place.starts_with(src)
        {
            tracing::info!(from = %place, to = %path, "folders moved into each other; the cloud's order wins");
            ctx.suppress.add(&place);
            ctx.suppress.add(&path);
            clear_occupant(ctx, &path, batch)?;
            ctx.tree.rename(&ctx.local(&place), &ctx.local(&path))?;
            local::look_again(ctx, &path);
        }
        break;
    }
    Ok(())
}

/// Where the user moved `item`, or things in it, and the cloud doesn't know yet. That
/// stays when the cloud deletes it, but as something new.
fn moved_out(ctx: &RootContext, item: &ItemRecord) -> anyhow::Result<Vec<RelPath>> {
    if ctx.tree.on_demand() {
        return Ok(vec![]);
    }
    let mut items = vec![item.clone()];
    if item.is_dir {
        items.extend(ctx.state.subtree(ctx.id(), &item.rel_path)?);
    }
    let mut missing = HashSet::new();
    for i in items {
        let place = ctx.local(&i.rel_path);
        if !crate::decide::holds(ctx.tree.as_ref(), &place, &i.remote_id)?
            && ctx.tree.was_here(&i.remote_id)?
        {
            missing.insert(i.remote_id);
        }
    }
    if missing.is_empty() {
        return Ok(vec![]);
    }
    let mut displaced = local::displaced(ctx);
    displaced.retain(|id, _| missing.contains(id));
    Ok(displaced.into_values().collect())
}

/// Remove local content for a remotely deleted item, keeping anything that has local
/// changes (those are detached and re-uploaded as new items).
fn remove_local(
    ctx: &RootContext,
    local: &Path,
    rel: &RelPath,
    batch: &Batch,
) -> anyhow::Result<()> {
    let Some(st) = ctx.tree.state(local)? else {
        return Ok(());
    };
    if let Some(id) = identity(&st)
        && let Some(item) = ctx.state.item(ctx.id(), &id)?
        && item.rel_path.key() != rel.key()
        && !batch.deleting.contains(&id)
    {
        // Just moved here by the user, from where the cloud still has it.
        tracing::info!(path = %rel, from = %item.rel_path, "folder deleted remotely; keeping what was moved into it");
        let _ = ctx.events.send(LocalEvent::Changed(vec![
            local.to_path_buf(),
            ctx.local(&item.rel_path),
        ]));
        return Ok(());
    }
    ctx.suppress.add(rel);
    if st.is_dir {
        for name in ctx.tree.read_dir(local)? {
            remove_local(ctx, &local.join(&name), &rel.join(&name), batch)?;
        }
        if !ctx.tree.on_demand() && identity(&st).is_none() && !ctx.is_ignored(rel, true) {
            // New, and not in the cloud yet.
            return ops::enqueue(ctx, &LocalOp::CreateFolder { path: rel.clone() }).map(|_| ());
        }
        if let Err(e) = ctx.tree.remove_dir(local) {
            tracing::info!(path = %local.display(), error = %e, "kept folder with local-only content");
            let _ = ctx.tree.detach(local);
            let mut left = ctx.tree.read_dir(local)?.into_iter();
            if left.any(|n| {
                let is_dir = matches!(ctx.tree.state(&local.join(&n)), Ok(Some(s)) if s.is_dir);
                !ctx.is_ignored(&rel.join(&n), is_dir)
            }) {
                ops::enqueue(ctx, &LocalOp::CreateFolder { path: rel.clone() })?;
            }
        }
        return Ok(());
    }
    match decide_delete_file(&st, ctx.is_ignored(rel, false)) {
        // A mirror may still hold the previous version.
        DeleteOutcome::Remove if !ctx.tree.on_demand() => {
            ctx.tree.trash(local, &ctx.cfg.trash_dir)?
        }
        DeleteOutcome::Remove => ctx.tree.remove_file(local)?,
        DeleteOutcome::Trash => ctx.tree.trash(local, &ctx.cfg.trash_dir)?,
        DeleteOutcome::Skip => {}
        DeleteOutcome::KeepAndReupload => {
            ctx.tree.detach(local)?;
            tracing::warn!(path = %rel, "deleted remotely but changed locally; re-uploading");
            ops::enqueue(ctx, &LocalOp::Upload { path: rel.clone() })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod pull_progress_tests {
    use super::PullProgress;

    fn p(full: bool, bytes: u64, total: u64) -> PullProgress {
        PullProgress {
            full,
            bytes,
            total_bytes: total,
            ..Default::default()
        }
    }

    #[test]
    fn percent_needs_full_listing_and_known_total() {
        assert_eq!(p(false, 50, 100).percent(), None);
        assert_eq!(p(true, 50, 0).percent(), None);
        assert_eq!(p(true, 25, 100).percent(), Some(25));
    }

    #[test]
    fn percent_caps_at_99() {
        assert_eq!(p(true, 100, 100).percent(), Some(99));
        assert_eq!(p(true, 150, 100).percent(), Some(99));
    }

    #[test]
    fn eta_from_byte_rate() {
        // 25% in 10s -> 30s left.
        assert_eq!(p(true, 25, 100).eta_secs(10.0), Some(30));
        // Too early to tell.
        assert_eq!(p(true, 25, 100).eta_secs(2.0), None);
        assert_eq!(p(true, 1, 100).eta_secs(10.0), None);
    }
}
