//! Full enumeration (breadth-first listing) and the change feed, behind one cursor.

use std::collections::{HashSet, VecDeque};

use holo_core::{ChangeBatch, ChangeCursor, ProviderError, ProviderResult, RemoteItemId};
use serde::{Deserialize, Serialize};

use crate::{
    client::{DriveClient, quote},
    dto::{ChangeList, DriveFile, FILE_FIELDS, StartPageToken},
};

/// Times one listing may start over because Drive refused a page token.
const MAX_RESTARTS: u32 = 3;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cursor {
    Listing(Listing),
    /// Position in `changes.list`.
    Changes(String),
}

/// Where a full enumeration stands.
#[derive(Debug, Serialize, Deserialize)]
struct Listing {
    scope: String,
    /// Change feed position from *before* the listing, so nothing done meanwhile is missed.
    start: String,
    /// Folders still to list.
    queue: VecDeque<String>,
    /// To be listed one by one, ahead of `queue`.
    alone: VecDeque<String>,
    /// Every folder ever queued: a legacy folder may have several parents.
    seen: HashSet<String>,
    /// Folders of the query being paged; empty between queries.
    group: Vec<String>,
    page_token: Option<String>,
    /// Whether the current query returned anything yet.
    found: bool,
    restarts: u32,
}

impl Listing {
    fn next_group(&mut self, max: usize) {
        self.found = false;
        self.page_token = None;
        self.group = match self.alone.pop_front() {
            Some(id) => vec![id],
            None => {
                let n = self.queue.len().min(max.max(1));
                self.queue.drain(..n).collect()
            }
        };
    }

    fn split_group(&mut self) {
        self.alone.extend(self.group.drain(..));
    }

    fn done(&self) -> bool {
        self.group.is_empty() && self.alone.is_empty() && self.queue.is_empty()
    }
}

fn encode(cursor: &Cursor) -> ProviderResult<ChangeCursor> {
    serde_json::to_string(cursor)
        .map(ChangeCursor)
        .map_err(|e| ProviderError::Other(e.to_string()))
}

pub async fn changes(
    client: &DriveClient,
    scope: &RemoteItemId,
    cursor: Option<&ChangeCursor>,
) -> ProviderResult<ChangeBatch> {
    let cursor = match cursor {
        None => return list(client, begin(client, scope).await?).await,
        Some(c) => serde_json::from_str(&c.0).map_err(|_| ProviderError::ResyncRequired)?,
    };
    match cursor {
        Cursor::Listing(l) if l.scope != scope.as_str() => Err(ProviderError::ResyncRequired),
        Cursor::Listing(l) => list(client, l).await,
        Cursor::Changes(token) => feed(client, &token).await,
    }
}

/// `scope` must be a live folder: what is below a trashed one lists as empty, which would
/// read as "everything was deleted".
async fn check_scope(client: &DriveClient, scope: &RemoteItemId) -> ProviderResult<DriveFile> {
    let folder = client.file(scope).await?;
    if !folder.is_folder() {
        return Err(ProviderError::Other(format!("{scope} is not a folder")));
    }
    Ok(folder)
}

async fn begin(client: &DriveClient, scope: &RemoteItemId) -> ProviderResult<Listing> {
    let url = client.url(
        "drive/v3/changes/startPageToken",
        &[("fields", "startPageToken")],
    );
    let start: StartPageToken = client.api.get_json(&url).await?;
    check_scope(client, scope).await?;
    Ok(Listing {
        scope: scope.to_string(),
        start: start.start_page_token,
        queue: [scope.to_string()].into(),
        alone: VecDeque::new(),
        seen: [scope.to_string()].into(),
        group: Vec::new(),
        page_token: None,
        found: false,
        restarts: 0,
    })
}

