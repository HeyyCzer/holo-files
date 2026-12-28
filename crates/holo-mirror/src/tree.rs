//! [`LocalTree`] over ordinary files, with what Windows keeps in the placeholder coming
//! from the state store.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Seek},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use holo_core::{ContentHash, HashAlgo, RelPath, RemoteItemId, naming};
use holo_local::{LocalState, LocalTree, PinState, PlaceholderSpec, PlaceholderState};
use holo_state::{ItemRecord, LocalFile, StateError, StateStore};

use crate::{
    control,
    disk::{self, Stat},
};

type Row = (ItemRecord, LocalFile);

pub struct MirrorTree {
    root: PathBuf,
    root_id: String,
    remote_root_id: RemoteItemId,
    state: Arc<StateStore>,
    /// The folder isn't synced (yet), so there is no marker to look for.
    plain: bool,
    case_sensitive: OnceLock<bool>,
    new_file_mode: OnceLock<u32>,
    /// Held for writing while a file and its row change together. A reader in between
    /// would take a finished download for a deleted or a foreign file.
    pairing: RwLock<()>,
    /// One [`MirrorTree::settle_doubt`] at a time.
    settling: Mutex<()>,
}

/// What is on disk at a path.
enum Found {
    Entry(Stat),
    /// Nothing; `parent`: the folder it would be in exists.
    Missing {
        parent: bool,
    },
}

fn db(e: StateError) -> io::Error {
    io::Error::other(e)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn not_found(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{} doesn't exist", path.display()),
    )
}

fn occupied(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} already exists", path.display()),
    )
}

fn remote_id(identity: &[u8]) -> io::Result<RemoteItemId> {
    match std::str::from_utf8(identity) {
        Ok(id) if !id.is_empty() => Ok(RemoteItemId::new(id)),
        _ => Err(invalid("not a remote item id")),
    }
}

/// Whether `st` is the very file the row describes, wherever it is now.
fn same_file(row: &LocalFile, st: &Stat) -> bool {
    match (row.birth_ns, st.birth_ns) {
        (Some(a), Some(b)) => a == b,
        _ => st.same_content(row.size, row.mtime_ns),
    }
}

/// Whether the file is still as it was last synced.
fn is_clean(row: &LocalFile, st: &Stat) -> bool {
    st.is_dir || (row.file_id.is_some() && !row.edited && st.same_content(row.size, row.mtime_ns))
}

/// Whether the file looks clean but something happened to it: an edit that put the old
/// mtime back, or just a rename, a chmod or a tag. While a newer version is pending there
/// is nothing to compare it with any more.
fn is_doubtful(row: &LocalFile, st: &Stat) -> bool {
    !st.is_dir && !row.pending && is_clean(row, st) && row.ctime_ns != st.ctime_ns
}

/// Files the system leaves in folders the user considers empty.
fn is_junk(name: &OsStr) -> bool {
    name == ".DS_Store" || disk::is_apple_double(Path::new(name))
}

impl MirrorTree {
    pub(crate) fn new(
        root: PathBuf,
        root_id: String,
        remote_root_id: RemoteItemId,
        state: Arc<StateStore>,
    ) -> Self {
        Self {
            root,
            root_id,
            remote_root_id,
            state,
            plain: false,
            case_sensitive: OnceLock::new(),
            new_file_mode: OnceLock::new(),
            pairing: RwLock::new(()),
            settling: Mutex::new(()),
        }
    }

    /// To look at a folder that isn't a sync root; everything in it is unknown to `state`.
    pub fn plain(folder: impl Into<PathBuf>, state: Arc<StateStore>) -> Self {
        Self {
            plain: true,
            ..Self::new(folder.into(), String::new(), RemoteItemId::new(""), state)
        }
    }

