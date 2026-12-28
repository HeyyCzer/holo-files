//! Local → journal: turn what happens on disk into durable ops.
//!
//! Callbacks only enqueue `LocalEvent`s; this task debounces them, classifies each
//! path against its current state and writes ops to the journal.
//!
//! On Windows, renames and deletes are reported as such. A mirror's watcher only hints
//! at paths, so there both are inferred, from where each item's file turns up; scans
//! infer them everywhere, for what happened while nobody was watching.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use holo_core::{RelPath, RemoteItemId};
use holo_local::{LocalEvent, LocalState, PinState};
use holo_state::ItemRecord;
use tokio::sync::{mpsc, watch};

use crate::{
    context::{RootContext, is_ignore_file},
    decide::{holds, identity, was_moved},
    download,
    ops::{self, LocalOp},
};

const DELETE_WINDOW: Duration = Duration::from_secs(60);
/// Debounce periods after which to look again at a file whose move is still queued.
const AFTER_MOVE: u32 = 4;
/// Debounce periods an item must stay missing before that counts as a delete: the
/// other half of a move may still be on its way.
const GONE_GRACE: u32 = 3;
/// Full scans of a mirror without a working watcher.
const UNWATCHED_SCAN: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, PartialEq)]
pub enum Classified {
    Upload(RelPath),
    CreateFolder(RelPath),
    Hydrate(PathBuf),
    Dehydrate(PathBuf),
    /// The cloud's version of this item belongs here (mirrors).
    Download(RemoteItemId, RelPath),
    /// A known item turned up at another path (mirrors).
    Move(RemoteItemId, RelPath),
    /// Nothing where a known item should be (mirrors).
    Gone(RemoteItemId),
    /// Look again shortly (file still being written, or by us).
    Defer(PathBuf),
    /// Look again once a queued move had time to run.
    AfterMove(PathBuf),
    /// New folder: its children need classifying too.
    Walk(Vec<PathBuf>),
}

/// The topmost known item on the way to `rel` (or `rel` itself) that isn't where it is
/// recorded: moving it brings everything below along.
fn inferred_move(
    ctx: &RootContext,
    rel: &RelPath,
    st: &LocalState,
) -> io::Result<Option<(RemoteItemId, RelPath)>> {
    let item_of = |st: &LocalState| match identity(st) {
        Some(id) => ctx.state.item(ctx.id(), &id).map_err(io::Error::other),
        None => Ok(None),
    };
    let own = item_of(st)?;
    if own.as_ref().is_some_and(|i| i.rel_path == *rel) {
        return Ok(None);
    }
    // Where the cloud refused to move them to, they stay without being "moved".
    let refused = ops::refused_moves(ctx).map_err(io::Error::other)?;
    let settled =
        |i: &ItemRecord, at: &RelPath| refused.destination(&i.rel_path).as_ref() == Some(at);
    let mut folders: Vec<RelPath> =
        std::iter::successors(rel.parent().filter(|p| !p.is_root()), |p| {
            p.parent().filter(|p| !p.is_root())
        })
        .collect();
    folders.reverse();
    for dir in folders {
        if let Some(st) = ctx.tree.state(&ctx.local(&dir))?
            && let Some(item) = item_of(&st)?
            && !settled(&item, &dir)
            && was_moved(ctx.tree.as_ref(), &ctx.local_root, &item, &dir)?
        {
            return Ok(Some((item.remote_id, dir)));
        }
    }
    match own {
        Some(item)
            if !settled(&item, rel)
                && was_moved(ctx.tree.as_ref(), &ctx.local_root, &item, rel)? =>
        {
            Ok(Some((item.remote_id, rel.clone())))
        }
        _ => Ok(None),
    }
}

/// Whether the item at `rel` isn't there just because folder `id` was moved to `to`, but
/// was put into that.
fn moved_into(
    ctx: &RootContext,
    rel: &RelPath,
    st: &LocalState,
    id: &RemoteItemId,
    to: &RelPath,
) -> io::Result<bool> {
    let item = |id: &RemoteItemId| ctx.state.item(ctx.id(), id).map_err(io::Error::other);
    let Some(own) = identity(st).filter(|own| own != id) else {
        return Ok(false);
    };
    Ok(match (item(&own)?, item(id)?) {
        (Some(own), Some(folder)) => {
            own.rel_path.rebase(&folder.rel_path, to).as_ref() != Some(rel)
        }
        _ => false,
    })
}

