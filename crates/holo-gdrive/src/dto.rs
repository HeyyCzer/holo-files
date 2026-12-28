//! Drive API v3 JSON shapes (only the fields we use) and conversion into core types.

use chrono::{DateTime, Utc};
use holo_core::{
    ContentHash, HashAlgo, ItemKind, ProviderError, ProviderResult, RemoteItem, RemoteItemId,
};
use serde::Deserialize;

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Docs, Sheets, shortcuts, third-party links...: entries without bytes of their own.
const GOOGLE_APPS: &str = "application/vnd.google-apps.";

/// Requested for every file. `version` is left out on purpose: views and sharing bump it,
/// so as an etag it would report conflicts nobody caused.
pub const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime,createdTime,md5Checksum,headRevisionId,parents,trashed,capabilities/canDownload";

#[derive(Debug, Deserialize)]
pub struct IdOnly {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct GeneratedIds {
    pub ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct About {
    pub user: User,
    pub storage_quota: Option<Quota>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub permission_id: String,
    pub display_name: Option<String>,
    pub email_address: Option<String>,
}

/// 64-bit integers travel as strings.
#[derive(Debug, Deserialize)]
pub struct Quota {
    /// Absent on accounts with unlimited storage.
    pub limit: Option<String>,
    pub usage: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileList {
    pub files: Vec<DriveFile>,
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub incomplete_search: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartPageToken {
    pub start_page_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeList {
    pub changes: Vec<Change>,
    pub next_page_token: Option<String>,
    pub new_start_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub change_type: String,
    #[serde(default)]
    pub removed: bool,
    pub file_id: Option<String>,
    pub file: Option<DriveFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<String>,
    pub modified_time: Option<DateTime<Utc>>,
    pub created_time: Option<DateTime<Utc>>,
    pub md5_checksum: Option<String>,
    pub head_revision_id: Option<String>,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub trashed: bool,
    pub capabilities: Option<FileCapabilities>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileCapabilities {
    pub can_download: Option<bool>,
}

fn missing(id: &str, field: &str) -> ProviderError {
    ProviderError::Other(format!("Google Drive sent file {id} without '{field}'"))
}

fn deleted(id: String) -> RemoteItem {
    RemoteItem {
        id: RemoteItemId(id),
        parent_id: None,
        name: String::new(),
        kind: ItemKind::File,
        size: 0,
        modified: DateTime::UNIX_EPOCH,
        etag: None,
        ctag: None,
        hash: None,
        deleted: true,
    }
}

impl DriveFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type.as_deref() == Some(FOLDER_MIME)
    }

    /// `Ok(None)` for what can't be a local file: Google documents, shortcuts, and files
    /// the owner forbids downloading.
    pub fn into_remote(self) -> ProviderResult<Option<RemoteItem>> {
        let folder = self.is_folder();
        let Some(mime) = &self.mime_type else {
            return Err(missing(&self.id, "mimeType"));
        };
        if !folder {
            let forbidden = self
                .capabilities
                .as_ref()
                .is_some_and(|c| c.can_download == Some(false));
            // Every blob has a size, even an empty one.
            if mime.starts_with(GOOGLE_APPS) || forbidden || self.size.is_none() {
                return Ok(None);
            }
        }
        let size = match &self.size {
            Some(s) if !folder => s.parse().map_err(|_| missing(&self.id, "size"))?,
            _ => 0,
        };
        let name = self.name.ok_or_else(|| missing(&self.id, "name"))?;
        let modified = match self.modified_time {
            Some(t) => t,
            // Nothing is decided by a folder's time.
            None if folder => DateTime::UNIX_EPOCH,
            None => return Err(missing(&self.id, "modifiedTime")),
        };
        let md5 = self
            .md5_checksum
            .filter(|_| !folder)
            .map(|m| m.to_ascii_lowercase());
        let revision = self
            .head_revision_id
            .filter(|_| !folder)
            .or_else(|| md5.clone());
        Ok(Some(RemoteItem {
            id: RemoteItemId(self.id),
            parent_id: self.parents.into_iter().next().map(RemoteItemId),
            name,
            kind: if folder {
                ItemKind::Folder
            } else {
                ItemKind::File
            },
            size,
            modified,
            etag: revision.clone(),
            ctag: revision,
            hash: md5.map(|value| ContentHash {
                algo: HashAlgo::Md5,
                value,
            }),
            deleted: self.trashed,
        }))
    }

    /// The item as the answer to a direct request: what is in the trash doesn't exist.
    pub fn into_live(self) -> ProviderResult<RemoteItem> {
        if self.trashed {
            return Err(ProviderError::NotFound);
        }
        let id = self.id.clone();
        self.into_remote()?.ok_or_else(|| {
            ProviderError::Other(format!(
                "Google Drive item {id} has no downloadable content"
            ))
        })
    }
}

impl Change {
    /// `Ok(None)` for changes that don't concern a syncable item.
    pub fn into_remote(self) -> ProviderResult<Option<RemoteItem>> {
        if self.change_type != "file" {
            return Ok(None);
        }
        let id = self
            .file_id
            .or_else(|| self.file.as_ref().map(|f| f.id.clone()))
            .ok_or_else(|| ProviderError::Other("Google Drive sent a change without id".into()))?;
        match self.file {
            // Whatever its type: it may have been syncable when it was last seen.
            _ if self.removed => Ok(Some(deleted(id))),
            Some(f) if f.trashed => Ok(Some(deleted(id))),
            Some(f) => f.into_remote(),
            None => Err(missing(&id, "file")),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorInfo,
}

#[derive(Debug, Deserialize)]
pub struct ErrorInfo {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub errors: Vec<ErrorDetail>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorDetail {
    #[serde(default)]
    pub reason: String,
    pub location: Option<String>,
}