    fn reading(&self) -> RwLockReadGuard<'_, ()> {
        self.pairing.read().unwrap_or_else(|p| p.into_inner())
    }

    fn writing(&self) -> RwLockWriteGuard<'_, ()> {
        self.pairing.write().unwrap_or_else(|p| p.into_inner())
    }

    fn folds_case(&self) -> bool {
        !self.case_sensitive()
    }

    // ------------------------------------------------------------------ paths

    fn rel(&self, path: &Path) -> io::Result<RelPath> {
        let rel = RelPath::from_local(&self.root, path).ok_or_else(|| {
            invalid(format!(
                "{} can't be synced: outside {} or not a valid UTF-8 name",
                path.display(),
                self.root.display()
            ))
        })?;
        let first = rel.as_str().split('/').next().unwrap_or_default();
        if self.is_control_name(first) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is reserved for Holo", path.display()),
            ));
        }
        Ok(rel)
    }

    /// [`Self::rel`], for operations that make no sense on the root itself.
    fn rel_below_root(&self, path: &Path) -> io::Result<RelPath> {
        let rel = self.rel(path)?;
        if rel.is_root() {
            return Err(invalid(format!("{} is the synced folder", path.display())));
        }
        Ok(rel)
    }

    fn is_control_name(&self, name: &str) -> bool {
        name == control::CONTROL_DIR
            // Where macOS keeps extended attributes on filesystems that have none.
            || name.strip_prefix("._") == Some(control::CONTROL_DIR)
            || (name.eq_ignore_ascii_case(control::CONTROL_DIR) && self.folds_case())
    }

    /// Same path as far as the filesystem is concerned.
    fn same_path(&self, a: &RelPath, b: &RelPath) -> bool {
        a == b || (a.key() == b.key() && self.folds_case())
    }

    /// Whether two paths that lead to the same inode are one directory entry spelled in
    /// two ways, as opposed to two hard links.
    fn same_entry(&self, a: &RelPath, b: &RelPath, st: &Stat) -> bool {
        // macOS also ignores how accents are encoded, which `key` knows nothing about.
        self.same_path(a, b) || (cfg!(target_os = "macos") && (st.is_dir || st.nlink == 1))
    }

    /// Look at the disk. Goes down one component at a time so as to never follow a
    /// symlink, not even in the middle of the path.
    fn walk(&self, rel: &RelPath) -> io::Result<Found> {
        let mut path = self.root.clone();
        if rel.is_root() {
            return match fs::metadata(&path) {
                Ok(md) => Ok(Found::Entry(Stat::new(&md, &path)?)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    Ok(Found::Missing { parent: false })
                }
                Err(e) => Err(e),
            };
        }
        let mut parts = rel.as_str().split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let last = parts.peek().is_none();
            match Stat::of(&path) {
                Ok(st) if last => return Ok(Found::Entry(st)),
                Ok(st) if st.is_dir => {}
                Ok(_) => return Ok(Found::Missing { parent: false }),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Ok(Found::Missing { parent: last });
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("a path below the root has components")
    }

    /// [`Self::walk`], but "missing" is only believed while the synced folder is there.
    fn look(&self, rel: &RelPath) -> io::Result<Found> {
        match self.walk(rel)? {
            found if self.plain => Ok(found),
            Found::Missing { .. } => {
                control::check(&self.root)?;
                // It may have been mounted between the two looks.
                self.walk(rel)
            }
            Found::Entry(st) => {
                if rel.is_root() {
                    control::check(&self.root)?;
                }
                Ok(Found::Entry(st))
            }
        }
    }

    // ------------------------------------------------------------------- rows

    /// The item that the file `st`, found at `rel`, is.
    fn linked(&self, rel: &RelPath, st: &Stat) -> io::Result<Option<Row>> {
        let mut by_inode = self
            .state
            .local_files_by_file(&self.root_id, st.ino)
            .map_err(db)?;
        by_inode.retain(|(i, _)| i.is_dir == st.is_dir);
        // If several claim it (all but one are stale), the latest is right.
        by_inode.sort_by_key(|(i, _)| (i.rel_path != *rel, std::cmp::Reverse(i.synced_at)));
        if let Some(at) = by_inode
            .iter()
            .position(|(i, _)| self.same_path(&i.rel_path, rel))
        {
            return Ok(Some(by_inode.swap_remove(at)));
        }
        for (item, row) in by_inode {
            let home = match self.walk(&item.rel_path) {
                Ok(Found::Entry(h)) => h.ino == st.ino,
                Ok(Found::Missing { .. }) => false,
                // A symlink took its place.
                Err(e) if e.kind() == io::ErrorKind::Unsupported => false,
                Err(e) => return Err(e),
            };
            // Still at home: this is a second hard link to it, a file of its own.
            let ours = if home {
                self.same_entry(&item.rel_path, rel, st)
            } else {
                same_file(&row, st)
            };
            if ours {
                return Ok(Some((item, row)));
            }
        }
        // Filesystems without stable inodes (exFAT, SMB). A folder made at another time is
        // another one: the item's may have been moved.
        Ok(self.rows_at(rel)?.into_iter().find(|(i, f)| {
            i.is_dir == st.is_dir
                && f.file_id.is_some()
                && match st.is_dir {
                    true => f.birth_ns.is_none() || st.birth_ns.is_none() || same_file(f, st),
                    false => st.same_content(f.size, f.mtime_ns),
                }
        }))
    }

    /// Items recorded at `rel` that have a row.
    fn rows_at(&self, rel: &RelPath) -> io::Result<Vec<Row>> {
        let mut rows = self
            .state
            .local_files_by_path(&self.root_id, rel)
            .map_err(db)?;
        rows.retain(|(i, _)| self.same_path(&i.rel_path, rel));
        Ok(rows)
    }

    /// The file whose download is to end up at `rel`.
    fn expected(&self, rel: &RelPath) -> io::Result<Option<Row>> {
        Ok(self
            .rows_at(rel)?
            .into_iter()
            .find(|(i, f)| f.pending && !i.is_dir))
    }

    fn set_row(&self, id: &RemoteItemId, row: &LocalFile) -> io::Result<()> {
        self.state
            .set_local_file(&self.root_id, id, row)
            .map_err(db)
    }

    fn set_expected(&self, id: &RemoteItemId) -> io::Result<()> {
        self.set_row(
            id,
            &LocalFile {
                file_id: None,
                birth_ns: None,
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
                edited: false,
                pending: true,
            },
        )
    }

    /// Find out whether a doubtful file was edited, and remember that. Reads the whole
    /// file, so nothing is locked meanwhile.
    fn settle_doubt(&self, rel: &RelPath) -> io::Result<()> {
        let _one = self.settling.lock().unwrap_or_else(|p| p.into_inner());
        let Found::Entry(st) = self.look(rel)? else {
            return Ok(());
        };
        let Some((item, row)) = self.linked(rel, &st)?.filter(|(_, r)| is_doubtful(r, &st)) else {
            return Ok(());
        };
        let path = rel.to_local(&self.root);
        // Elsewhere than recorded: being moved explains it.
        let edited = self.same_path(&item.rel_path, rel)
            && match &item.hash {
                Some(h) => holo_core::hash::hash_file(&path, h.algo)?.is_some_and(|now| now != *h),
                None => false,
            };
        let _pairing = self.writing();
        let same_row = self.state.local_file(&self.root_id, &item.remote_id);
        if same_row.map_err(db)? == Some(row) && Stat::of(&path)?.usn() == st.usn() {
            self.set_row(
                &item.remote_id,
                &LocalFile {
                    ctime_ns: st.ctime_ns,
                    edited,
                    ..row
                },
            )?;
        }
        Ok(())
    }

    /// The state of `rel`, and whether it is doubtful.
    fn snapshot(&self, rel: &RelPath) -> io::Result<(Option<LocalState>, bool)> {
        let placeholder = |in_sync, partial, outdated, identity: &str| PlaceholderState {
            in_sync,
            pin: PinState::Pinned,
            partial,
            outdated,
            identity: identity.as_bytes().to_vec(),
        };
        let st = match self.look(rel)? {
            Found::Entry(st) => st,
            Found::Missing { parent: false } => return Ok((None, false)),
            Found::Missing { parent: true } => {
                let expected = self.expected(rel)?.map(|(item, _)| LocalState {
                    is_dir: false,
                    size: item.size,
                    modified: item.modified,
                    placeholder: Some(placeholder(true, true, false, item.remote_id.as_str())),
                });
                return Ok((expected, false));
            }
        };
        let mut doubtful = false;
        let placeholder = if rel.is_root() {
            Some(placeholder(
                true,
                false,
                false,
                self.remote_root_id.as_str(),
            ))
        } else if let Some((item, row)) = self.linked(rel, &st)? {
            let (clean, pending) = (is_clean(&row, &st), row.pending && !st.is_dir);
            doubtful = is_doubtful(&row, &st);
            Some(placeholder(
                clean,
                clean && pending,
                !clean && pending,
                item.remote_id.as_str(),
            ))
        } else if self.expected(rel)?.is_some() {
            Some(placeholder(false, false, true, ""))
        } else {
            None
        };
        let state = LocalState {
            is_dir: st.is_dir,
            size: st.size,
            modified: st.modified,
            placeholder,
        };
        Ok((Some(state), doubtful))
    }

    // -------------------------------------------------------------- downloads

    /// Mode of files created the ordinary way. The umask can't be read without changing
    /// it for the whole process, so ask the filesystem.
    fn default_mode(&self) -> io::Result<u32> {
        if let Some(mode) = self.new_file_mode.get() {
            return Ok(*mode);
        }
        let probe = self.staging_file()?;
        let mode = File::create_new(&probe)
            .and_then(|f| f.metadata())
            .and_then(|md| Stat::new(&md, &probe))
            .map(|st| st.mode);
        let _ = fs::remove_file(&probe);
        Ok(*self.new_file_mode.get_or_init(|| mode.unwrap_or(0o644)))
    }

    /// Whether the file at `rel` is exactly the version of item `id` we last synced, so
    /// that nothing is lost by replacing it.
    fn replaceable(&self, rel: &RelPath, st: &Stat, id: &RemoteItemId) -> io::Result<bool> {
        Ok(!st.is_dir
            && self
                .linked(rel, st)?
                .is_some_and(|(item, row)| item.remote_id == *id && is_clean(&row, st)))
    }

    /// Move the finished download `from` to `path` and record it.
    /// Create the folder `path`. The user may rename it at once and put something else in
    /// its place, so it is looked at before anyone else can see it.
    fn make_dir(&self, path: &Path) -> io::Result<Stat> {
        let new = self.staging_file()?;
        fs::create_dir(&new)?;
        let made = Stat::of(&new).and_then(|made| {
            disk::rename_noreplace(&new, path)?;
            Ok(made)
        });
        if made.is_err() {
            let _ = fs::remove_dir(&new);
        }
        match made {
            // Another filesystem is mounted inside the synced folder.
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                fs::create_dir(path)?;
                Stat::of(path)
            }
            // Some filesystems (exFAT) renumber files when they move.
            Ok(made) => Ok(match Stat::of(path) {
                Ok(now) if now.is_dir && now.birth_ns == made.birth_ns => now,
                _ => made,
            }),
            Err(e) => Err(e),
        }
    }

    fn place(&self, from: &Path, path: &Path, rel: &RelPath, id: &RemoteItemId) -> io::Result<()> {
        let _pairing = self.writing();
        // Taken before anyone else can see the file: an edit made right after the rename
        // must not be recorded as the synced version.
        let finished = Stat::of(from)?;
        match self.look(rel)? {
            Found::Missing { parent: false } => return Err(not_found(path)),
            Found::Missing { parent: true } => disk::rename_noreplace(from, path)?,
            Found::Entry(st) if self.replaceable(rel, &st, id)? => replace(from, path, &st)?,
            Found::Entry(_) => return Err(occupied(path)),
        }
        // Before the row: a row without its file reads as "deleted by the user".
        if let Some(parent) = path.parent() {
            disk::sync_dir(parent);
        }
        let placed = match Stat::of(path) {
            // Some filesystems (exFAT) renumber files when they move.
            Ok(st) if !st.is_dir && st.same_content(finished.size, finished.mtime_ns) => st,
            _ => finished,
        };
        self.set_row(id, &placed.to_row(false))
    }
}