/// Where item `id` is if the user moved it away from `recorded` (blocking).
pub(crate) fn whereabouts(
    ctx: &RootContext,
    id: &RemoteItemId,
    recorded: &RelPath,
) -> anyhow::Result<Option<RelPath>> {
    let holds = |p: &RelPath| holds(ctx.tree.as_ref(), &ctx.local(p), id);
    if let Some(p) = ops::pending_moves(ctx)?.destination(recorded)
        && holds(&p)?
    {
        return Ok(Some(p));
    }
    if ctx.tree.on_demand() {
        return Ok(None);
    }
    Ok(displaced(ctx).remove(id))
}

/// Whether a file was written too recently to trust that it is complete. A time in the
/// future says nothing about that.
pub(crate) fn settling(ctx: &RootContext, st: &LocalState) -> bool {
    (chrono::Utc::now() - st.modified)
        .to_std()
        .is_ok_and(|age| age < ctx.cfg.settle_time)
}

/// Mirrors: whether `st`, found in the place of `item`, is something else. A new file in
/// place of a file isn't: that is how some apps save.
fn replaced_by(item: &ItemRecord, st: &LocalState) -> bool {
    match identity(st) {
        Some(id) => id != item.remote_id,
        None => item.is_dir != st.is_dir,
    }
}

/// Whether there is something in a folder, but nothing that is synced.
fn only_ignored(ctx: &RootContext, rel: &RelPath, names: &[String]) -> bool {
    !names.is_empty()
        && names.iter().all(|n| {
            let rel = rel.join(n);
            match ctx.tree.state(&ctx.local(&rel)) {
                Ok(Some(st)) => ctx.is_ignored(&rel, st.is_dir),
                _ => true,
            }
        })
}

/// A copy that passes for the original (Finder's keep the times, too) while that is where
/// it belongs: link only the original. Returns the new state of the copy.
fn unlink_copy(
    ctx: &RootContext,
    path: &Path,
    rel: &RelPath,
    st: LocalState,
) -> io::Result<Option<LocalState>> {
    let Some(id) = identity(&st) else {
        return Ok(Some(st));
    };
    let item = ctx.state.item(ctx.id(), &id).map_err(io::Error::other)?;
    let Some(item) = item.filter(|i| i.rel_path != *rel) else {
        return Ok(Some(st));
    };
    let home = ctx.local(&item.rel_path);
    if !holds(ctx.tree.as_ref(), &home, &id)? {
        return Ok(Some(st));
    }
    // An edited or outdated original stays as it is.
    let clean = ctx.tree.state(&home)?.is_some_and(|h| {
        h.placeholder
            .is_some_and(|ph| ph.in_sync && !ph.partial && !ph.outdated)
    });
    if clean {
        let usn = ctx.tree.usn(&home)?;
        ctx.tree.mark_synced(&home, id.as_str().as_bytes(), usn)?;
    }
    ctx.tree.state(path)
}

