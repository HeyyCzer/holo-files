//! Filesystem primitives that know nothing about sync state.

use std::{
    fs::{self, File, Metadata},
    hash::{DefaultHasher, Hash, Hasher},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Utc};
use holo_state::LocalFile;
use rustix::{
    fs::{CWD, RenameFlags, renameat_with},
    io::Errno,
};

/// What one `lstat` says about a file or folder.
#[derive(Debug, Clone, Copy)]
pub struct Stat {
    pub is_dir: bool,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    /// Permission bits only.
    pub mode: u32,
    /// 0 for folders, where it means nothing.
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub birth_ns: Option<i64>,
    pub modified: DateTime<Utc>,
}

impl Stat {
    /// Fails for anything that is neither a file nor a folder: such things can't be
    /// synced, but they do exist, so they must not pass for missing.
    pub fn new(md: &Metadata, path: &Path) -> io::Result<Self> {
        let ft = md.file_type();
        if !ft.is_file() && !ft.is_dir() {
            let what = if ft.is_symlink() {
                "a symbolic link"
            } else if ft.is_fifo() || ft.is_socket() {
                "a pipe or socket"
            } else {
                "a device"
            };
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is {what}, which can't be synced", path.display()),
            ));
        }
        Ok(Self {
            is_dir: ft.is_dir(),
            dev: md.dev(),
            ino: md.ino(),
            nlink: md.nlink(),
            mode: md.mode() & 0o7777,
            size: if ft.is_dir() { 0 } else { md.len() },
            mtime_ns: ns(md.mtime(), md.mtime_nsec()),
            ctime_ns: ns(md.ctime(), md.ctime_nsec()),
            // 0 is how some filesystems say they don't have one.
            birth_ns: md.created().ok().map(system_ns).filter(|b| *b != 0),
            modified: md.modified()?.into(),
        })
    }

    pub fn of(path: &Path) -> io::Result<Self> {
        Self::new(&fs::symlink_metadata(path)?, path)
    }

    /// Changes with every write. The kernel maintains ctime, so unlike mtime it also
    /// catches edits by programs that put the old mtime back.
    pub fn usn(&self) -> i64 {
        let mut h = DefaultHasher::new();
        (self.ino, self.size, self.mtime_ns, self.ctime_ns).hash(&mut h);
        h.finish() as i64
    }

    pub fn to_row(self, pending: bool) -> LocalFile {
        LocalFile {
            file_id: Some(self.ino),
            birth_ns: self.birth_ns,
            size: self.size,
            mtime_ns: self.mtime_ns,
            ctime_ns: self.ctime_ns,
            edited: false,
            pending,
        }
    }

    /// Whether nobody wrote to the file since `before`, wherever it was moved.
    pub fn unwritten_since(&self, before: &Stat) -> bool {
        let born = |s: &Stat| s.birth_ns;
        self.same_content(before.size, before.mtime_ns)
            && !matches!((born(self), born(before)), (Some(a), Some(b)) if a != b)
    }

    pub fn same_content(&self, size: u64, mtime_ns: i64) -> bool {
        self.size == size && self.mtime_ns == mtime_ns
    }
}

fn ns(secs: i64, nanos: i64) -> i64 {
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

fn system_ns(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

/// How older kernels, network and FUSE filesystems and exFAT on macOS answer to the
/// special kinds of rename.
const UNSUPPORTED: [Errno; 4] = [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP];

/// Swap two files. `false`: this filesystem can't.
pub fn exchange(a: &Path, b: &Path) -> io::Result<bool> {
    match renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(true),
        Err(e) if UNSUPPORTED.contains(&e) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Rename that fails with `AlreadyExists` instead of replacing `to`.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(e) if UNSUPPORTED.contains(&e) => rename_noreplace_fallback(from, to),
        Err(e) => Err(e.into()),
    }
}

pub fn rename_noreplace_fallback(from: &Path, to: &Path) -> io::Result<()> {
    // Creating a hard link is as atomic; where that isn't possible either, look first.
    if fs::symlink_metadata(from)?.is_file() {
        match fs::hard_link(from, to) {
            Ok(()) => return fs::remove_file(from),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::CrossesDevices
                ) =>
            {
                return Err(e);
            }
            Err(_) => {}
        }
    }
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(e) => Err(e),
    }
}