impl LocalTree for MirrorTree {
    fn on_demand(&self) -> bool {
        false
    }

    fn case_sensitive(&self) -> bool {
        if let Some(known) = self.case_sensitive.get() {
            return *known;
        }
        let lower = fs::symlink_metadata(self.root.join(control::CONTROL_DIR));
        let upper = fs::symlink_metadata(self.root.join(control::CONTROL_DIR.to_uppercase()));
        let detected = match (lower, upper) {
            (Ok(a), Ok(b)) => {
                use std::os::unix::fs::MetadataExt;
                (a.dev(), a.ino()) != (b.dev(), b.ino())
            }
            (Ok(_), Err(e)) if e.kind() == io::ErrorKind::NotFound => true,
            // Not mounted right now: ask again next time.
            _ => return !cfg!(target_vendor = "apple"),
        };
        *self.case_sensitive.get_or_init(|| detected)
    }

    fn state(&self, path: &Path) -> io::Result<Option<LocalState>> {
        let rel = self.rel(path)?;
        let look = || {
            let _pairing = self.reading();
            self.snapshot(&rel)
        };
        match look()? {
            (_, true) => {
                self.settle_doubt(&rel)?;
                Ok(look()?.0)
            }
            (state, false) => Ok(state),
        }
    }

    fn create_placeholder(
        &self,
        parent: &Path,
        name: &str,
        spec: &PlaceholderSpec,
    ) -> io::Result<()> {
        if name.is_empty() || name.contains('/') {
            return Err(invalid(format!("'{name}' is not a file name")));
        }
        let path = parent.join(name);
        let rel = self.rel_below_root(&path)?;
        let id = remote_id(&spec.identity)?;
        let _pairing = self.writing();
        control::check(&self.root)?;
        match self.look(&rel)? {
            Found::Entry(_) => return Err(occupied(&path)),
            Found::Missing { parent: false } => return Err(not_found(parent)),
            Found::Missing { parent: true } => {}
        }
        if spec.is_dir {
            let made = self.make_dir(&path)?;
            // Before the row: a row without its folder reads as "deleted by the user".
            disk::sync_dir(parent);
            self.set_row(&id, &made.to_row(false))
        } else {
            self.set_expected(&id)
        }
    }