/// Decide what a changed path needs (blocking).
pub fn classify(ctx: &RootContext, path: &Path) -> io::Result<Vec<Classified>> {
    let Some(rel) = ctx.rel(path) else {
        return Ok(vec![]);
    };
    if rel.is_root() {
        return Ok(vec![]);
    }
    let mirror = !ctx.tree.on_demand();
    if is_ignore_file(&rel) {
        ctx.reload_ignore_file(&rel.parent().unwrap_or_default());
    }
    if ctx.suppress.is_suppressed(&rel) {
        // A mirror's watcher can't tell our writes from the user's: look afterwards.
        return Ok(if mirror {
            vec![Classified::Defer(path.to_path_buf())]
        } else {
            vec![]
        });
    }
    let Some(st) = ctx.tree.state(path)? else {
        if !mirror {
            return Ok(vec![]);
        }
        let item = ctx
            .state
            .item_by_path(ctx.id(), &rel)
            .map_err(io::Error::other)?;
        return Ok(item
            .filter(|i| i.rel_path == rel || !ctx.tree.case_sensitive())
            .map(|i| Classified::Gone(i.remote_id))
            .into_iter()
            .collect());
    };
    if ctx.is_ignored(&rel, st.is_dir) {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    if mirror
        && let Some(item) = ctx
            .state
            .item_by_path(ctx.id(), &rel)
            .map_err(io::Error::other)?
        && item.rel_path == rel
        && replaced_by(&item, &st)
    {
        out.push(Classified::Gone(item.remote_id));
    }
    let partial = st.placeholder.as_ref().is_some_and(|p| p.partial);
    if mirror && let Some((id, to)) = inferred_move(ctx, &rel, &st)? {
        // Then that folder's move doesn't explain why it is here: until its own is
        // found, it must not count as deleted from where it was.
        let moved_too = moved_into(ctx, &rel, &st, &id, &to)?;
        out.push(Classified::Move(id, to));
        if st.needs_upload() || partial || moved_too {
            out.push(Classified::AfterMove(path.to_path_buf()));
        }
        return Ok(out);
    }

    let st = if mirror {
        match unlink_copy(ctx, path, &rel, st)? {
            Some(st) => st,
            None => return Ok(vec![Classified::Defer(path.to_path_buf())]),
        }
    } else {
        st
    };

    if st.is_dir {
        if !st.needs_upload() {
            return Ok(out);
        }
        let names = ctx.tree.read_dir(path)?;
        // One the cloud deleted may be left with just that, and must not come back.
        if mirror && only_ignored(ctx, &rel, &names) {
            return Ok(out);
        }
        out.push(Classified::CreateFolder(rel));
        out.push(Classified::Walk(
            names.into_iter().map(|n| path.join(n)).collect(),
        ));
        return Ok(out);
    }

    out.extend(match &st.placeholder {
        Some(p) if p.in_sync => match p.pin {
            PinState::Pinned if p.partial && mirror => identity(&st)
                .map(|id| Classified::Download(id, rel))
                .into_iter()
                .collect(),
            PinState::Pinned if p.partial => vec![Classified::Hydrate(path.to_path_buf())],
            PinState::Unpinned if !p.partial => vec![Classified::Dehydrate(path.to_path_buf())],
            _ => vec![],
        },
        _ if settling(ctx, &st) => vec![Classified::Defer(path.to_path_buf())],
        _ => vec![Classified::Upload(rel)],
    });
    Ok(out)
}

/// Whether only the upper/lower case of the item's path changed, where that makes a
/// different path. Its new spelling is still to be linked to it.
pub(crate) fn respelled(ctx: &RootContext, item: &ItemRecord) -> io::Result<bool> {
    if !ctx.tree.case_sensitive() {
        return Ok(false);
    }
    let parent = item.rel_path.parent().unwrap_or_default();
    let names = match ctx.tree.read_dir(&ctx.local(&parent)) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        r => r?,
    };
    let (old, key) = (item.rel_path.name(), item.rel_path.name().to_lowercase());
    for name in names {
        if name != old && name.to_lowercase() == key {
            let st = ctx.tree.state(&ctx.local(&parent.join(&name)))?;
            if st.is_some_and(|st| st.is_dir == item.is_dir && identity(&st).is_none()) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Default)]
struct Gone {
    /// Really gone, topmost only, with how many items each stands for.
    items: Vec<(ItemRecord, usize)>,
    /// Can't tell yet.
    later: Vec<RemoteItemId>,
}

/// Which of `ids` are really gone (blocking). `changed`: paths not classified yet, where
/// they may have moved to.
fn confirm_gone(
    ctx: &RootContext,
    ids: &[RemoteItemId],
    changed: &[PathBuf],
) -> anyhow::Result<Gone> {
    let mut turned_up: HashSet<RemoteItemId> = HashSet::new();
    for p in changed {
        if let Ok(Some(st)) = ctx.tree.state(p)
            && let Some(id) = identity(&st)
            && let Some(item) = ctx.state.item(ctx.id(), &id)?
            && Some(&item.rel_path) != ctx.rel(p).as_ref()
        {
            turned_up.insert(id);
        }
    }
    let mut out = Gone::default();
    // Not while a cloud change is half applied.
    let _guard = ctx.lock_tree();
    let moves = ops::pending_moves(ctx)?;
    // An error means "can't tell", never "deleted".
    let may_exist = |item: &ItemRecord, p: &RelPath| match ctx.tree.state(&ctx.local(p)) {
        Ok(None) => false,
        Ok(Some(st)) => !replaced_by(item, &st),
        Err(_) => true,
    };
    let is_gone = |item: &ItemRecord| {
        !may_exist(item, &item.rel_path)
            && !moves
                .destination(&item.rel_path)
                .is_some_and(|p| may_exist(item, &p))
    };
    let mut gone: Vec<ItemRecord> = Vec::new();
    // Only looked for if something took the place of a missing item (then it may just have
    // made way for that), or if it was moved before and isn't there any more.
    let mut elsewhere: Option<HashMap<RemoteItemId, RelPath>> = None;
    for id in ids {
        let Some(mut item) = ctx.state.item(ctx.id(), id)? else {
            continue;
        };
        if ctx.is_ignored(&item.rel_path, item.is_dir)
            || !(item.is_dir || ctx.tree.was_here(id)?)
            || !is_gone(&item)
        {
            continue;
        }
        let moving = turned_up.contains(id)
            || (!turned_up.is_empty() && {
                let mut above = std::iter::successors(item.rel_path.parent(), RelPath::parent);
                above.any(|p| {
                    let folder = ctx.state.item_by_path(ctx.id(), &p).ok().flatten();
                    folder.is_some_and(|f| turned_up.contains(&f.remote_id))
                })
            });
        if moving || respelled(ctx, &item)? {
            out.later.push(id.clone());
            continue;
        }
        let traces = moves.destination(&item.rel_path).is_some()
            || !matches!(ctx.tree.state(&ctx.local(&item.rel_path)), Ok(None));
        if !ctx.tree.on_demand()
            && traces
            && let Some(to) = elsewhere.get_or_insert_with(|| displaced(ctx)).get(id)
        {
            ops::enqueue_found_move(ctx, id, to)?;
            continue;
        }
        // Its folder may be gone as well, but be reported later. Seeing that now keeps
        // the deletion in one piece, with its real size.
        while let Some(parent) = item.rel_path.parent().filter(|p| !p.is_root())
            && let Some(folder) = ctx.state.item_by_path(ctx.id(), &parent)?
            && folder.is_dir
            && is_gone(&folder)
        {
            item = folder;
        }
        if !gone.iter().any(|g| g.remote_id == item.remote_id) {
            gone.push(item);
        }
    }
    gone.sort_by_key(|i| i.rel_path.depth());
    let mut folders: HashSet<String> = HashSet::new();
    for item in gone {
        let covered = std::iter::successors(item.rel_path.parent(), RelPath::parent)
            .any(|p| folders.contains(&p.key()));
        if covered {
            continue;
        }
        let mut weight = 1;
        if item.is_dir {
            folders.insert(item.rel_path.key());
            weight = ctx.state.subtree(ctx.id(), &item.rel_path)?.len().max(1);
        }
        out.items.push((item, weight));
    }
    Ok(out)
}

/// After `rel` was moved here, by either side: events and ops about changes in it that
/// didn't reach the cloud yet carry the old path and will find nothing there. Has the
/// event loop classify them where they are now (blocking).
pub(crate) fn look_again(ctx: &RootContext, rel: &RelPath) {
    let mut changed = Vec::new();
    let mut seen: HashSet<RemoteItemId> = HashSet::new();
    let mut stack = vec![ctx.local(rel)];
    while let Some(p) = stack.pop() {
        let Ok(Some(st)) = ctx.tree.state(&p) else {
            continue;
        };
        let mut elsewhere = false;
        if let Some(id) = identity(&st) {
            let item = ctx.state.item(ctx.id(), &id).ok().flatten();
            if let Some(i) = item.filter(|i| Some(&i.rel_path) != ctx.rel(&p).as_ref()) {
                elsewhere = true;
                // Where it is missing from, too: it may be deleted before we get to it.
                changed.push(ctx.local(&i.rel_path));
            }
            seen.insert(id);
        }
        if st.is_dir {
            let names = ctx.tree.read_dir(&p).unwrap_or_default();
            stack.extend(names.iter().map(|n| p.join(n)));
        }
        // Mirrors: a download that found nothing at the old path isn't coming back.
        let waiting = !ctx.tree.on_demand() && st.placeholder.as_ref().is_some_and(|ph| ph.partial);
        if st.needs_upload() || elsewhere || waiting {
            changed.push(p);
        }
    }
    if !ctx.tree.on_demand() {
        let items = ctx.state.subtree(ctx.id(), rel).unwrap_or_default();
        let missing = items.iter().filter(|i| !seen.contains(&i.remote_id));
        changed.push(ctx.local(rel));
        changed.extend(missing.map(|i| ctx.local(&i.rel_path)));
    }
    if !changed.is_empty() {
        let _ = ctx.events.send(LocalEvent::Changed(changed));
    }
}

/// Known items that aren't where they are recorded, and where they are (blocking).
pub(crate) fn displaced(ctx: &RootContext) -> HashMap<RemoteItemId, RelPath> {
    let mut out = HashMap::new();
    let mut stack = vec![ctx.local_root.clone()];
    while let Some(dir) = stack.pop() {
        for name in ctx.tree.read_dir(&dir).unwrap_or_default() {
            let path = dir.join(name);
            let (Some(rel), Ok(Some(st))) = (ctx.rel(&path), ctx.tree.state(&path)) else {
                continue;
            };
            if ctx.is_ignored(&rel, st.is_dir) {
                continue;
            }
            if st.is_dir {
                stack.push(path);
            }
            if let Some(id) = identity(&st)
                && let Ok(Some(item)) = ctx.state.item(ctx.id(), &id)
                && item.rel_path != rel
            {
                out.insert(id, rel);
            }
        }
    }
    out
}

/// What a walk over the whole root found.
#[derive(Default)]
struct Scan {
    dirty: Vec<PathBuf>,
    /// Known items that turned up elsewhere, topmost first.
    moves: Vec<(RemoteItemId, RelPath)>,
    /// Known items that didn't turn up at all.
    missing: Vec<RemoteItemId>,
}

/// Blocking; `None` if `stopping` said so meanwhile.
fn scan_tree(ctx: &RootContext, stopping: impl Fn() -> bool) -> anyhow::Result<Option<Scan>> {
    let items: HashMap<RemoteItemId, ItemRecord> = ctx
        .state
        .all_items(ctx.id())?
        .into_iter()
        .map(|i| (i.remote_id.clone(), i))
        .collect();
    let mut scan = Scan::default();
    let mut seen: HashSet<RemoteItemId> = HashSet::new();
    // Each folder with the path its contents are recorded under.
    let mut stack = vec![(ctx.local_root.clone(), RelPath::root())];
    while let Some((dir, recorded_dir)) = stack.pop() {
        if stopping() {
            return Ok(None);
        }
        let Ok(names) = ctx.tree.read_dir(&dir) else {
            continue;
        };
        // Rules first, so they apply to this folder's own entries.
        if names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(holo_core::ignore_rules::IGNORE_FILE))
            && let Some(d) = ctx.rel(&dir)
        {
            ctx.reload_ignore_file(&d);
        }
        for n in names {
            let p = dir.join(&n);
            let Some(rel) = ctx.rel(&p) else { continue };
            let Ok(Some(st)) = ctx.tree.state(&p) else {
                continue;
            };
            if ctx.is_ignored(&rel, st.is_dir) {
                continue;
            }
            let mut recorded = recorded_dir.join(&n);
            if let Some(id) = identity(&st)
                && let Some(item) = items.get(&id)
            {
                if item.rel_path != recorded {
                    // On Windows, renames are reported, so this is how it always was: a
                    // folder linked to one the cloud spells differently.
                    let respelled = ctx.tree.on_demand() && item.rel_path.key() == recorded.key();
                    recorded = item.rel_path.clone();
                    if !seen.contains(&id) && !respelled {
                        scan.moves.push((id.clone(), rel));
                    } else if !ctx.tree.on_demand() {
                        // In two places: one is a copy, and still to be uploaded.
                        scan.dirty.push(p.clone());
                    }
                }
                seen.insert(id);
            }
            let pin_mismatch = st.placeholder.as_ref().is_some_and(|ph| {
                (ph.pin == PinState::Pinned && ph.partial)
                    || (ph.pin == PinState::Unpinned && !ph.partial)
            });
            if st.needs_upload() || (!st.is_dir && pin_mismatch) {
                scan.dirty.push(p.clone());
            }
            if st.is_dir {
                stack.push((p, recorded));
            }
        }
    }
    scan.moves.sort_by_key(|(_, to)| to.depth());
    {
        // The cloud side went on applying changes: check against what is true now.
        let _guard = ctx.lock_tree();
        let dirty = &mut scan.dirty;
        scan.moves.retain(|(id, to)| {
            let Ok(Some(item)) = ctx.state.item(ctx.id(), id) else {
                return false;
            };
            let moved = was_moved(ctx.tree.as_ref(), &ctx.local_root, &item, to).unwrap_or(false);
            if !moved && item.rel_path != *to {
                // Seemingly in two places: one is a copy.
                dirty.push(ctx.local(to));
            }
            moved
        });
    }
    for (i, (id, item)) in items.iter().enumerate() {
        if i % 1024 == 0 && stopping() {
            return Ok(None);
        }
        let missing = || match ctx.tree.state(&ctx.local(&item.rel_path)) {
            Ok(None) => true,
            Ok(Some(st)) => !ctx.tree.on_demand() && replaced_by(item, &st),
            Err(_) => false,
        };
        if !seen.contains(id) && missing() {
            scan.missing.push(id.clone());
        }
    }
    Ok(Some(scan))
}

