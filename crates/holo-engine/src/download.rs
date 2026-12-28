//! Getting a file's cloud content onto the disk.
//!
//! On-demand trees do it themselves, through [`crate::hydrate`]. In a mirror it is a
//! journal op: download next to the tree, verify, then swap the file in, unless it was
//! edited in the meantime.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use futures::StreamExt;
use holo_core::{CloudProvider, ProviderError, RelPath, RemoteItem, RemoteItemId, hash};
use tokio::io::AsyncWriteExt;

use crate::{
    context::{RootContext, is_ignore_file},
    decide::identity,
    local,
    ops::{self, LocalOp, blocking, defer},
    remote,
};

/// Max silence between two chunks before a download is abandoned.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
/// The cloud has a newer version than the one we know: let the poller catch up.
const STALE_RETRY: Duration = Duration::from_secs(15);
/// The local side changed under the download: look at it again.
const CHANGED_RETRY: Duration = Duration::from_secs(5);
/// The folder isn't there: a pending move or delete will settle it.
const NO_FOLDER_RETRY: Duration = Duration::from_secs(10);

/// Get the content of the item at `rel` now, in the background.
pub fn fetch(ctx: &RootContext, id: &RemoteItemId, rel: &RelPath) -> anyhow::Result<()> {
    if !ctx.tree.on_demand() {
        let op = LocalOp::Download {
            id: id.clone(),
            path: rel.clone(),
        };
        return ops::enqueue(ctx, &op).map(|_| ());
    }
    let (tree, local) = (ctx.tree.clone(), ctx.local(rel));
    std::thread::spawn(move || {
        if let Err(e) = tree.hydrate(&local) {
            tracing::warn!(path = %local.display(), error = %e, "hydration failed");
        }
    });
    Ok(())
}

/// Deletes the staged file unless it was moved into place.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

enum Next {
    /// Nothing to download (any more).
    Done,
    Fetch,
}

/// Run a [`LocalOp::Download`].
pub(crate) async fn run(ctx: &Arc<RootContext>, id: &RemoteItemId) -> anyhow::Result<()> {
    let Some(record) = ctx.state.item(ctx.id(), id)? else {
        return Ok(());
    };
    let (item, path) = (record.to_remote(), record.rel_path);
    let c = ctx.clone();
    let (i, p) = (item.clone(), path.clone());
    if let Next::Done = tokio::task::spawn_blocking(move || prepare(&c, &i, &p)).await?? {
        return Ok(());
    }

    let staged = Staged(blocking(ctx, |c| c.tree.staging_file()).await?);
    match fetch_to(ctx.provider.as_ref(), &item, &staged.0).await {
        Ok(true) => {}
        Ok(false) => {
            if ctx.provider.item(id).await?.content_differs(&item) {
                ctx.wake_remote.notify_one();
                return Err(defer("changed in the cloud meanwhile", STALE_RETRY));
            }
            // SharePoint does this to files it adds metadata to; asking again would
            // give the same answer forever.
            tracing::warn!(path = %path, "the cloud's size or hash doesn't match the content it sent");
        }
        Err(e) if matches!(e.downcast_ref(), Some(ProviderError::NotFound)) => {
            // Deleted: the change feed tells the rest.
            ctx.wake_remote.notify_one();
            return Ok(());
        }
        Err(e) => return Err(e).context("download"),
    }

    let c = ctx.clone();
    let (i, p) = (item.clone(), path.clone());
    tokio::task::spawn_blocking(move || {
        commit(&c, &i, &p, &staged)?;
        if is_ignore_file(&p) {
            c.reload_ignore_file(&p.parent().unwrap_or_default());
        }
        anyhow::Ok(())
    })
    .await??;
    tracing::info!(path = %path, size = item.size, "downloaded");
    ctx.activity(holo_state::NewActivity {
        kind: holo_state::ActivityKind::Downloaded,
        path: path.as_str(),
        detail: None,
        bytes: Some(item.size),
        error: None,
    });
    Ok(())
}