/// Give a complete file its final mode and mtime and get it onto the disk.
pub fn finish(file: &File, mode: u32, modified: DateTime<Utc>) -> io::Result<()> {
    // Neither is worth losing the file over (exFAT and SMB may refuse).
    if file.metadata()?.mode() & 0o7777 != mode
        && let Err(e) = file.set_permissions(fs::Permissions::from_mode(mode))
    {
        tracing::debug!(error = %e, "file mode not set");
    }
    if let Err(e) = file.set_modified(modified.into()) {
        tracing::debug!(error = %e, "modification time not set");
    }
    file.sync_all()
}

/// Make a rename in `dir` survive a power cut.
pub fn sync_dir(dir: &Path) {
    // Some filesystems can't; the rename itself did succeed.
    if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
        tracing::debug!(path = %dir.display(), error = %e, "folder not synced to disk");
    }
}

/// Move `src` to another filesystem. `src` is only touched once the copy is complete and
/// on disk, and only what was copied is removed: anything that changed meanwhile stays.
/// `place` gives the finished copy (made at `tmp`) its final name.
pub fn move_by_copy(
    src: &Path,
    tmp: &Path,
    place: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut copied = Vec::new();
    if let Err(e) = copy_tree(src, tmp, &mut copied).and_then(|()| place(tmp)) {
        let _ = match fs::symlink_metadata(tmp) {
            Ok(md) if md.is_dir() => fs::remove_dir_all(tmp),
            _ => fs::remove_file(tmp),
        };
        return Err(e);
    }
    for entry in copied {
        match entry {
            Copied::File(p, usn) => {
                match Stat::of(&p) {
                    Ok(st) if st.usn() == usn => fs::remove_file(&p)?,
                    // An AppleDouble file goes away together with its owner.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                    Ok(_) => {
                        return Err(io::Error::other(format!(
                            "{} changed while it was being moved; kept it",
                            p.display()
                        )));
                    }
                }
            }
            Copied::Link(p) => fs::remove_file(&p)?,
            Copied::Dir(p) => fs::remove_dir(&p)?,
        }
    }
    Ok(())
}

enum Copied {
    File(std::path::PathBuf, i64),
    Link(std::path::PathBuf),
    Dir(std::path::PathBuf),
}

/// `._name`: where macOS keeps what a filesystem has no room for about `name`.
pub fn is_apple_double(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(b"._"))
}

/// Copies children before their folder is listed in `copied`, the order they can be
/// deleted in.
fn copy_tree(src: &Path, dst: &Path, copied: &mut Vec<Copied>) -> io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
        copied.push(Copied::Link(src.to_owned()));
        return Ok(());
    }
    let st = Stat::new(&md, src)?;
    if st.is_dir {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let name = entry?.file_name();
            copy_tree(&src.join(&name), &dst.join(&name), copied)?;
        }
        finish(&File::open(dst)?, st.mode, st.modified)?;
        copied.push(Copied::Dir(src.to_owned()));
        return Ok(());
    }
    let mut from = File::open(src)?;
    let mut to = match File::create_new(dst) {
        // On exFAT and the like macOS made it itself, along with the file it belongs to.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_apple_double(dst) => {
            File::create(dst)?
        }
        r => r?,
    };
    io::copy(&mut from, &mut to)?;
    finish(&to, st.mode, st.modified)?;
    if Stat::new(&from.metadata()?, src)?.usn() != st.usn() {
        return Err(io::Error::other(format!(
            "{} changed while it was being copied",
            src.display()
        )));
    }
    copied.push(Copied::File(src.to_owned(), st.usn()));
    Ok(())
}