struct LocalTask {
    ctx: Arc<RootContext>,
    /// Shutdown signal, checked inside long scans so stopping never waits for them.
    stop: watch::Receiver<bool>,
    /// Paths to classify, and when.
    dirty: HashMap<PathBuf, Instant>,
    /// Items found missing, and when to believe it.
    gone: HashMap<RemoteItemId, Instant>,
    rescan: Option<Instant>,
    /// Recent deletes and how many items each covered.
    deletes: VecDeque<(Instant, usize)>,
}

/// Take what is due out of `map`.
fn take_due<K: Clone + Eq + std::hash::Hash>(map: &mut HashMap<K, Instant>) -> Vec<K> {
    let now = Instant::now();
    let due: Vec<K> = map
        .iter()
        .filter(|(_, t)| **t <= now)
        .map(|(k, _)| k.clone())
        .collect();
    for k in &due {
        map.remove(k);
    }
    due
}

impl LocalTask {
    fn mark(&mut self, p: PathBuf) {
        self.mark_in(p, self.ctx.cfg.debounce);
    }

    fn mark_in(&mut self, p: PathBuf, delay: Duration) {
        self.dirty.insert(p, Instant::now() + delay);
    }

    fn mark_gone(&mut self, id: RemoteItemId) {
        let due = Instant::now() + self.ctx.cfg.debounce * GONE_GRACE;
        self.gone.entry(id).or_insert(due);
    }

