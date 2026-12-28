//! What differs between the systems holo runs on, other than the background service
//! ([`crate::cmd::service`]):
//! - Windows: folders are Cloud Filter sync roots, with files on demand.
//! - macOS and Linux: plain folders whose files are all kept on disk.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use holo_local::{LocalBackend, LocalTree};
use holo_state::{AccountRecord, RootRecord};

use crate::cmd::Ctx;

#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

/// How tokens are kept, for `holo config`.
pub const TOKEN_PROTECTION: &str = imp::TOKEN_PROTECTION;
/// What stays usable while sync is paused.
pub const PAUSED_NOTE: &str = imp::PAUSED_NOTE;

/// The local side of a sync root.
pub fn backend(ctx: &Ctx, root: &RootRecord) -> Arc<dyn LocalBackend> {
    imp::backend(ctx, root)
}

/// Read-only access to a folder that isn't a sync root yet.
pub fn plain_tree(ctx: &Ctx, folder: &Path) -> Arc<dyn LocalTree> {
    imp::plain_tree(ctx, folder)
}

/// Absolute form of `path`, the one roots are recorded with.
pub fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    imp::resolve(path)
}

/// Whether the system lets `folder` be a sync root.
pub fn check_folder(folder: &Path) -> anyhow::Result<()> {
    imp::check_folder(folder)
}

/// Turn the (existing) folder into a sync root.
pub fn register(root: &RootRecord, account: &AccountRecord) -> anyhow::Result<()> {
    imp::register(root, account)
}

/// What `holo remove-root` does to the folder, for its confirmation.
pub fn remove_warning(root: &RootRecord) -> String {
    imp::remove_warning(root)
}

/// Undo [`register`]. The root must be disabled: a running daemon lets go of it soon.
pub fn unregister(ctx: &Ctx, root: &RootRecord) -> anyhow::Result<()> {
    imp::unregister(ctx, root)
}

/// "Always keep on this device" / "Free up space".
pub fn pin(path: &Path, keep: bool) -> anyhow::Result<()> {
    imp::pin(path, keep)
}

pub fn open_browser(url: &str) -> std::io::Result<()> {
    imp::open_browser(url)
}

/// Name of this computer, for conflict copies.
pub fn machine_name() -> Option<String> {
    imp::machine_name()
}

#[cfg(windows)]
mod windows {
    use std::process::Command;

    use anyhow::{Context as _, bail};
    use holo_cfapi::{CfBackend, CfLocalTree, SyncRootSpec, placeholder, root as cf};
    use holo_core::ProviderKind;
    use holo_local::PinState;

    use super::*;

    const PROVIDER_NAME: &str = "HoloFiles";
    pub const TOKEN_PROTECTION: &str = "DPAPI-encrypted";
    pub const PAUSED_NOTE: &str = "files still open on demand";

    fn sync_root_spec(root: &RootRecord, account: &AccountRecord) -> SyncRootSpec {
        let label = account.email.as_ref().unwrap_or(&account.display_name);
        let remote = if root.remote_path == "/" {
            String::new()
        } else {
            format!(" {}", root.remote_path)
        };
        SyncRootSpec {
            provider_name: PROVIDER_NAME.into(),
            account_key: root.id.clone(),
            display_name: format!("Holo - {label}{remote}"),
            path: PathBuf::from(&root.local_path),
            icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            recycle_bin_url: match account.provider {
                ProviderKind::OneDrive => Some("https://onedrive.live.com/?v=recyclebin".into()),
                ProviderKind::GoogleDrive => Some("https://drive.google.com/drive/trash".into()),
            },
        }
    }

    pub fn backend(_ctx: &Ctx, root: &RootRecord) -> Arc<dyn LocalBackend> {
        Arc::new(CfBackend::new(&root.local_path))
    }

    pub fn plain_tree(_ctx: &Ctx, _folder: &Path) -> Arc<dyn LocalTree> {
        Arc::new(CfLocalTree)
    }

