//! Google Drive over Drive API v3.
//!
//! Only My Drive and only files with bytes of their own: Google documents, shortcuts and
//! files that can't be downloaded are skipped everywhere.

mod changes;
mod client;
mod dto;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;
mod upload;

use std::{ops::Range, sync::Arc};

use async_trait::async_trait;
use holo_auth::{OAuthConfig, TokenManager};
use holo_core::{
    AccountInfo, ByteStream, Capabilities, ChangeBatch, ChangeCursor, CloudProvider, HashAlgo,
    ProviderError, ProviderKind, ProviderResult, RemoteItem, RemoteItemId, UploadRequest,
};
use reqwest::Method;
use serde_json::json;

use crate::{
    client::DriveClient,
    dto::{About, DriveFile, FILE_FIELDS, FOLDER_MIME, IdOnly},
};

pub use client::DriveOptions;

pub fn oauth_config(client_id: &str, client_secret: Option<&str>) -> OAuthConfig {
    OAuthConfig {
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
        token_url: "https://oauth2.googleapis.com/token".into(),
        client_id: client_id.to_owned(),
        client_secret: client_secret.map(str::to_owned),
        // Also covers `about.get`, which is all we need to know about the user.
        scopes: vec!["https://www.googleapis.com/auth/drive".into()],
        extra_authorize_params: vec![
            ("access_type".into(), "offline".into()),
            ("prompt".into(), "consent".into()),
        ],
        redirect_host: "127.0.0.1".into(),
    }
}

/// Drive takes any other name, but silently turns an empty one into "Untitled".
pub(crate) fn check_name(name: &str) -> ProviderResult<()> {
    if name.is_empty() {
        return Err(ProviderError::InvalidName("empty name".into()));
    }
    Ok(())
}

pub struct GoogleDriveProvider {
    client: DriveClient,
    /// My Drive.
    root: RemoteItemId,
}

impl GoogleDriveProvider {
    /// Connects and resolves the id of My Drive.
    pub async fn connect(tokens: Arc<TokenManager>, opts: DriveOptions) -> ProviderResult<Self> {
        let client = DriveClient::new(tokens, opts)?;
        let root: IdOnly = client
            .api
            .get_json(&client.file_url("root", &[("fields", "id")]))
            .await?;
        Ok(Self {
            client,
            root: RemoteItemId(root.id),
        })
    }
}