    fn next_due(&self) -> Option<Instant> {
        self.dirty
            .values()
            .chain(self.gone.values())
            .chain(&self.rescan)
            .min()
            .copied()
    }

    /// A `.holoignore` was removed or renamed away: reload its folder's rules.
    fn ignore_file_gone(&self, path: &Path) {
        if let Some(rel) = self.ctx.rel(path)
            && is_ignore_file(&rel)
        {
            let ctx = self.ctx.clone();
            let dir = rel.parent().unwrap_or_default();
            tokio::task::spawn_blocking(move || ctx.reload_ignore_file(&dir));
        }
    }

    fn on_rename(&mut self, from: &Path, to: &Path) -> anyhow::Result<()> {
        self.ignore_file_gone(from);
        let (Some(from_rel), to_rel) = (self.ctx.rel(from), self.ctx.rel(to)) else {
            self.mark(to.to_path_buf());
            return Ok(());
        };
        let Some(to_rel) = to_rel else {
            return self.on_delete(from);
        };
        if self.ctx.suppress.is_suppressed(&from_rel) || self.ctx.suppress.is_suppressed(&to_rel) {
            return Ok(());
        }
        match self.ctx.state.item_by_path(self.ctx.id(), &from_rel)? {
            None => self.mark(to.to_path_buf()),
            Some(item) if self.ctx.is_ignored(&to_rel, item.is_dir) => return self.on_delete(from),
            Some(item) => {
                ops::enqueue(
                    &self.ctx,
                    &LocalOp::Move {
                        id: item.remote_id,
                        to: to_rel,
                    },
                )?;
            }
        }
        Ok(())
    }

