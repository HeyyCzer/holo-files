use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicBool, AtomicU32},
    },
    time::{Duration, Instant},
};

use holo_core::{
    CloudProvider, RelPath, RemoteItemId,
    ignore_rules::{IGNORE_FILE, IgnoreRules},
};
use holo_local::{LocalEvent, LocalTree};
use holo_state::{NewActivity, RootRecord, StateStore};
use tokio::sync::{Notify, mpsc};

use crate::{EngineConfig, ops::LocalOp, remote::Relist};

/// Everything a root's tasks share.
pub struct RootContext {
    pub root: RootRecord,
    pub local_root: PathBuf,
    pub provider: Arc<dyn CloudProvider>,
    pub state: Arc<StateStore>,
    pub tree: Arc<dyn LocalTree>,
    /// Replaced as a whole when a `.holoignore` changes (see `reload_ignore_file`).
    pub ignore: RwLock<Arc<IgnoreRules>>,
    pub cfg: EngineConfig,
    pub suppress: Suppressor,
    /// Wake the remote poller early (e.g. after a conflict).
    pub wake_remote: Notify,
    /// Wake the op executor (new op enqueued).
    pub wake_ops: Notify,
    pub events: mpsc::UnboundedSender<LocalEvent>,
    /// Consecutive failed remote applies (see `remote::pull`).
    pub pull_failures: AtomicU32,
    /// Serializes remote folder creation so parallel ops don't race to create
    /// the same parent.
    pub dir_lock: tokio::sync::Mutex<()>,
    /// Held while cloud changes or a finished download touch the tree, so neither sees
    /// the other half done.
    pub tree_lock: Mutex<()>,
    /// The backend can't report changes any more (see `RootHandle::keep_connected`).
    pub unwatched: AtomicBool,
    /// The root is shutting down: leave what is left for next time.
    pub stopping: AtomicBool,
    /// How often each path's name was found taken by something in the cloud that we don't
    /// know (see `ops::name_taken`).
    pub name_conflicts: Mutex<HashMap<String, u32>>,
    /// Folder and name of what is being uploaded.
    pub uploading: Mutex<HashSet<(RemoteItemId, String)>>,
    /// How busy the PC is, for adaptive concurrency (`None`: unknown).
    pub load: Option<Arc<dyn crate::adaptive::LoadProbe>>,
}

impl RootContext {
    pub fn id(&self) -> &str {
        &self.root.id
    }

    pub fn remote_root(&self) -> &RemoteItemId {
        &self.root.remote_root_id
    }

    /// Add to the "recent activity" list (best effort: never fails the sync).
    pub fn activity(&self, a: NewActivity<'_>) {
        if let Err(e) = self.state.add_activity(self.id(), &a) {
            tracing::debug!(root = self.id(), error = %e, "recording activity failed");
        }
    }

    pub fn local(&self, rel: &RelPath) -> PathBuf {
        rel.to_local(&self.local_root)
    }

    pub fn rel(&self, path: &Path) -> Option<RelPath> {
        RelPath::from_local(&self.local_root, path)
    }

    /// Sync paused by the user (`holo pause` / tray). Hydration keeps working.
    pub fn paused(&self) -> bool {
        is_paused(&self.state)
    }