    pub fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        std::path::absolute(path)
    }

    pub fn check_folder(folder: &Path) -> anyhow::Result<()> {
        let s = folder.to_string_lossy().to_lowercase();
        if let Ok(tmp) = std::env::var("TEMP")
            && s.starts_with(&tmp.to_lowercase())
        {
            bail!("sync roots under %TEMP% are rejected by Windows; pick another folder");
        }
        match cf::owner(folder)? {
            Some(owner) if owner == PROVIDER_NAME => {
                bail!("{} is already inside a holo sync root", folder.display())
            }
            Some(owner) => bail!(
                "{} is inside a sync root managed by '{owner}' (e.g. the official OneDrive client). Unlink that client from this folder first, or pick a folder outside it.",
                folder.display()
            ),
            None => Ok(()),
        }
    }

    pub fn register(root: &RootRecord, account: &AccountRecord) -> anyhow::Result<()> {
        if !cf::is_supported() {
            bail!("this Windows build does not support the Cloud Filter API");
        }
        cf::register(&sync_root_spec(root, account))
            .context("registering the sync root with Windows (the folder must be on NTFS)")
    }

    pub fn remove_warning(root: &RootRecord) -> String {
        format!(
            "this unregisters {} from Windows: files available only in the cloud will disappear locally \
             (they stay in the cloud), fully downloaded files remain as normal files.",
            root.local_path
        )
    }

    pub fn unregister(ctx: &Ctx, root: &RootRecord) -> anyhow::Result<()> {
        let account = ctx.account(Some(&root.account_id))?;
        let spec = sync_root_spec(root, &account);
        // A running daemon holds the Cloud Filter connection, which blocks this.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if !cf::is_registered(&spec).unwrap_or(true) {
                return Ok(());
            }
            match cf::unregister(&spec) {
                Ok(()) => return Ok(()),
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                // The caller keeps the DB record (disabled): deleting it would orphan the
                // Windows registration (Explorer entry stays) with no way to retry.
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "unregistering {} from Windows failed; the root is now disabled, retry `holo remove-root`",
                            root.local_path
                        )
                    });
                }
            }
        }
    }

    /// The running daemon sees the attribute change and hydrates / dehydrates.
    pub fn pin(path: &Path, keep: bool) -> anyhow::Result<()> {
        let path = std::path::absolute(path)?;
        let state = if keep {
            PinState::Pinned
        } else {
            PinState::Unpinned
        };
        placeholder::set_pin(&path, state)?;
        if !keep && path.is_file() {
            // Freeing space needs no network: do it right away.
            let _ = placeholder::dehydrate(&path);
        }
        Ok(())
    }

    pub fn open_browser(url: &str) -> std::io::Result<()> {
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map(drop)
    }

    pub fn machine_name() -> Option<String> {
        std::env::var("COMPUTERNAME").ok()
    }
}

#[cfg(unix)]
mod unix {
    use std::process::{Command, Stdio};

    use anyhow::{Context as _, bail};
    use holo_mirror::{MirrorBackend, MirrorTree};

    use super::*;
    use crate::cmd::{daemon_running, run::RELOAD_INTERVAL};

    pub const TOKEN_PROTECTION: &str = "readable only by you";
    pub const PAUSED_NOTE: &str = "nothing is sent or downloaded";

    pub fn backend(ctx: &Ctx, root: &RootRecord) -> Arc<dyn LocalBackend> {
        Arc::new(MirrorBackend::new(
            &root.local_path,
            &root.id,
            root.remote_root_id.clone(),
            ctx.state.clone(),
        ))
    }

    pub fn plain_tree(ctx: &Ctx, folder: &Path) -> Arc<dyn LocalTree> {
        Arc::new(MirrorTree::plain(folder, ctx.state.clone()))
    }