    fn update_placeholder(
        &self,
        path: &Path,
        spec: &PlaceholderSpec,
        dehydrate: bool,
    ) -> io::Result<bool> {
        let rel = self.rel_below_root(path)?;
        let id = remote_id(&spec.identity)?;
        let _pairing = self.writing();
        let row = match self.look(&rel)? {
            Found::Entry(st) => self.linked(&rel, &st)?,
            Found::Missing { parent: true } => self.expected(&rel)?,
            Found::Missing { parent: false } => None,
        };
        let Some((_, row)) = row.filter(|(item, _)| item.remote_id == id) else {
            return Err(invalid(format!(
                "{} is not the synced item it was expected to be",
                path.display()
            )));
        };
        if spec.is_dir || !dehydrate {
            return Ok(false);
        }
        // The fingerprint stays, to tell later whether the old version was edited.
        self.set_row(
            &id,
            &LocalFile {
                pending: true,
                ..row
            },
        )?;
        Ok(true)
    }

    fn mark_synced(
        &self,
        path: &Path,
        identity: &[u8],
        expected_usn: Option<i64>,
    ) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        let id = remote_id(identity)?;
        let _pairing = self.writing();
        let Found::Entry(st) = self.look(&rel)? else {
            return Err(not_found(path));
        };
        if expected_usn.is_some_and(|usn| usn != st.usn()) {
            return Err(io::Error::other(format!(
                "{} changed in the meantime",
                path.display()
            )));
        }
        self.set_row(&id, &st.to_row(false))
    }

    fn mark_edited(&self, path: &Path, identity: &[u8]) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        let id = remote_id(identity)?;
        let _pairing = self.writing();
        let Found::Entry(st) = self.look(&rel)? else {
            return Err(not_found(path));
        };
        let row = LocalFile {
            edited: true,
            ..st.to_row(false)
        };
        self.set_row(&id, &row)
    }

    fn detach(&self, path: &Path) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        let _pairing = self.writing();
        let Found::Entry(st) = self.look(&rel)? else {
            return Ok(());
        };
        match self.linked(&rel, &st)? {
            None => Ok(()),
            // Only this old version is given up: the newer one must still be downloaded,
            // or the item would look deleted.
            Some((item, row)) if row.pending => self.set_expected(&item.remote_id),
            Some((item, _)) => self
                .state
                .delete_local_file(&self.root_id, &item.remote_id)
                .map_err(db),
        }
    }

    fn usn(&self, path: &Path) -> io::Result<Option<i64>> {
        match self.look(&self.rel(path)?)? {
            Found::Entry(st) => Ok(Some(st.usn())),
            Found::Missing { .. } => Err(not_found(path)),
        }
    }

    fn set_pin(&self, _path: &Path, _pin: PinState) -> io::Result<()> {
        Err(always_local())
    }
    fn hydrate(&self, _path: &Path) -> io::Result<()> {
        Err(always_local())
    }
    fn dehydrate(&self, _path: &Path) -> io::Result<()> {
        Err(always_local())
    }

    fn hash(&self, path: &Path, algo: HashAlgo) -> io::Result<Option<ContentHash>> {
        match self.state(path)? {
            Some(st) if !st.is_dir && !st.placeholder.as_ref().is_some_and(|p| p.partial) => {
                holo_core::hash::hash_file(path, algo)
            }
            _ => Ok(None),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (from_rel, to_rel) = (self.rel_below_root(from)?, self.rel_below_root(to)?);
        control::check(&self.root)?;
        let st = match self.look(&from_rel)? {
            Found::Entry(st) => st,
            Found::Missing { parent: true } if self.expected(&from_rel)?.is_some() => {
                return Ok(());
            }
            Found::Missing { .. } => return Err(not_found(from)),
        };
        match self.look(&to_rel)? {
            Found::Missing { parent: true } => disk::rename_noreplace(from, to)?,
            Found::Missing { parent: false } => return Err(not_found(to)),
            // Only the spelling changes ("a.txt" to "A.txt").
            Found::Entry(t)
                if (t.dev, t.ino) == (st.dev, st.ino)
                    && self.same_entry(&from_rel, &to_rel, &st) =>
            {
                fs::rename(from, to)?
            }
            Found::Entry(_) => return Err(occupied(to)),
        }
        // Undone by a power cut, it would read as the user moving it back.
        for dir in [to.parent(), from.parent()].into_iter().flatten() {
            disk::sync_dir(dir);
        }
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        control::check(&self.root)?;
        match self.look(&rel)? {
            Found::Entry(_) => fs::remove_file(path),
            Found::Missing { .. } => Ok(()),
        }
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        control::check(&self.root)?;
        if let Found::Missing { .. } = self.look(&rel)? {
            return Ok(());
        }
        match fs::remove_dir(path) {
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
                let mut junk = Vec::new();
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    if !is_junk(&entry.file_name()) || entry.file_type()?.is_dir() {
                        return Err(e);
                    }
                    junk.push(entry.path());
                }
                for p in junk {
                    match fs::remove_file(&p) {
                        // macOS drops a `._x` by itself along with its `x`.
                        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                        _ => {}
                    }
                }
                fs::remove_dir(path)
            }
            r => r,
        }
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<String>> {
        let rel = self.rel(path)?;
        let _pairing = self.reading();
        if let Found::Missing { .. } = self.look(&rel)? {
            return Err(not_found(path));
        }
        let mut names = Vec::new();
        let mut on_disk = HashSet::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                tracing::debug!(path = %entry.path().display(), "skipped: name isn't valid UTF-8");
                continue;
            };
            if rel.is_root() && self.is_control_name(&name) {
                continue;
            }
            on_disk.insert(self.name_key(&name));
            let ft = entry.file_type()?;
            if ft.is_file() || ft.is_dir() {
                names.push(name);
            } else {
                tracing::debug!(path = %entry.path().display(), "skipped: not a file or folder");
            }
        }

        let folder = if rel.is_root() {
            Some(self.remote_root_id.clone())
        } else {
            self.state
                .item_by_path(&self.root_id, &rel)
                .map_err(db)?
                .filter(|i| i.is_dir && self.same_path(&i.rel_path, &rel))
                .map(|i| i.remote_id)
        };
        if let Some(folder) = folder {
            let expected = self
                .state
                .pending_children(&self.root_id, &folder)
                .map_err(db)?;
            for (item, _) in expected {
                let name = item.rel_path.name();
                if !item.is_dir
                    && item
                        .rel_path
                        .parent()
                        .is_some_and(|p| self.same_path(&p, &rel))
                    && on_disk.insert(self.name_key(name))
                {
                    names.push(name.to_owned());
                }
            }
        }
        Ok(names)
    }

    fn trash(&self, path: &Path, trash_dir: &Path) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        control::check(&self.root)?;
        if let Found::Missing { .. } = self.look(&rel)? {
            return Ok(());
        }
        fs::create_dir_all(trash_dir)?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        match into_trash(path, trash_dir, &stamp, rel.name()) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                disk::move_by_copy(path, &hidden_tmp(trash_dir), |copy| {
                    into_trash(copy, trash_dir, &stamp, rel.name())?;
                    disk::sync_dir(trash_dir);
                    Ok(())
                })
            }
            r => r,
        }
    }

    fn read_text(&self, path: &Path) -> io::Result<Option<String>> {
        if let Found::Missing { .. } = self.look(&self.rel(path)?)? {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&fs::read(path)?).into_owned()))
    }

    /// There are no mandatory locks to ask about.
    fn in_use(&self, _path: &Path) -> io::Result<bool> {
        Ok(false)
    }

    fn was_here(&self, id: &RemoteItemId) -> io::Result<bool> {
        let row = self.state.local_file(&self.root_id, id).map_err(db)?;
        Ok(row.is_some_and(|r| r.file_id.is_some()))
    }

    fn awaits_download(&self, id: &RemoteItemId) -> io::Result<bool> {
        let row = self.state.local_file(&self.root_id, id).map_err(db)?;
        Ok(row.is_some_and(|r| r.pending))
    }

    fn staging_file(&self) -> io::Result<PathBuf> {
        control::check(&self.root)?;
        let dir = control::tmp_dir(&self.root);
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        Ok(dir.join(uuid::Uuid::new_v4().simple().to_string()))
    }

    fn commit_download(
        &self,
        staged: &Path,
        path: &Path,
        spec: &PlaceholderSpec,
    ) -> io::Result<()> {
        let rel = self.rel_below_root(path)?;
        let id = remote_id(&spec.identity)?;
        control::check(&self.root)?;
        let mode = {
            let _pairing = self.reading();
            match self.look(&rel)? {
                Found::Missing { parent: false } => return Err(not_found(path)),
                Found::Missing { parent: true } => self.default_mode()?,
                Found::Entry(st) if self.replaceable(&rel, &st, &id)? => st.mode,
                Found::Entry(_) => return Err(occupied(path)),
            }
        };
        let mut content = File::open(staged)?;
        if !content.metadata()?.is_file() {
            return Err(invalid(format!("{} is not a file", staged.display())));
        }
        disk::finish(&content, mode, spec.modified)?;
        match self.place(staged, path, &rel, &id) {
            // Another filesystem is mounted inside the synced folder.
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
            r => return r,
        }
        let sibling = hidden_tmp(path.parent().unwrap_or(&self.root));
        let mut copy = || {
            content.rewind()?;
            let mut to = File::create_new(&sibling)?;
            io::copy(&mut content, &mut to)?;
            disk::finish(&to, mode, spec.modified)?;
            self.place(&sibling, path, &rel, &id)
        };
        copy().inspect_err(|_| {
            let _ = fs::remove_file(&sibling);
        })?;
        let _ = fs::remove_file(staged);
        Ok(())
    }
}

