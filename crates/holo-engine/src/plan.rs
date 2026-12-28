//! Pure planning of remote → local changes. No I/O: given the last-synced state and a
//! batch of remote changes, decide what has to happen locally and in which order.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use holo_core::{RelPath, RemoteItem, RemoteItemId, ignore_rules::IgnoreRules, naming};
use holo_state::ItemRecord;

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteAction {
    /// New remote item → create a placeholder.
    Create { item: RemoteItem, path: RelPath },
    /// Known item changed: moved/renamed (`from != to`) and/or new content.
    Change {
        item: RemoteItem,
        from: RelPath,
        to: RelPath,
        content: bool,
    },
    /// Gone remotely (deleted, or moved out of this root).
    Delete {
        id: RemoteItemId,
        path: RelPath,
        is_dir: bool,
    },
    /// Became ignored: stop tracking, leave local files alone.
    Forget { id: RemoteItemId },
}

impl RemoteAction {
    fn sort_key(&self) -> (u8, isize, u8) {
        match self {
            // Creates/changes shallow-first so parents exist before children; changes
            // first, so a renamed item is out of the way of a new one with its old name.
            Self::Change { to, .. } => (0, to.depth() as isize, 0),
            Self::Create { path, .. } => (0, path.depth() as isize, 1),
            // Deletes deepest-first.
            Self::Delete { path, .. } => (1, -(path.depth() as isize), 0),
            Self::Forget { .. } => (2, 0, 0),
        }
    }
}

struct Node<'a> {
    parent: Option<&'a RemoteItemId>,
    /// Name on this machine.
    name: Cow<'a, str>,
}

type View<'a> = HashMap<&'a RemoteItemId, Node<'a>>;

/// The remote tree after applying a batch, with every item's local name.
///
/// Local names differ from remote ones when those aren't valid here, or when siblings
/// would collide (Google Drive allows equal names; ours are case-insensitive). An item
/// whose remote name and parent didn't change always keeps the local name it has.
/// `full`: known items missing from `latest` are gone.
fn view_after<'a>(
    known: &'a HashMap<RemoteItemId, ItemRecord>,
    latest: &HashMap<&'a RemoteItemId, &'a RemoteItem>,
    full: bool,
) -> View<'a> {
    let mut view: View<'a> = HashMap::with_capacity(known.len() + latest.len());
    let mut renamed: Vec<&'a RemoteItem> = Vec::new();
    for r in known.values() {
        let keeps_name = match latest.get(&r.remote_id) {
            None if full => continue,
            None => true,
            Some(i) if i.deleted => continue,
            Some(i) => i.name == r.name && i.parent_id == r.parent_id,
        };
        if keeps_name {
            view.insert(
                &r.remote_id,
                Node {
                    parent: r.parent_id.as_ref(),
                    name: Cow::Borrowed(r.rel_path.name()),
                },
            );
        }
    }
    for (id, item) in latest {
        if !item.deleted && !view.contains_key(id) {
            renamed.push(item);
        }
    }
    renamed.sort_by(|a, b| a.id.cmp(&b.id));

    let parents: HashSet<_> = renamed
        .iter()
        .filter_map(|i| i.parent_id.as_ref())
        .collect();
    let mut taken: HashSet<(&RemoteItemId, String)> = view
        .values()
        .filter_map(|n| Some((n.parent?, &n.name)))
        .filter(|(p, _)| parents.contains(p))
        .map(|(p, name)| (p, naming::name_key(name)))
        .collect();
    for item in renamed {
        let mut name = naming::local_name(&item.name);
        if let Some(p) = &item.parent_id
            && !taken.insert((p, naming::name_key(&name)))
        {
            name = naming::duplicate_name(&name, item.id.as_str());
            taken.insert((p, naming::name_key(&name)));
        }
        view.insert(
            &item.id,
            Node {
                parent: item.parent_id.as_ref(),
                name: Cow::Owned(name),
            },
        );
    }
    view
}

/// Last occurrence of an id wins.
fn latest_of(changes: &[RemoteItem]) -> HashMap<&RemoteItemId, &RemoteItem> {
    changes.iter().map(|c| (&c.id, c)).collect()
}