    pub fn lock_tree(&self) -> MutexGuard<'_, ()> {
        self.tree_lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Current ignore rules.
    pub fn ignore_rules(&self) -> Arc<IgnoreRules> {
        self.ignore
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn is_ignored(&self, rel: &RelPath, is_dir: bool) -> bool {
        self.ignore_rules().is_ignored(rel, is_dir)
    }

    /// Re-read `<dir>/.holoignore` (blocking; may hydrate it) and, if the rules
    /// changed, drop queued ops for paths that are now ignored and look for what no
    /// longer is.
    pub fn reload_ignore_file(&self, dir: &RelPath) {
        if self.load_ignore_file(dir) && self.note_ignore_rules() {
            let _ = self.events.send(LocalEvent::Rescan);
        }
    }

    /// Returns whether rules were (re)loaded.
    fn load_ignore_file(&self, dir: &RelPath) -> bool {
        let file = self.local(&dir.join(IGNORE_FILE));
        let text = match self.tree.read_text(&file) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(file = %file.display(), error = %e, "can't read ignore file");
                return false;
            }
        };
        {
            let mut cur = self.ignore.write().unwrap_or_else(|p| p.into_inner());
            let mut rules = (**cur).clone();
            match &text {
                Some(t) => {
                    if let Err(e) = rules.set_file(dir, t) {
                        tracing::warn!(file = %file.display(), error = %e, "invalid ignore file; keeping the previous rules");
                        return false;
                    }
                }
                None => {
                    if !rules.remove_file(dir) {
                        return false;
                    }
                }
            }
            *cur = Arc::new(rules);
        }
        tracing::info!(root = self.id(), file = %file.display(), removed = text.is_none(), "ignore rules reloaded");
        self.drop_ignored_ops();
        true
    }

    /// Remember the current rules. If they are more lenient than the last ones, even those
    /// of an earlier run, the cloud has to be listed again: its change feed won't repeat
    /// what was skipped. Returns whether that is so.
    fn note_ignore_rules(&self) -> bool {
        let rules = self.ignore_rules();
        let key = format!("ignore/{}", self.id());
        let old = self.state.kv_get(&key).ok().flatten();
        let old = old.and_then(|j| serde_json::from_str(&j).ok());
        let now = rules.texts();
        if old.as_ref() == Some(&now) {
            return false;
        }
        let relaxed = old.is_some_and(|old| rules.relaxed_since(&old));
        let noted = || -> anyhow::Result<()> {
            if relaxed {
                Relist::now(self)?;
            }
            Ok(self.state.kv_set(&key, &serde_json::to_string(&now)?)?)
        };
        if let Err(e) = noted() {
            tracing::warn!(root = self.id(), error = %e, "ignore rules not recorded");
        }
        relaxed
    }

    /// Load every `.holoignore` the state store knows about (blocking). The root's
    /// file is read at startup; nested ones are found here and by local scans.
    pub fn load_known_ignore_files(&self) {
        let Ok(items) = self.state.all_items(self.id()) else {
            return;
        };
        for item in items {
            if !item.is_dir
                && item.rel_path.name().eq_ignore_ascii_case(IGNORE_FILE)
                && let Some(dir) = item.rel_path.parent()
                && !dir.is_root()
            {
                self.load_ignore_file(&dir);
            }
        }
        self.note_ignore_rules();
    }

    /// Forget journaled uploads/folder creations whose path is now ignored.
    pub fn drop_ignored_ops(&self) {
        let Ok(ops) = self.state.ops(Some(self.id())) else {
            return;
        };
        let rules = self.ignore_rules();
        let mut dropped = 0;
        for rec in ops {
            let Ok(op) = serde_json::from_str::<LocalOp>(&rec.payload) else {
                continue;
            };
            let ignored = match &op {
                LocalOp::CreateFolder { path } => rules.is_ignored(path, true),
                LocalOp::Upload { path } => {
                    let is_dir =
                        matches!(self.tree.state(&self.local(path)), Ok(Some(st)) if st.is_dir);
                    rules.is_ignored(path, is_dir)
                }
                LocalOp::Download { .. } | LocalOp::Move { .. } | LocalOp::Delete { .. } => false,
            };
            if ignored && self.state.complete_op(rec.id).is_ok() {
                dropped += 1;
            }
        }
        if dropped > 0 {
            tracing::info!(
                root = self.id(),
                dropped,
                "dropped queued ops for newly ignored paths"
            );
        }
    }
}

/// kv key: "1" while sync is paused (all roots).
pub const PAUSED_KEY: &str = "paused";

pub fn is_paused(state: &StateStore) -> bool {
    state.kv_get(PAUSED_KEY).ok().flatten().as_deref() == Some("1")
}

pub fn set_paused(state: &StateStore, paused: bool) -> holo_state::StateResult<()> {
    state.kv_set(PAUSED_KEY, if paused { "1" } else { "0" })
}

/// Whether `rel` is a `.holoignore` file name.
pub fn is_ignore_file(rel: &RelPath) -> bool {
    !rel.is_root() && rel.name().eq_ignore_ascii_case(IGNORE_FILE)
}

/// Paths the engine itself is changing. Filesystem notifications for them are ignored
/// for a short while, so we never echo our own writes back to the cloud.
#[derive(Default)]
pub struct Suppressor {
    entries: Mutex<HashMap<String, Instant>>,
}

const SUPPRESS_FOR: Duration = Duration::from_secs(5);

impl Suppressor {
    pub fn add(&self, rel: &RelPath) {
        let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        m.insert(rel.key(), Instant::now() + SUPPRESS_FOR);
    }

    pub fn is_suppressed(&self, rel: &RelPath) -> bool {
        let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        m.retain(|_, until| *until > now);
        m.contains_key(&rel.key())
    }
}