impl MirrorTree {
    fn name_key(&self, name: &str) -> String {
        if self.folds_case() {
            name.to_lowercase()
        } else {
            name.to_owned()
        }
    }
}

fn always_local() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "files are always kept on this device on macOS and Linux",
    )
}

/// Put `from` in the place of `path`, which was `before` when we last looked, unless it
/// was written to since.
pub(crate) fn replace(from: &Path, path: &Path, before: &Stat) -> io::Result<()> {
    if disk::exchange(from, path)? {
        if Stat::of(from).is_ok_and(|old| old.unwritten_since(before)) {
            let _ = fs::remove_file(from);
            return Ok(());
        }
        disk::exchange(from, path)?;
        return Err(occupied(path));
    }
    if !Stat::of(path)?.unwritten_since(before) {
        return Err(occupied(path));
    }
    fs::rename(from, path)
}

/// Name for a copy in progress; the suffix keeps it from being synced.
fn hidden_tmp(dir: &Path) -> PathBuf {
    dir.join(format!(".{}.holo-tmp", uuid::Uuid::new_v4().simple()))
}

/// Rename into the trash under the first free name.
fn into_trash(path: &Path, trash_dir: &Path, stamp: &str, name: &str) -> io::Result<()> {
    let mut n = 1;
    loop {
        let name = match n {
            1 => format!("{stamp} {name}"),
            _ => format!("{stamp}-{n} {name}"),
        };
        // Also shortens names that no longer fit with the stamp.
        match disk::rename_noreplace(path, &trash_dir.join(naming::local_name(&name))) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            r => return r,
        }
    }
}