    /// Without symlinks: the file watcher reports real paths, and two roots must not be
    /// the same folder under different names.
    pub fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        let path = std::path::absolute(path)?;
        let mut missing = Vec::new();
        let mut existing = path.as_path();
        loop {
            match existing.canonicalize() {
                Ok(mut real) => {
                    real.extend(missing.iter().rev());
                    return Ok(real);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let (Some(name), Some(parent)) = (existing.file_name(), existing.parent())
                    else {
                        return Err(e);
                    };
                    missing.push(name);
                    existing = parent;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether macOS keeps `folder` (resolved) for a cloud service's own app.
    fn in_cloud_storage(folder: &Path, home: &Path) -> bool {
        // The disk usually ignores case, and a part that doesn't exist yet is as typed.
        let folder = PathBuf::from(folder.to_string_lossy().to_lowercase());
        ["Library/CloudStorage", "Library/Mobile Documents"]
            .iter()
            .any(|d| folder.starts_with(home.join(d).to_string_lossy().to_lowercase()))
    }

    pub fn check_folder(folder: &Path) -> anyhow::Result<()> {
        if folder.to_str().is_none() {
            bail!("the path to {} isn't UTF-8", folder.display());
        }
        if folder.exists() && !folder.is_dir() {
            bail!("{} is not a folder", folder.display());
        }
        if cfg!(target_os = "macos")
            && let Some(dirs) = directories::BaseDirs::new()
            && in_cloud_storage(folder, &resolve(dirs.home_dir())?)
        {
            bail!(
                "{} belongs to iCloud Drive or another sync app (e.g. the official OneDrive or Google Drive client); pick a folder outside ~/Library",
                folder.display()
            );
        }
        Ok(())
    }

    pub fn register(root: &RootRecord, _account: &AccountRecord) -> anyhow::Result<()> {
        holo_mirror::init_root(Path::new(&root.local_path))
            .with_context(|| format!("preparing {}", root.local_path))
    }

    pub fn remove_warning(root: &RootRecord) -> String {
        format!(
            "this stops syncing {}. The files stay both there and in the cloud, except those not downloaded yet, which are only in the cloud.",
            root.local_path
        )
    }

    pub fn unregister(ctx: &Ctx, root: &RootRecord) -> anyhow::Result<()> {
        if daemon_running(ctx) {
            // It must not see the files without what is known about them.
            std::thread::sleep(RELOAD_INTERVAL * 2);
        }
        if let Err(e) = holo_mirror::forget_root(Path::new(&root.local_path)) {
            eprintln!("note: {}/.holo wasn't removed: {e}", root.local_path);
        }
        Ok(())
    }

    pub fn pin(_path: &Path, _keep: bool) -> anyhow::Result<()> {
        bail!(
            "files on demand are a Windows feature: here every file is kept on disk. To leave some out, use a .holoignore file."
        )
    }

    pub fn open_browser(url: &str) -> std::io::Result<()> {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        Command::new(opener)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }

    pub fn machine_name() -> Option<String> {
        let name = rustix::system::uname().nodename().to_str().ok()?.to_owned();
        // `mac.local`, `server.example.com`: the first part is what people call it.
        let short = name.split('.').next().unwrap_or_default();
        (!short.is_empty()).then(|| short.to_owned())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn resolve_follows_symlinks_in_the_existing_part() {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().canonicalize().unwrap().join("real");
            std::fs::create_dir(&real).unwrap();
            std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
            let new = resolve(&dir.path().join("link/new/folder")).unwrap();
            assert_eq!(new, real.join("new/folder"));
        }

        #[test]
        fn folders_of_other_sync_apps() {
            let theirs = |p: &str| in_cloud_storage(Path::new(p), Path::new("/Users/a"));
            assert!(theirs("/Users/a/Library/CloudStorage/OneDrive-Personal"));
            assert!(theirs("/Users/a/library/cloudstorage/New"));
            assert!(theirs(
                "/Users/a/Library/Mobile Documents/com~apple~CloudDocs/x"
            ));
            assert!(!theirs("/Users/a/Library/CloudStorage2"));
            assert!(!theirs("/Users/a/Documents"));
            assert!(!theirs("/Volumes/x/Library/CloudStorage"));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn icloud_is_refused() {
            let home = directories::BaseDirs::new().unwrap();
            let folder = home.home_dir().join("Library/Mobile Documents/holo-test");
            assert!(check_folder(&resolve(&folder).unwrap()).is_err());
        }
    }
}