    fn on_delete(&mut self, path: &Path) -> anyhow::Result<()> {
        self.ignore_file_gone(path);
        let Some(rel) = self.ctx.rel(path) else {
            return Ok(());
        };
        if self.ctx.suppress.is_suppressed(&rel) {
            return Ok(());
        }
        let Some(item) = self.ctx.state.item_by_path(self.ctx.id(), &rel)? else {
            return Ok(());
        };
        self.journal_deletes(vec![(item, 1)])
    }

    /// Queue deletes, held for confirmation if there are suspiciously many.
    fn journal_deletes(&mut self, batch: Vec<(ItemRecord, usize)>) -> anyhow::Result<()> {
        let now = Instant::now();
        while self
            .deletes
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > DELETE_WINDOW)
        {
            self.deletes.pop_front();
        }
        let threshold = self.ctx.cfg.mass_delete_threshold;
        let before: usize = self.deletes.iter().map(|(_, n)| n).sum();
        // Neither again nor by way of their folder while the user hasn't confirmed them.
        let held = ops::held_deletes(&self.ctx)?;
        let mut waiting = Vec::new();
        let mut fresh = Vec::new();
        for (item, weight) in batch {
            if held.is_empty() {
                fresh.push((item, weight));
            } else if !held.covers(&self.ctx, &item)? {
                let touches = item.is_dir && held.any_in(&self.ctx, &item.rel_path)?;
                if touches { &mut waiting } else { &mut fresh }.push((item, weight));
            }
        }
        for (item, _) in waiting {
            let (id, path) = (item.remote_id, item.rel_path);
            ops::enqueue_held(
                &self.ctx,
                &LocalOp::Delete { id, path },
                "mass delete guard",
            )?;
        }
        let batch = fresh;
        let total = before + batch.iter().map(|(_, n)| n).sum::<usize>();
        for (item, weight) in batch {
            self.deletes.push_back((now, weight));
            let op = LocalOp::Delete {
                id: item.remote_id,
                path: item.rel_path,
            };
            if total > threshold {
                ops::enqueue_held(&self.ctx, &op, "mass delete guard")?;
            } else {
                ops::enqueue(&self.ctx, &op)?;
            }
        }
        if before <= threshold && total > threshold {
            tracing::warn!(
                root = self.ctx.id(),
                "more than {threshold} deletes in a minute: holding them. Review with `holo ops` and run `holo ops release` or `holo ops discard`.",
            );
        }
        Ok(())
    }

    async fn process_gone(&mut self) {
        let due = take_due(&mut self.gone);
        if due.is_empty() {
            return;
        }
        let ctx = self.ctx.clone();
        let changed: Vec<PathBuf> = self.dirty.keys().cloned().collect();
        let gone = tokio::task::spawn_blocking(move || confirm_gone(&ctx, &due, &changed)).await;
        let r = match gone {
            Ok(Ok(gone)) => {
                for id in gone.later {
                    self.mark_gone(id);
                }
                for (item, _) in &gone.items {
                    self.ignore_file_gone(&self.ctx.local(&item.rel_path));
                }
                self.journal_deletes(gone.items)
            }
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = r {
            tracing::error!(error = %e, "failed to journal local deletes");
        }
    }

    async fn process_due(&mut self) {
        let due = take_due(&mut self.dirty);
        if due.is_empty() {
            return;
        }
        let ctx = self.ctx.clone();
        let results = tokio::task::spawn_blocking(move || {
            due.into_iter()
                .map(|p| {
                    let r = classify(&ctx, &p);
                    tracing::trace!(path = %p.display(), result = ?r, "classified");
                    (p, r)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        let mut actions = Vec::new();
        for (path, result) in results {
            match result {
                Ok(a) => actions.extend(a),
                Err(e) => tracing::debug!(path = %path.display(), error = %e, "classify failed"),
            }
        }
        // Moves first: what else happens to a moved file depends on where it is.
        actions.sort_by_key(|a| !matches!(a, Classified::Move(..)));
        for a in actions {
            self.act(a);
        }
    }

    fn act(&mut self, a: Classified) {
        let ctx = &self.ctx;
        let r = match a {
            Classified::Upload(rel) => {
                ops::enqueue(ctx, &LocalOp::Upload { path: rel }).map(|_| ())
            }
            Classified::CreateFolder(rel) => {
                ops::enqueue(ctx, &LocalOp::CreateFolder { path: rel }).map(|_| ())
            }
            Classified::Defer(p) => {
                self.mark(p);
                Ok(())
            }
            Classified::AfterMove(p) => {
                self.mark_in(p, self.ctx.cfg.debounce * AFTER_MOVE);
                Ok(())
            }
            Classified::Walk(children) => {
                for c in children {
                    self.mark_in(c, Duration::ZERO);
                }
                Ok(())
            }
            Classified::Download(id, rel) => download::fetch(ctx, &id, &rel),
            Classified::Move(id, to) => ops::enqueue_found_move(ctx, &id, &to).map(|_| ()),
            Classified::Gone(id) => {
                self.mark_gone(id);
                Ok(())
            }
            Classified::Hydrate(p) => {
                let tree = ctx.tree.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = tree.hydrate(&p) {
                        tracing::warn!(path = %p.display(), error = %e, "pin: hydration failed");
                    }
                });
                Ok(())
            }
            Classified::Dehydrate(p) => {
                let tree = ctx.tree.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = tree.dehydrate(&p) {
                        tracing::debug!(path = %p.display(), error = %e, "free up space: dehydration failed");
                    }
                });
                Ok(())
            }
        };
        if let Err(e) = r {
            tracing::error!(error = %e, "failed to journal local change");
        }
    }

    /// Walk the whole root for anything the events didn't tell. With `detect_missing`,
    /// known items absent locally are treated as deleted.
    /// Abandoned (nothing journaled) if shutdown is requested meanwhile.
    async fn scan(&mut self, detect_missing: bool) {
        self.rescan = None;
        let (ctx, stop) = (self.ctx.clone(), self.stop.clone());
        let scan = tokio::task::spawn_blocking(move || scan_tree(&ctx, || *stop.borrow())).await;
        let scan = match scan.map_err(anyhow::Error::from).flatten() {
            Ok(Some(scan)) => scan,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(root = self.ctx.id(), error = %e, "local scan failed");
                return;
            }
        };
        tracing::info!(
            root = self.ctx.id(),
            changed = scan.dirty.len(),
            moved = scan.moves.len(),
            missing = scan.missing.len(),
            "local scan"
        );
        for (id, to) in scan.moves {
            self.act(Classified::Move(id, to));
        }
        for p in scan.dirty {
            self.mark(p);
        }
        if detect_missing {
            for id in scan.missing {
                self.mark_gone(id);
            }
        }
    }
}

