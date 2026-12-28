use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use chrono::Utc;
use holo_core::{CloudProvider, ProviderError, RemoteItem};
use holo_state::RootRecord;

use super::Ctx;
use crate::{platform, providers};

/// Folders inside or around each other. Compared without regard to case, like the names
/// of most of the disks this runs on.
fn overlap(a: &Path, b: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let (a, b) = (lower(a), lower(b));
    a.starts_with(&b) || b.starts_with(&a)
}

pub fn validate_local(ctx: &Ctx, local: &Path) -> anyhow::Result<PathBuf> {
    let local = platform::resolve(local)?;
    for r in ctx.state.roots()? {
        if overlap(&local, Path::new(&r.local_path)) {
            bail!("overlaps existing sync root {}", r.local_path);
        }
    }
    // Its own files change with every change it syncs.
    let own = [
        Some(ctx.paths.data.as_path()),
        ctx.paths.config_file.parent(),
    ];
    for dir in own.into_iter().flatten() {
        if overlap(&local, &platform::resolve(dir)?) {
            bail!(
                "{} holds holo's own data; pick another folder",
                dir.display()
            );
        }
    }
    platform::check_folder(&local)?;
    Ok(local)
}

/// `mkdir -p` on the remote: resolve each prefix of `path`, creating the missing ones.
async fn create_remote_dirs(
    provider: &dyn CloudProvider,
    path: &str,
) -> anyhow::Result<RemoteItem> {
    let mut cur = provider.item_by_path("/").await?;
    let mut prefix = String::new();
    for seg in path.split(['/', '\\']).filter(|s| !s.is_empty()) {
        prefix.push('/');
        prefix.push_str(seg);
        cur = match provider.item_by_path(&prefix).await {
            Ok(item) => item,
            Err(ProviderError::NotFound) => match provider.create_folder(&cur.id, seg).await {
                Ok(item) => {
                    println!("Created remote folder {prefix}");
                    item
                }
                // Someone else created it in the meantime.
                Err(ProviderError::NameConflict) => provider.item_by_path(&prefix).await?,
                Err(e) => return Err(e.into()),
            },
            Err(e) => return Err(e.into()),
        };
        if !cur.is_dir() {
            bail!("'{prefix}' exists and is not a folder");
        }
    }
    Ok(cur)
}

pub async fn add(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    account: Option<&str>,
    create: bool,
) -> anyhow::Result<()> {
    let account = ctx.account(account)?;
    let local = validate_local(ctx, local)?;
    let provider = providers::for_account(&ctx.cfg, &ctx.paths, &account).await?;
    let remote_item = match provider.item_by_path(remote).await {
        Err(ProviderError::NotFound) if create => create_remote_dirs(provider.as_ref(), remote)
            .await
            .with_context(|| format!("creating remote folder '{remote}'"))?,
        Err(ProviderError::NotFound) => {
            bail!("remote folder '{remote}' not found (pass --create to create it)")
        }
        other => other.with_context(|| format!("remote folder '{remote}'"))?,
    };
    if !remote_item.is_dir() {
        bail!("'{remote}' is not a folder");
    }

    if local.exists() && std::fs::read_dir(&local)?.next().is_some() {
        eprintln!(
            "note: {} is not empty; existing files will be merged (identical files are linked, different ones kept as conflict copies).",
            local.display()
        );
    }
    std::fs::create_dir_all(&local)?;

    let root = RootRecord {
        id: uuid::Uuid::new_v4().simple().to_string(),
        account_id: account.id.clone(),
        local_path: local.to_string_lossy().into_owned(),
        remote_root_id: remote_item.id.clone(),
        remote_path: if remote.starts_with('/') {
            remote.to_owned()
        } else {
            format!("/{remote}")
        },
        enabled: true,
        cursor: None,
        created_at: Utc::now(),
    };
    platform::register(&root, &account)?;
    ctx.state.insert_root(&root)?;
    println!(
        "Added sync root {} ↔ {}:{}  (id {})",
        root.local_path, account.id, root.remote_path, root.id
    );
    println!("Start syncing with `holo run`.");
    Ok(())
}

pub fn remove(ctx: &Ctx, key: &str, yes: bool) -> anyhow::Result<()> {
    let root = ctx.root(key)?;
    if !yes {
        bail!("{} Re-run with --yes.", platform::remove_warning(&root));
    }
    ctx.state.set_root_enabled(&root.id, false)?;
    platform::unregister(ctx, &root)?;
    ctx.state.delete_root(&root.id)?;
    println!("Removed sync root {}", root.local_path);
    Ok(())
}

/// `remove-root --all`: try every root, report all failures at the end.
pub fn remove_all(ctx: &Ctx, yes: bool) -> anyhow::Result<()> {
    let roots = ctx.state.roots()?;
    if roots.is_empty() {
        println!("No sync roots.");
        return Ok(());
    }
    let mut failed = 0;
    for r in roots {
        if let Err(e) = remove(ctx, &r.id, yes) {
            eprintln!("! {}: {e:#}", r.local_path);
            failed += 1;
        }
    }
    anyhow::ensure!(failed == 0, "{failed} root(s) could not be removed");
    Ok(())
}

pub fn list(ctx: &Ctx) -> anyhow::Result<()> {
    let roots = ctx.state.roots()?;
    if roots.is_empty() {
        println!("No sync roots. Add one with `holo add-root <folder> --remote /path`.");
    }
    for r in roots {
        println!(
            "{}  {}  ↔  {}:{}{}",
            r.id,
            r.local_path,
            r.account_id,
            r.remote_path,
            if r.enabled { "" } else { "  (disabled)" }
        );
    }
    Ok(())
}
