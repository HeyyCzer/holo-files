//! Drive API v3 on top of [`ApiClient`]: error mapping, URLs, queries, new-file ids.

use std::{sync::Arc, time::Duration};

use holo_auth::TokenManager;
use holo_core::{ProviderError, ProviderResult, RemoteItem, RemoteItemId};
use holo_http::{ApiClient, ErrorResponse, HttpOptions};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use crate::dto::{DriveFile, ErrorBody, FILE_FIELDS, FileList, GeneratedIds};

#[derive(Debug, Clone)]
pub struct DriveOptions {
    /// Max requests in flight.
    pub concurrency: usize,
    pub max_retries: u32,
    pub request_timeout: Duration,
    /// Files up to this size go up in one request; larger ones in a resumable session.
    pub simple_upload_max: u64,
    /// Upload session chunk size; rounded down to a multiple of 256 KiB.
    pub chunk_size: u64,
    /// First pause (then doubled) before resuming an upload or repeating a replacement.
    pub retry_delay: Duration,
    /// Items per page when listing (Drive's maximum is 1000).
    pub page_size: u32,
    /// Folders listed by one query in a full enumeration.
    pub list_group: usize,
    /// Where the API lives; tests point it at a local server.
    pub api_base: String,
}

impl Default for DriveOptions {
    fn default() -> Self {
        let http = HttpOptions::default();
        Self {
            concurrency: http.concurrency,
            max_retries: http.max_retries,
            request_timeout: http.request_timeout,
            simple_upload_max: 5 * 1024 * 1024,
            chunk_size: 8 * 1024 * 1024,
            retry_delay: Duration::from_millis(500),
            page_size: 1000,
            list_group: 50,
            api_base: "https://www.googleapis.com".into(),
        }
    }
}

/// New-file ids fetched per request.
const ID_BATCH: &str = "100";

pub struct DriveClient {
    pub api: ApiClient,
    /// Never retries by itself: for requests that must not be blindly repeated (session
    /// chunks, content replacement).
    pub once: ApiClient,
    pub opts: DriveOptions,
    ids: Mutex<Vec<String>>,
}

/// The user may not do that to this file; anything else is their account's problem.
const FILE_FORBIDDEN: &str = "insufficientFilePermissions";

/// What the user can do about it, for the errors where Google's text doesn't say.
fn advice(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "storageQuotaExceeded" | "quotaExceeded" => "the Google Drive storage is full",
        "dailyLimitExceeded" => "the daily request quota of this Google API project is used up",
        "accessNotConfigured" => "the Google Drive API is not enabled for this OAuth client",
        "insufficientPermissions" => {
            "access to Google Drive was not granted; log in again and allow it"
        }
        "cannotDownloadAbusiveFile" => "Google flagged this file as malware and won't serve it",
        _ => return None,
    })
}

fn map_error(r: ErrorResponse<'_>) -> ProviderError {
    let info = serde_json::from_str::<ErrorBody>(r.body)
        .ok()
        .map(|b| b.error);
    let has = |reasons: &[&str]| {
        info.iter()
            .flat_map(|i| &i.errors)
            .any(|e| reasons.contains(&e.reason.as_str()))
    };
    let (reason, message) = match &info {
        Some(i) => (
            i.errors.first().map_or("", |e| e.reason.as_str()),
            i.message.clone(),
        ),
        None => ("", r.body.chars().take(300).collect()),
    };
    let throttled = ProviderError::Throttled {
        retry_after: r.retry_after,
    };
    match r.status {
        StatusCode::NOT_FOUND => ProviderError::NotFound,
        StatusCode::PRECONDITION_FAILED => ProviderError::PreconditionFailed,
        StatusCode::UNAUTHORIZED => ProviderError::Unauthorized(message),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => throttled,
        StatusCode::FORBIDDEN
            if has(&[
                "rateLimitExceeded",
                "userRateLimitExceeded",
                "sharingRateLimitExceeded",
            ]) =>
        {
            throttled
        }
        StatusCode::FORBIDDEN if has(&[FILE_FORBIDDEN]) => {
            ProviderError::Forbidden(format!("no permission to change this item ({message})"))
        }
        // A refused page token; callers turn it into a restart of whatever they page.
        StatusCode::BAD_REQUEST
            if info
                .iter()
                .flat_map(|i| &i.errors)
                .any(|e| e.location.as_deref() == Some("pageToken")) =>
        {
            ProviderError::ResyncRequired
        }
        // A 409 is a clash of ids, never of names: Drive has no name conflicts.
        s => ProviderError::Http {
            status: s.as_u16(),
            message: match advice(reason) {
                Some(a) => format!("{a} ({reason}: {message})"),
                None => format!("{reason} {message}").trim().to_owned(),
            },
        },
    }
}

/// Percent-encode one path segment.
fn encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// A string literal of the `q` search language.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', r"\\").replace('\'', r"\'"))
}