impl GoogleDriveProvider {
    /// Only its owner can trash an item. What others added to a folder of ours can still
    /// be taken out of it, which leaves it to its owner.
    async fn take_out(&self, id: &RemoteItemId) -> ProviderResult<()> {
        let parents = match self.client.file(id).await {
            Ok(file) => file.parents,
            Err(ProviderError::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        };
        let refused = ProviderError::Forbidden(
            "this item belongs to someone else, who doesn't let you remove it".into(),
        );
        if parents.is_empty() {
            return Err(refused);
        }
        let leaving = parents.join(",");
        let query = [("removeParents", leaving.as_str()), ("fields", "id")];
        let url = self.client.file_url(id.as_str(), &query);
        let result: ProviderResult<IdOnly> =
            self.client.send_json(Method::PATCH, &url, &json!({})).await;
        let e = match result {
            Ok(_) | Err(ProviderError::NotFound) => return Ok(()),
            Err(ProviderError::Forbidden(_)) => refused,
            Err(e) => e,
        };
        // A retry may fail because the attempt before it had worked.
        match self.client.file(id).await {
            Err(ProviderError::NotFound) => Ok(()),
            Ok(now) if !now.parents.iter().any(|p| parents.contains(p)) => Ok(()),
            _ => Err(e),
        }
    }
}

/// Whether `item` is where a move wanted it.
fn in_place(item: &RemoteItem, parent: &RemoteItemId, name: &str) -> bool {
    item.parent_id.as_ref() == Some(parent) && item.name == name
}

fn target_gone() -> ProviderError {
    // Not `NotFound`: that would say the item being moved is gone.
    ProviderError::Http {
        status: 404,
        message: "the target folder no longer exists".into(),
    }
}

#[async_trait]
impl CloudProvider for GoogleDriveProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::GoogleDrive
    }

    fn throttle_count(&self) -> u64 {
        self.client.api.throttle_count() + self.client.once.throttle_count()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            ranged_download: true,
            hash_algo: Some(HashAlgo::Md5),
            scoped_changes: false,
            allows_duplicate_names: true,
            lists_subtree: true,
        }
    }

    async fn account(&self) -> ProviderResult<AccountInfo> {
        let url = self.client.url(
            "drive/v3/about",
            &[(
                "fields",
                "user(permissionId,displayName,emailAddress),storageQuota(limit,usage)",
            )],
        );
        let about: About = self.client.api.get_json(&url).await?;
        let bytes = |v: Option<String>| v.and_then(|s| s.parse().ok());
        let (total, used) = about
            .storage_quota
            .map_or((None, None), |q| (bytes(q.limit), bytes(q.usage)));
        Ok(AccountInfo {
            remote_id: about.user.permission_id,
            display_name: about.user.display_name.unwrap_or_default(),
            email: about.user.email_address,
            quota_total: total,
            quota_used: used,
        })
    }

    async fn item_by_path(&self, path: &str) -> ProviderResult<RemoteItem> {
        let mut item = self.client.item(&self.root).await?;
        for name in path.split('/').filter(|s| !s.is_empty()) {
            item = self.child(&item.id, name).await?;
        }
        Ok(item)
    }

    async fn item(&self, id: &RemoteItemId) -> ProviderResult<RemoteItem> {
        self.client.item(id).await
    }

    async fn child(&self, parent: &RemoteItemId, name: &str) -> ProviderResult<RemoteItem> {
        self.client
            .named(parent, name)
            .await?
            .into_iter()
            .next()
            .ok_or(ProviderError::NotFound)
    }

    async fn changes(
        &self,
        scope: &RemoteItemId,
        cursor: Option<&ChangeCursor>,
    ) -> ProviderResult<ChangeBatch> {
        changes::changes(&self.client, scope, cursor).await
    }

    async fn download(
        &self,
        id: &RemoteItemId,
        range: Option<Range<u64>>,
    ) -> ProviderResult<ByteStream> {
        if range.as_ref().is_some_and(|r| r.is_empty()) {
            // HTTP can't express an empty range; asking without one sends everything.
            return Ok(Box::pin(futures::stream::empty()));
        }
        let url = self.client.file_url(id.as_str(), &[("alt", "media")]);
        self.client.api.download(&url, true, range).await
    }

    async fn create_folder(&self, parent: &RemoteItemId, name: &str) -> ProviderResult<RemoteItem> {
        check_name(name)?;
        self.client.ensure_free(parent, name, None).await?;
        let id = self.client.new_id().await?;
        let body = json!({
            "id": id.as_str(),
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent.as_str()],
        });
        let url = self
            .client
            .url("drive/v3/files", &[("fields", FILE_FIELDS)]);
        let result = self.client.send_json(Method::POST, &url, &body).await;
        self.client.created(&id, parent, name, result).await
    }

    async fn upload(&self, request: UploadRequest<'_>) -> ProviderResult<RemoteItem> {
        upload::upload(&self.client, request).await
    }

    async fn move_item(
        &self,
        id: &RemoteItemId,
        new_parent: &RemoteItemId,
        new_name: &str,
    ) -> ProviderResult<RemoteItem> {
        check_name(new_name)?;
        let file = self.client.file(id).await?;
        let parents = file.parents.clone();
        let current = file.into_live()?;
        if in_place(&current, new_parent, new_name) {
            return Ok(current);
        }
        let mut query = vec![("fields", FILE_FIELDS)];
        let leaving: Vec<&str> = parents
            .iter()
            .map(String::as_str)
            .filter(|p| *p != new_parent.as_str())
            .collect();
        let leaving = leaving.join(",");
        if current.parent_id.as_ref() != Some(new_parent) {
            // Moving into a trashed folder works, and trashes the item.
            match self.client.item(new_parent).await {
                Ok(p) if p.is_dir() => {}
                Ok(_) | Err(ProviderError::NotFound) => return Err(target_gone()),
                Err(e) => return Err(e),
            }
            query.push(("addParents", new_parent.as_str()));
            if !leaving.is_empty() {
                query.push(("removeParents", &leaving));
            }
        }
        self.client
            .ensure_free(new_parent, new_name, Some(id))
            .await?;
        let body = if current.name == new_name {
            json!({})
        } else {
            json!({ "name": new_name })
        };
        let url = self.client.file_url(id.as_str(), &query);
        let result: ProviderResult<DriveFile> =
            self.client.send_json(Method::PATCH, &url, &body).await;
        match result {
            Ok(file) => file.into_live(),
            // A retry may fail because the attempt before it had worked.
            Err(e) => match self.client.item(id).await {
                Ok(item) if in_place(&item, new_parent, new_name) => Ok(item),
                Ok(_) if matches!(e, ProviderError::NotFound) => Err(target_gone()),
                Err(ProviderError::NotFound) => Err(ProviderError::NotFound),
                _ => Err(e),
            },
        }
    }

    async fn delete(&self, id: &RemoteItemId) -> ProviderResult<()> {
        let url = self.client.file_url(id.as_str(), &[("fields", "id")]);
        let result: ProviderResult<IdOnly> = self
            .client
            .send_json(Method::PATCH, &url, &json!({ "trashed": true }))
            .await;
        match result {
            Ok(_) | Err(ProviderError::NotFound) => Ok(()),
            Err(ProviderError::Forbidden(_)) => self.take_out(id).await,
            Err(e) => Err(e),
        }
    }
}