/// Folders of `changes` that are new inside the root, topmost only. Their contents may
/// not be in `changes`: a drive-wide feed reports a folder moved (or restored) into the
/// root, but not what is in it. `listed`: how many of `changes`, from the start, are a
/// complete listing. The contents of the folders in it are in it, too.
pub fn new_folders(
    root_id: &RemoteItemId,
    known: &HashMap<RemoteItemId, ItemRecord>,
    changes: &[RemoteItem],
    listed: Option<usize>,
    ignore: &IgnoreRules,
) -> Vec<RemoteItemId> {
    let latest = latest_of(changes);
    let view = view_after(known, &latest, false);
    let mut cache = HashMap::new();
    let listed: Option<HashSet<_>> = listed.map(|n| changes[..n].iter().map(|c| &c.id).collect());
    let is_new = |id: &RemoteItemId| {
        id != root_id
            && match &listed {
                // Not even a known one: it may have moved from where the listing hadn't
                // been yet to where it had.
                Some(listed) => !listed.contains(id),
                None => !known.contains_key(id),
            }
    };
    let mut out: Vec<RemoteItemId> = latest
        .values()
        .filter(|i| i.is_dir() && !i.deleted && is_new(&i.id))
        .filter(|i| !i.parent_id.as_ref().is_some_and(is_new))
        .filter(|i| {
            path_of(&i.id, root_id, &view, &mut cache).is_some_and(|p| !ignore.is_ignored(&p, true))
        })
        .map(|i| i.id.clone())
        .collect();
    out.sort();
    out
}

/// `known`: last-synced items of the root. `changes`: remote items from the change
/// feed (may contain duplicates, items outside the root and the root itself).
/// `full`: `changes` is a complete enumeration, so known items missing from it are gone.
pub fn plan(
    root_id: &RemoteItemId,
    known: &HashMap<RemoteItemId, ItemRecord>,
    changes: &[RemoteItem],
    full: bool,
    ignore: &IgnoreRules,
) -> Vec<RemoteAction> {
    let latest = latest_of(changes);
    let view = view_after(known, &latest, full);

    let mut cache: HashMap<RemoteItemId, Option<RelPath>> = HashMap::new();
    let mut actions = Vec::new();

    for (id, item) in &latest {
        if *id == root_id {
            continue;
        }
        let old = known.get(*id);
        let new_path = if item.deleted {
            None
        } else {
            path_of(id, root_id, &view, &mut cache)
        };

        match (old, new_path) {
            (Some(old), None) => actions.push(RemoteAction::Delete {
                id: old.remote_id.clone(),
                path: old.rel_path.clone(),
                is_dir: old.is_dir,
            }),
            (None, None) => {}
            (old, Some(path)) if ignore.is_ignored(&path, item.is_dir()) => {
                if old.is_some() {
                    actions.push(RemoteAction::Forget {
                        id: item.id.clone(),
                    });
                }
            }
            (None, Some(path)) => actions.push(RemoteAction::Create {
                item: (*item).clone(),
                path,
            }),
            (Some(old), Some(to)) => {
                let content = old.to_remote().content_differs(item);
                let moved = old.rel_path != to;
                if moved || content || old.etag != item.etag {
                    actions.push(RemoteAction::Change {
                        item: (*item).clone(),
                        from: old.rel_path.clone(),
                        to,
                        content,
                    });
                }
            }
        }
    }

    if full {
        let seen: HashSet<&RemoteItemId> = latest.keys().copied().collect();
        for r in known.values().filter(|r| !seen.contains(&r.remote_id)) {
            actions.push(RemoteAction::Delete {
                id: r.remote_id.clone(),
                path: r.rel_path.clone(),
                is_dir: r.is_dir,
            });
        }
    }

    // A deleted folder implies its descendants; drop redundant child deletes.
    let deleted_dirs: Vec<RelPath> = actions
        .iter()
        .filter_map(|a| match a {
            RemoteAction::Delete {
                path, is_dir: true, ..
            } => Some(path.clone()),
            _ => None,
        })
        .collect();
    actions.retain(|a| match a {
        RemoteAction::Delete { path, .. } => !deleted_dirs
            .iter()
            .any(|d| d != path && path.starts_with(d)),
        _ => true,
    });

    actions.sort_by_key(RemoteAction::sort_key);
    actions
}

fn path_of(
    id: &RemoteItemId,
    root_id: &RemoteItemId,
    view: &View<'_>,
    cache: &mut HashMap<RemoteItemId, Option<RelPath>>,
) -> Option<RelPath> {
    if id == root_id {
        return Some(RelPath::root());
    }
    if let Some(p) = cache.get(id) {
        return p.clone();
    }
    // Iterative walk up (guards against cycles in inconsistent batches).
    let mut chain = Vec::new();
    let mut cur = id;
    let base = loop {
        if cur == root_id {
            break Some(RelPath::root());
        }
        if let Some(p) = cache.get(cur) {
            break p.clone();
        }
        if chain.len() > 256 {
            break None;
        }
        match view.get(cur) {
            Some(node) => {
                chain.push((cur, node.name.as_ref()));
                match node.parent {
                    Some(p) => cur = p,
                    None => break None,
                }
            }
            None => break None,
        }
    };
    let mut path = base;
    for (cid, name) in chain.into_iter().rev() {
        path = path.map(|p| p.join(name));
        cache.insert(cid.clone(), path.clone());
    }
    path
}