/// Event loop for one root. Waits for `ready` (first remote pull) before the startup scan.
pub async fn run(
    ctx: Arc<RootContext>,
    mut events: mpsc::UnboundedReceiver<LocalEvent>,
    mut ready: watch::Receiver<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut task = LocalTask {
        ctx: ctx.clone(),
        stop: shutdown.clone(),
        dirty: HashMap::new(),
        gone: HashMap::new(),
        rescan: None,
        deletes: VecDeque::new(),
    };
    tokio::select! {
        _ = ready.wait_for(|r| *r) => {}
        _ = shutdown.changed() => return,
    }
    task.scan(true).await;

    // Nobody reports a mirror's deletes for sure, so its scans always look for them.
    let mirror = !ctx.tree.on_demand();
    let scan_every = || {
        let every = ctx.cfg.full_scan_interval;
        if mirror && ctx.unwatched.load(Ordering::Relaxed) {
            every.min(UNWATCHED_SCAN)
        } else {
            every
        }
    };
    let mut last_scan = Instant::now();
    loop {
        let next = task.next_due();
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { return };
                let r = match ev {
                    LocalEvent::Changed(paths) => { paths.into_iter().for_each(|p| task.mark(p)); Ok(()) }
                    LocalEvent::Renamed { from, to } => task.on_rename(&from, &to),
                    LocalEvent::Deleted { path } => task.on_delete(&path),
                    LocalEvent::WatcherStopped(e) => {
                        tracing::error!(root = ctx.id(), error = %e, "directory watcher stopped; falling back to scans");
                        ctx.unwatched.store(true, Ordering::Relaxed);
                        task.scan(mirror).await;
                        Ok(())
                    }
                    LocalEvent::Rescan => {
                        // Lost events come in bursts: one scan after the last.
                        task.rescan = Some(Instant::now() + ctx.cfg.debounce);
                        Ok(())
                    }
                };
                if let Err(e) = r { tracing::error!(error = %e, "local event handling failed"); }
            }
            _ = async { tokio::time::sleep_until(next.expect("guarded").into()).await }, if next.is_some() => {
                task.process_due().await;
                task.process_gone().await;
                if task.rescan.is_some_and(|t| t <= Instant::now()) {
                    task.scan(mirror).await;
                }
            }
            _ = tokio::time::sleep_until((last_scan + scan_every()).into()) => {
                task.scan(mirror).await;
                last_scan = Instant::now();
            }
            _ = shutdown.changed() => return,
        }
    }
}
