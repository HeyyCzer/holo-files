use std::{
    io,
    path::{Path, PathBuf},
};

use holo_core::{ContentHash, HashAlgo, RemoteItemId};

use crate::{LocalState, PinState, PlaceholderSpec};

/// Blocking filesystem operations the engine needs. Call from `spawn_blocking`.
pub trait LocalTree: Send + Sync + 'static {
    /// Whether a file can sit in the tree without its content until an app opens it.
    ///
    /// `false` (a mirror): every file is kept fully on disk. The engine downloads
    /// `partial` files through its journal ([`LocalTree::staging_file`] +
    /// [`LocalTree::commit_download`]), and events are only hints: a rename or delete
    /// arrives as `Changed` and is inferred from identities.
    fn on_demand(&self) -> bool {
        true
    }
    /// Whether `a.txt` and `A.txt` can coexist.
    fn case_sensitive(&self) -> bool {
        false
    }

    /// `None` if nothing is there. An error means "can't tell" (drive unmounted,
    /// symlink, no permission) and must never be taken for a deletion.
    fn state(&self, path: &Path) -> io::Result<Option<LocalState>>;
    /// Create a dehydrated, in-sync placeholder `parent/name`. In a mirror, folders are
    /// created and files only become *expected* until their download is committed.
    fn create_placeholder(
        &self,
        parent: &Path,
        name: &str,
        spec: &PlaceholderSpec,
    ) -> io::Result<()>;
    /// Returns `true` if the content must be fetched again right away (pinned file, or
    /// any file in a mirror).
    fn update_placeholder(
        &self,
        path: &Path,
        spec: &PlaceholderSpec,
        dehydrate: bool,
    ) -> io::Result<bool>;
    /// Record that the content on disk is what the cloud has. Fails if the file changed
    /// since `expected_usn`.
    fn mark_synced(
        &self,
        path: &Path,
        identity: &[u8],
        expected_usn: Option<i64>,
    ) -> io::Result<()>;
    /// Mirrors: record that the file is item `identity`, but was edited since the cloud
    /// got it.
    fn mark_edited(&self, _path: &Path, _identity: &[u8]) -> io::Result<()> {
        Ok(())
    }
    /// Strip the remote identity so the item is treated as a new local item.
    fn detach(&self, path: &Path) -> io::Result<()>;
    /// A number that changes whenever the file does.
    fn usn(&self, path: &Path) -> io::Result<Option<i64>>;
    fn set_pin(&self, path: &Path, pin: PinState) -> io::Result<()>;
    fn hydrate(&self, path: &Path) -> io::Result<()>;
    fn dehydrate(&self, path: &Path) -> io::Result<()>;
    /// Hash a fully local file. Must never hydrate.
    fn hash(&self, path: &Path, algo: HashAlgo) -> io::Result<Option<ContentHash>>;

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// Remove an empty directory.
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Names of direct children.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<String>>;
    /// Move content to the holo trash (outside the sync root) instead of deleting it.
    fn trash(&self, path: &Path, trash_dir: &Path) -> io::Result<()>;
    /// Contents of a small text file (`None` if missing). May hydrate a placeholder.
    fn read_text(&self, path: &Path) -> io::Result<Option<String>>;
    /// Whether another process has the file open for writing (or exclusively), checked
    /// locally so busy files (logs, databases) never reach the network.
    fn in_use(&self, path: &Path) -> io::Result<bool>;

    /// Whether the file of item `id` has ever been on this disk. One still waiting for its
    /// first download has not, so its absence doesn't mean that the user deleted it.
    fn was_here(&self, _id: &RemoteItemId) -> io::Result<bool> {
        Ok(true)
    }

    /// Mirrors: whether a newer version of file `id` than the one that is or was here is
    /// still to be downloaded.
    fn awaits_download(&self, _id: &RemoteItemId) -> io::Result<bool> {
        Ok(false)
    }
    /// A fresh, not yet existing file name to download into (mirrors only).
    fn staging_file(&self) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Atomically put the complete `staged` file at `path`, in sync with `spec`
    /// (mirrors only). Fails with `AlreadyExists`, leaving both files alone, if what is
    /// at `path` isn't the version we last synced.
    fn commit_download(
        &self,
        _staged: &Path,
        _path: &Path,
        _spec: &PlaceholderSpec,
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