/// Whether the file at `path` still needs the cloud's version. If it was edited while
/// that version was pending, settles which one keeps the name.
fn prepare(ctx: &RootContext, item: &RemoteItem, path: &RelPath) -> anyhow::Result<Next> {
    let _guard = ctx.lock_tree();
    follow_move(ctx, &item.id, path)?;
    let local = ctx.local(path);
    let parent = ctx.local(&path.parent().unwrap_or_default());
    let Some(st) = ctx.tree.state(&local)? else {
        if ctx.tree.state(&parent)?.is_none() {
            return Err(defer("its folder isn't there", NO_FOLDER_RETRY));
        }
        // Deleted by the user: not ours to bring back.
        return Ok(Next::Done);
    };
    let Some(ph) = &st.placeholder else {
        return Ok(Next::Done);
    };
    if ph.outdated {
        // Before the content is read, so an edit meanwhile is noticed.
        let usn = ctx.tree.usn(&local)?;
        let same = match &item.hash {
            Some(h) => ctx.tree.hash(&local, h.algo)?.as_ref() == Some(h),
            None => false,
        };
        if same {
            ctx.tree
                .mark_synced(&local, item.id.as_str().as_bytes(), usn)?;
            return Ok(Next::Done);
        }
        remote::move_aside(ctx, path, Some(&item.id))?;
        ctx.tree
            .create_placeholder(&parent, path.name(), &remote::spec(item))?;
        return Ok(Next::Fetch);
    }
    let ours = identity(&st).as_ref() == Some(&item.id);
    Ok(if ours && ph.in_sync && ph.partial {
        Next::Fetch
    } else {
        Next::Done
    })
}

/// Fails if the user moved the file, of which we have an older version, away from `path`:
/// the cloud has to learn of that first, or there would be two.
fn follow_move(ctx: &RootContext, id: &RemoteItemId, path: &RelPath) -> anyhow::Result<()> {
    match ctx.tree.usn(&ctx.local(path)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Ok(()),
    }
    if !ctx.tree.was_here(id)? {
        return Ok(());
    }
    let Some(to) = local::whereabouts(ctx, id, path)? else {
        return Ok(());
    };
    if !ops::enqueue_found_move(ctx, id, &to)? {
        anyhow::bail!("the cloud refused to move it to {to}");
    }
    Err(defer("waiting for its move", CHANGED_RETRY))
}

/// Download `item` to `to`. `false`: the cloud sent something else than what `item`
/// describes, i.e. there is a newer version.
async fn fetch_to(
    provider: &dyn CloudProvider,
    item: &RemoteItem,
    to: &Path,
) -> anyhow::Result<bool> {
    let mut stream = provider.download(&item.id, None).await?;
    let mut hasher = item.hash.as_ref().and_then(|h| hash::hasher_for(h.algo));
    let mut file = tokio::fs::File::create_new(to).await?;
    let mut size = 0u64;
    loop {
        let chunk = tokio::time::timeout(CHUNK_TIMEOUT, stream.next())
            .await
            .map_err(|_| ProviderError::Network("download stalled".into()))?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk?;
        size += chunk.len() as u64;
        if let Some(h) = &mut hasher {
            h.update(&chunk);
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    let hash = hasher.map(|h| h.finish());
    Ok(size == item.size && (hash.is_none() || hash == item.hash))
}

fn commit(
    ctx: &RootContext,
    item: &RemoteItem,
    path: &RelPath,
    staged: &Staged,
) -> anyhow::Result<()> {
    let _guard = ctx.lock_tree();
    let current = ctx.state.item(ctx.id(), &item.id)?;
    let unchanged = current
        .as_ref()
        .is_some_and(|c| c.rel_path == *path && !c.to_remote().content_differs(item));
    if !unchanged {
        return Err(defer("moved or changed meanwhile", Duration::ZERO));
    }
    follow_move(ctx, &item.id, path)?;
    ctx.suppress.add(path);
    match ctx
        .tree
        .commit_download(&staged.0, &ctx.local(path), &remote::spec(item))
    {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(defer("edited while downloading", CHANGED_RETRY))
        }
        r => r.with_context(|| format!("saving {path}")),
    }
}