impl DriveClient {
    pub fn new(tokens: Arc<TokenManager>, mut opts: DriveOptions) -> ProviderResult<Self> {
        opts.api_base
            .truncate(opts.api_base.trim_end_matches('/').len());
        let http = HttpOptions {
            concurrency: opts.concurrency,
            max_retries: opts.max_retries,
            request_timeout: opts.request_timeout,
        };
        let once = HttpOptions {
            max_retries: 0,
            ..http.clone()
        };
        Ok(Self {
            api: ApiClient::new(tokens.clone(), &http, map_error)?,
            once: ApiClient::new(tokens, &once, map_error)?,
            opts,
            ids: Mutex::default(),
        })
    }

    /// `{api_base}/{path}?{query}`; `path` must already be encoded.
    pub fn url(&self, path: &str, query: &[(&str, &str)]) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(query)
            .finish();
        format!("{}/{path}?{query}", self.opts.api_base)
    }

    pub fn file_url(&self, id: &str, query: &[(&str, &str)]) -> String {
        self.url(&format!("drive/v3/files/{}", encode_segment(id)), query)
    }

    /// Where content goes: to a new file, or to the existing `id`.
    pub fn upload_url(&self, id: Option<&str>, upload_type: &str) -> String {
        let query = [("uploadType", upload_type), ("fields", FILE_FIELDS)];
        match id {
            Some(id) => self.url(
                &format!("upload/drive/v3/files/{}", encode_segment(id)),
                &query,
            ),
            None => self.url("upload/drive/v3/files", &query),
        }
    }

    pub async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        body: &serde_json::Value,
    ) -> ProviderResult<T> {
        holo_http::json(self.api.send(method, url, |rb| rb.json(body)).await?).await
    }

    /// Metadata of a file that isn't in the trash.
    pub async fn file(&self, id: &RemoteItemId) -> ProviderResult<DriveFile> {
        let url = self.file_url(id.as_str(), &[("fields", FILE_FIELDS)]);
        let file: DriveFile = self.api.get_json(&url).await?;
        if file.trashed {
            return Err(ProviderError::NotFound);
        }
        Ok(file)
    }

    pub async fn item(&self, id: &RemoteItemId) -> ProviderResult<RemoteItem> {
        self.file(id).await?.into_live()
    }

    /// One page of a search. `ResyncRequired` means Drive refused the page token.
    pub async fn list_page(&self, q: &str, page_token: Option<&str>) -> ProviderResult<FileList> {
        let fields = format!("nextPageToken,incompleteSearch,files({FILE_FIELDS})");
        let page_size = self.opts.page_size.clamp(1, 1000).to_string();
        let mut query = vec![
            ("q", q),
            ("spaces", "drive"),
            ("pageSize", &page_size),
            ("fields", &fields),
        ];
        if let Some(t) = page_token {
            query.push(("pageToken", t));
        }
        let page: FileList = self
            .api
            .get_json(&self.url("drive/v3/files", &query))
            .await?;
        if page.incomplete_search {
            return Err(ProviderError::Other(
                "Google Drive returned an incomplete listing".into(),
            ));
        }
        Ok(page)
    }

    /// Syncable children of `parent` called `name` (case-insensitive), best match first:
    /// exact spelling, then the oldest, then the smallest id.
    pub async fn named(
        &self,
        parent: &RemoteItemId,
        name: &str,
    ) -> ProviderResult<Vec<RemoteItem>> {
        let q = format!(
            "name = {} and {} in parents and trashed = false",
            quote(name),
            quote(parent.as_str())
        );
        let wanted = name.to_lowercase();
        let mut found = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = match self.list_page(&q, token.as_deref()).await {
                Err(ProviderError::ResyncRequired) => {
                    return Err(ProviderError::Other(
                        "Google Drive refused a listing page token".into(),
                    ));
                }
                r => r?,
            };
            for file in page.files {
                let created = file.created_time;
                if let Some(item) = file.into_remote()?
                    && !item.deleted
                    && item.name.to_lowercase() == wanted
                {
                    found.push((item.name != name, created, item));
                }
            }
            token = page.next_page_token;
            if token.is_none() {
                break;
            }
        }
        found.sort_by(|a, b| (a.0, a.1, &a.2.id).cmp(&(b.0, b.1, &b.2.id)));
        Ok(found.into_iter().map(|(_, _, item)| item).collect())
    }

    /// Drive accepts duplicate names; our contract doesn't. Another client creating the
    /// same name between this check and our request still ends in a duplicate, which the
    /// engine copes with.
    pub async fn ensure_free(
        &self,
        parent: &RemoteItemId,
        name: &str,
        except: Option<&RemoteItemId>,
    ) -> ProviderResult<()> {
        let taken = self
            .named(parent, name)
            .await?
            .iter()
            .any(|i| Some(&i.id) != except);
        if taken {
            return Err(ProviderError::NameConflict);
        }
        Ok(())
    }

    /// An id for a new file. Creating with a known id is what makes a retry harmless: the
    /// second attempt gets a 409 instead of making a duplicate.
    pub async fn new_id(&self) -> ProviderResult<RemoteItemId> {
        let mut ids = self.ids.lock().await;
        if ids.is_empty() {
            let url = self.url(
                "drive/v3/files/generateIds",
                &[
                    ("count", ID_BATCH),
                    ("space", "drive"),
                    ("type", "files"),
                    ("fields", "ids"),
                ],
            );
            *ids = self.api.get_json::<GeneratedIds>(&url).await?.ids;
        }
        ids.pop()
            .map(RemoteItemId)
            .ok_or_else(|| ProviderError::Other("Google Drive generated no file ids".into()))
    }

    /// Outcome of creating `id` as `name` in `parent`. When the answer got lost, or a
    /// retry clashed with the attempt that had worked, the item itself tells whether it
    /// was created. By then a file may have been edited, which the caller has to check.
    pub async fn created(
        &self,
        id: &RemoteItemId,
        parent: &RemoteItemId,
        name: &str,
        result: ProviderResult<DriveFile>,
    ) -> ProviderResult<RemoteItem> {
        match result {
            // Created below a folder that is in the trash: `NotFound`, like the folder.
            Ok(file) => file.into_live(),
            Err(e) => {
                let clash = matches!(e, ProviderError::Http { status: 409, .. });
                if clash || e.is_transient() {
                    let item = self.item(id).await.map_err(|_| e)?;
                    // Renamed or moved since? That is for the change feed to say.
                    return Ok(RemoteItem {
                        name: name.to_owned(),
                        parent_id: Some(parent.clone()),
                        ..item
                    });
                }
                if matches!(e, ProviderError::Http { status: 400, .. }) {
                    // Possibly an id Drive no longer takes; don't run into the next one.
                    self.ids.lock().await.clear();
                }
                Err(e)
            }
        }
    }

    /// Wait before repeating something that failed with `err`.
    pub async fn pause(&self, attempt: u32, err: &ProviderError) {
        let wait = match err {
            ProviderError::Throttled {
                retry_after: Some(d),
            } => *d,
            _ => {
                let base = self.opts.retry_delay.saturating_mul(1 << attempt.min(6));
                base.mul_f64(1.0 + rand::random::<f64>() / 2.0)
                    .min(Duration::from_secs(60))
            }
        };
        tracing::warn!(attempt, wait_ms = wait.as_millis() as u64, error = %err, "retrying upload");
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(status: u16, reason: &str) -> ProviderError {
        let body = serde_json::json!({"error": {"code": status, "message": "msg",
            "errors": [{"domain": "global", "reason": reason, "message": "msg"}]}});
        map_error(ErrorResponse {
            status: StatusCode::from_u16(status).unwrap(),
            retry_after: Some(Duration::from_secs(3)),
            body: &body.to_string(),
        })
    }

    #[test]
    fn maps_errors() {
        for reason in [
            "rateLimitExceeded",
            "userRateLimitExceeded",
            "sharingRateLimitExceeded",
        ] {
            assert!(matches!(
                map(403, reason),
                ProviderError::Throttled { retry_after: Some(d) } if d.as_secs() == 3
            ));
        }
        assert!(matches!(map(429, "x"), ProviderError::Throttled { .. }));
        assert!(matches!(map(503, "x"), ProviderError::Throttled { .. }));
        for (reason, text) in [
            ("storageQuotaExceeded", "storage is full"),
            ("dailyLimitExceeded", "quota"),
            ("insufficientPermissions", "log in again"),
            ("insufficientFilePermissions", "no permission"),
            ("accessNotConfigured", "not enabled"),
            ("cannotDownloadAbusiveFile", "malware"),
            ("domainPolicy", "domainPolicy msg"),
        ] {
            let e = map(403, reason);
            assert!(!e.is_transient(), "{reason}");
            assert!(e.to_string().contains(text), "{e}");
        }
        assert!(matches!(map(404, "notFound"), ProviderError::NotFound));
        assert!(matches!(map(401, "x"), ProviderError::Unauthorized(_)));
        assert!(matches!(map(412, "x"), ProviderError::PreconditionFailed));
        assert!(matches!(
            map(409, "fileIdInUse"),
            ProviderError::Http { status: 409, .. }
        ));
        assert!(map(500, "backendError").is_transient());
    }

    #[test]
    fn errors_without_json_keep_their_text() {
        let e = map_error(ErrorResponse {
            status: StatusCode::BAD_GATEWAY,
            retry_after: None,
            body: "<html>oops",
        });
        assert_eq!(e.to_string(), "HTTP 502: <html>oops");
    }

    #[test]
    fn quotes_query_literals() {
        assert_eq!(quote(r"O'Brien\x"), r"'O\'Brien\\x'");
        assert_eq!(encode_segment("a/b c?"), "a%2Fb%20c%3F");
    }
}