/// Fetch one page of the enumeration.
async fn list(client: &DriveClient, mut l: Listing) -> ProviderResult<ChangeBatch> {
    if l.group.is_empty() {
        l.next_group(client.opts.list_group);
    }
    let mut items = Vec::new();
    match fetch(client, &mut l).await? {
        Some((files, next)) => {
            l.found |= !files.is_empty();
            for file in files {
                if file.is_folder() && l.seen.insert(file.id.clone()) {
                    l.queue.push_back(file.id.clone());
                }
                items.extend(file.into_remote()?.filter(|i| !i.deleted));
            }
            l.page_token = next;
            if l.page_token.is_none() {
                // Drive sometimes answers an "in A or in B" query with nothing although
                // there is something: https://issuetracker.google.com/issues/149522397
                if !l.found && l.group.len() > 1 {
                    tracing::debug!(folders = l.group.len(), "empty group; listing one by one");
                    l.split_group();
                }
                l.group.clear();
            }
        }
        None => l.split_group(),
    }
    if !l.done() {
        return Ok(ChangeBatch {
            items,
            cursor: encode(&Cursor::Listing(l))?,
            has_more: true,
        });
    }
    // Trashed while we were listing it? Then the listing may lack anything.
    check_scope(client, &RemoteItemId(l.scope)).await?;
    Ok(ChangeBatch {
        items,
        cursor: encode(&Cursor::Changes(l.start))?,
        has_more: false,
    })
}

type Page = (Vec<DriveFile>, Option<String>);

/// The next page of the current group, or `None` if its folders have to be listed one by
/// one because at least one of them is gone.
async fn fetch(client: &DriveClient, l: &mut Listing) -> ProviderResult<Option<Page>> {
    let parents: Vec<_> = l
        .group
        .iter()
        .map(|id| format!("{} in parents", quote(id)))
        .collect();
    let q = format!("({}) and trashed = false", parents.join(" or "));
    loop {
        match client.list_page(&q, l.page_token.as_deref()).await {
            Ok(page) => return Ok(Some((page.files, page.next_page_token))),
            Err(ProviderError::ResyncRequired) => {
                // Google: discard a refused token and start again from the first page.
                if l.page_token.take().is_none() || l.restarts >= MAX_RESTARTS {
                    return Err(ProviderError::Other(
                        "Google Drive keeps refusing its own listing page tokens".into(),
                    ));
                }
                l.restarts += 1;
                tracing::warn!(
                    restarts = l.restarts,
                    "listing page token refused; restarting"
                );
            }
            Err(ProviderError::NotFound) if l.group.len() > 1 => return Ok(None),
            Err(ProviderError::NotFound) if l.group[0] != l.scope => {
                // Deleted for good since its parent was listed; anything else is an error.
                return match client.file(&RemoteItemId(l.group[0].clone())).await {
                    Err(ProviderError::NotFound) => Ok(Some((Vec::new(), None))),
                    Err(e) => Err(e),
                    Ok(_) => Err(ProviderError::Other(format!(
                        "Google Drive can't list folder {}",
                        l.group[0]
                    ))),
                };
            }
            Err(e) => return Err(e),
        }
    }
}

/// Fetch one page of the change feed. It is drive-wide; the engine picks what is in scope.
async fn feed(client: &DriveClient, token: &str) -> ProviderResult<ChangeBatch> {
    let fields = format!(
        "nextPageToken,newStartPageToken,changes(changeType,removed,fileId,file({FILE_FIELDS}))"
    );
    let page_size = client.opts.page_size.clamp(1, 1000).to_string();
    let url = client.url(
        "drive/v3/changes",
        &[
            ("pageToken", token),
            ("pageSize", &page_size),
            ("includeRemoved", "true"),
            ("restrictToMyDrive", "false"),
            ("spaces", "drive"),
            ("fields", &fields),
        ],
    );
    let page: ChangeList = match client.api.get_json(&url).await {
        Err(ProviderError::Http { status: 410, .. }) => return Err(ProviderError::ResyncRequired),
        r => r?,
    };
    let mut items = Vec::new();
    for change in page.changes {
        items.extend(change.into_remote()?);
    }
    let (token, has_more) = match (page.next_page_token, page.new_start_page_token) {
        (Some(next), _) => (next, true),
        (None, Some(start)) => (start, false),
        (None, None) => {
            return Err(ProviderError::Other(
                "Google Drive sent a change page without a next position".into(),
            ));
        }
    };
    Ok(ChangeBatch {
        items,
        cursor: encode(&Cursor::Changes(token))?,
        has_more,
    })
}
