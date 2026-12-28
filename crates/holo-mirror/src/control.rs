//! The `.holo` folder at the top of every root.
//!
//! Its marker file proves that the synced folder is really there. An unmounted drive
//! leaves an empty mount point behind, in which everything looks deleted, and those
//! deletions would be sent to the cloud.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const CONTROL_DIR: &str = ".holo";
const MARKER: &str = "root";
const TMP: &str = "tmp";

const MARKER_TEXT: &str = "\
This folder is kept in sync with the cloud by Holo Files.

Do not delete this file: it is how Holo knows that the drive holding the folder is
mounted. Without it syncing stops, instead of taking every file for deleted.
";

/// Set up `root` (created if needed) as a synced folder.
pub fn init_root(root: &Path) -> io::Result<()> {
    fs::create_dir_all(tmp_dir(root))?;
    match fs::File::create_new(marker(root)) {
        Ok(mut f) => io::Write::write_all(&mut f, MARKER_TEXT.as_bytes()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Undo [`init_root`] once the folder isn't synced any more.
pub fn forget_root(root: &Path) -> io::Result<()> {
    match fs::remove_dir_all(root.join(CONTROL_DIR)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn marker(root: &Path) -> PathBuf {
    root.join(CONTROL_DIR).join(MARKER)
}

pub(crate) fn tmp_dir(root: &Path) -> PathBuf {
    root.join(CONTROL_DIR).join(TMP)
}

/// Fails unless the synced folder is really there.
pub(crate) fn check(root: &Path) -> io::Result<()> {
    match fs::metadata(marker(root)) {
        Ok(_) => Ok(()),
        // `NotADirectory`: something else took the folder's place.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            let r = root.display();
            // Not `NotFound`, which callers may read as "this file is gone".
            Err(io::Error::other(format!(
                "{r} doesn't look like a synced folder: is the drive mounted? If this \
                 really is the synced folder, recreate its marker with: \
                 mkdir -p '{r}/.holo' && touch '{r}/.holo/root'"
            )))
        }
        Err(e) => Err(e),
    }
}

/// Downloads interrupted by a crash start over: nothing refers to these files.
pub(crate) fn clean_tmp(root: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(tmp_dir(root)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let removed = if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(e) = removed {
            tracing::debug!(path = %path.display(), error = %e, "leftover download not removed");
        }
    }
    Ok(())
}
