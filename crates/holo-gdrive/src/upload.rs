//! Single-request (multipart) and resumable uploads.

use std::{io::SeekFrom, path::Path, time::SystemTime};

use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use holo_core::{
    ContentHash, HashAlgo, ProviderError, ProviderResult, RemoteItem, RemoteItemId, UploadRequest,
    UploadTarget,
};
use holo_http::ApiClient;
use reqwest::{Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{check_name, client::DriveClient, dto::DriveFile};

/// Drive requires session chunks to be multiples of 256 KiB.
const CHUNK_UNIT: u64 = 256 * 1024;
const CHUNK_MAX: u64 = 64 * 1024 * 1024;
/// Upload sessions started for one upload when Drive keeps forgetting them.
const MAX_SESSIONS: u32 = 3;
const BINARY: &str = "application/octet-stream";
/// Stands for a revision that is no longer the current one; no real revision is called so.
const SUPERSEDED: &str = "";

/// The local file, as it was when the upload started.
struct Source<'a> {
    path: &'a Path,
    size: u64,
    modified: SystemTime,
}

impl<'a> Source<'a> {
    async fn open(req: &UploadRequest<'a>) -> ProviderResult<Self> {
        let meta = tokio::fs::metadata(req.source).await?;
        let source = Self {
            path: req.source,
            size: req.size,
            modified: meta.modified()?,
        };
        source.check().await?;
        Ok(source)
    }

    /// Fails if the file was written to meanwhile: what we read may be half old, half new.
    async fn check(&self) -> ProviderResult<()> {
        let meta = tokio::fs::metadata(self.path).await?;
        if meta.len() != self.size || meta.modified()? != self.modified {
            return Err(std::io::Error::other("file changed while uploading").into());
        }
        Ok(())
    }

    async fn read_all(&self) -> ProviderResult<Bytes> {
        let data = tokio::fs::read(self.path).await?;
        self.check().await?;
        if data.len() as u64 != self.size {
            return Err(std::io::Error::other("file changed while uploading").into());
        }
        Ok(data.into())
    }

    fn modified_time(&self) -> String {
        DateTime::<Utc>::from(self.modified).to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    async fn hash(&self) -> ProviderResult<Option<ContentHash>> {
        let path = self.path.to_owned();
        let hash =
            tokio::task::spawn_blocking(move || holo_core::hash::hash_file(&path, HashAlgo::Md5))
                .await
                .map_err(|e| ProviderError::Other(e.to_string()))??;
        Ok(hash)
    }

    /// Whether `item` already has exactly this content.
    async fn matches(&self, item: &RemoteItem) -> ProviderResult<bool> {
        Ok(item.hash.is_some() && item.hash == self.hash().await?)
    }

    /// `item`, which we created from this file, as it was before somebody edited it.
    /// Reporting the edited content as the outcome of our upload would hide the edit.
    async fn as_first_uploaded(&self, item: RemoteItem) -> ProviderResult<RemoteItem> {
        let hash = self.hash().await?;
        // The file on disk has to be what we sent.
        self.check().await?;
        Ok(RemoteItem {
            size: self.size,
            modified: self.modified.into(),
            etag: Some(SUPERSEDED.into()),
            ctag: Some(SUPERSEDED.into()),
            hash,
            ..item
        })
    }
}

/// Type of a new file. Drive takes the media type literally, and one it can't preview
/// makes the file useless in its web interface.
fn media_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    match ext.to_ascii_lowercase().as_str() {
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "text/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        _ => BINARY,
    }
}

/// What to send where, apart from the bytes.
struct Plan<'a> {
    /// The existing file to replace; `None` creates one.
    id: Option<&'a RemoteItemId>,
    metadata: Value,
    media_type: String,
}

impl Plan<'_> {
    fn method(&self) -> Method {
        match self.id {
            Some(_) => Method::PATCH,
            None => Method::POST,
        }
    }

    fn url(&self, client: &DriveClient, upload_type: &str) -> String {
        client.upload_url(self.id.map(RemoteItemId::as_str), upload_type)
    }
}

pub async fn upload(client: &DriveClient, req: UploadRequest<'_>) -> ProviderResult<RemoteItem> {
    let source = Source::open(&req).await?;
    match req.target {
        UploadTarget::New { parent, name } => create(client, &source, parent, name).await,
        UploadTarget::Replace { id, if_match } => replace(client, &source, id, if_match).await,
    }
}

async fn create(
    client: &DriveClient,
    source: &Source<'_>,
    parent: &RemoteItemId,
    name: &str,
) -> ProviderResult<RemoteItem> {
    check_name(name)?;
    client.ensure_free(parent, name, None).await?;
    let id = client.new_id().await?;
    let plan = Plan {
        id: None,
        metadata: json!({
            "id": id.as_str(),
            "name": name,
            "parents": [parent.as_str()],
            "modifiedTime": source.modified_time(),
        }),
        media_type: media_type(name).into(),
    };
    let result = if source.size <= client.opts.simple_upload_max {
        multipart(client, &client.api, &plan, source.read_all().await?).await
    } else {
        create_in_session(client, &plan, source).await
    };
    let lost = result.is_err();
    let item = client.created(&id, parent, name, result).await?;
    if lost && !source.matches(&item).await? {
        return source.as_first_uploaded(item).await;
    }
    Ok(item)
}

async fn create_in_session(
    client: &DriveClient,
    plan: &Plan<'_>,
    source: &Source<'_>,
) -> ProviderResult<DriveFile> {
    // Restarting with the same id is safe: a lost session that had finished after all
    // shows up as a 409.
    for _ in 0..MAX_SESSIONS {
        let session = start_session(client, &client.api, plan, source.size).await?;
        if let Some(file) = send_chunks(client, &session, source, None).await? {
            return Ok(file);
        }
    }
    Err(session_lost())
}

fn session_lost() -> ProviderError {
    ProviderError::Other("Google Drive keeps dropping the upload session".into())
}

/// Drive v3 has no `If-Match`, so the revision is compared before each attempt, and once
/// more before the chunk that completes a session. Remaining window: a change landing
/// between that check and the end of our request (one round trip plus at most one chunk)
/// is overwritten; it stays in the file's revision history.
async fn replace(
    client: &DriveClient,
    source: &Source<'_>,
    id: &RemoteItemId,
    if_match: Option<&str>,
) -> ProviderResult<RemoteItem> {
    let simple = source.size <= client.opts.simple_upload_max;
    let mut attempt = 0;
    let mut sessions = 0;
    loop {
        let current = client.file(id).await?;
        let media_type = current.mime_type.clone().unwrap_or(BINARY.into());
        let current = current.into_live()?;
        if current.is_dir() {
            return Err(ProviderError::Other(format!("{id} is a folder")));
        }
        if differs(&current, if_match) {
            // It may well be ours, from an attempt (or a run) whose answer got lost.
            if source.matches(&current).await? {
                return Ok(current);
            }
            return Err(ProviderError::PreconditionFailed);
        }
        let plan = Plan {
            id: Some(id),
            metadata: json!({ "modifiedTime": source.modified_time() }),
            media_type,
        };
        let started = if simple {
            multipart(client, &client.once, &plan, source.read_all().await?)
                .await
                .map(Ok)
        } else {
            start_session(client, &client.once, &plan, source.size)
                .await
                .map(Err)
        };
        let session = match started {
            Ok(Ok(file)) => return file.into_live(),
            Ok(Err(session)) => session,
            Err(e) if e.is_transient() && attempt < client.opts.max_retries => {
                client.pause(attempt, &e).await;
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        match send_chunks(client, &session, source, Some((id, if_match))).await {
            Ok(Some(file)) => return file.into_live(),
            Ok(None) => {
                sessions += 1;
                if sessions >= MAX_SESSIONS {
                    return Err(session_lost());
                }
            }
            Err(e) if e.is_transient() => {
                // The last answer may be all that got lost.
                return match client.item(id).await {
                    Ok(item) if source.matches(&item).await? => Ok(item),
                    _ => Err(e),
                };
            }
            Err(e) => return Err(e),
        }
    }
}

fn differs(item: &RemoteItem, if_match: Option<&str>) -> bool {
    if_match.is_some() && item.etag.as_deref() != if_match
}

/// Metadata and content in one `multipart/related` request.
async fn multipart(
    client: &DriveClient,
    api: &ApiClient,
    plan: &Plan<'_>,
    data: Bytes,
) -> ProviderResult<DriveFile> {
    let boundary = format!("holo-{:032x}", rand::random::<u128>());
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{}\r\n--{boundary}\r\nContent-Type: {}\r\n\r\n",
        plan.metadata, plan.media_type
    )
    .into_bytes();
    body.extend_from_slice(&data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let body = Bytes::from(body);
    let content_type = format!("multipart/related; boundary={boundary}");
    let resp = api
        .send(plan.method(), &plan.url(client, "multipart"), |rb| {
            rb.header("Content-Type", &content_type).body(body.clone())
        })
        .await?;
    holo_http::json(resp).await
}

/// Open a resumable session and return its URL.
async fn start_session(
    client: &DriveClient,
    api: &ApiClient,
    plan: &Plan<'_>,
    size: u64,
) -> ProviderResult<String> {
    let resp = api
        .send(plan.method(), &plan.url(client, "resumable"), |rb| {
            rb.header("X-Upload-Content-Type", &plan.media_type)
                .header("X-Upload-Content-Length", size.to_string())
                .json(&plan.metadata)
        })
        .await?;
    resp.headers()
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| ProviderError::Other("Google Drive opened no upload session".into()))
}

enum Reply {
    Done(Box<DriveFile>),
    /// The session has everything before this offset.
    Resume(u64),
    /// The session no longer exists.
    Gone,
}

async fn read_reply(client: &DriveClient, r: ProviderResult<Response>) -> ProviderResult<Reply> {
    let resp = match r {
        Ok(resp) => resp,
        Err(ProviderError::NotFound | ProviderError::Http { status: 410, .. }) => {
            return Ok(Reply::Gone);
        }
        Err(e) => return Err(e),
    };
    match resp.status() {
        StatusCode::OK | StatusCode::CREATED => {
            Ok(Reply::Done(Box::new(holo_http::json(resp).await?)))
        }
        // "Resume Incomplete" here, not a redirect: it has no Location.
        StatusCode::PERMANENT_REDIRECT => match resp.headers().get("Range") {
            None => Ok(Reply::Resume(0)),
            Some(v) => v
                .to_str()
                .ok()
                .and_then(|s| s.rsplit_once('-')?.1.trim().parse::<u64>().ok())
                .map(|last| Reply::Resume(last + 1))
                .ok_or_else(|| ProviderError::Other("bad Range in upload session".into())),
        },
        _ => Err(client.once.error_from(resp).await),
    }
}

/// Send the file through a session; `None` if the session got lost. `guard` is the file
/// being replaced and the revision it must still have when the last chunk goes out.
async fn send_chunks(
    client: &DriveClient,
    session: &str,
    source: &Source<'_>,
    guard: Option<(&RemoteItemId, Option<&str>)>,
) -> ProviderResult<Option<DriveFile>> {
    let result = run_session(client, session, source, guard).await;
    if let Err(e) = &result
        && !e.is_transient()
    {
        // Best effort: release the server-side session.
        let _ = client
            .once
            .unauthenticated(Method::DELETE, session, |rb| rb)
            .await;
    }
    result
}

async fn run_session(
    client: &DriveClient,
    session: &str,
    source: &Source<'_>,
    guard: Option<(&RemoteItemId, Option<&str>)>,
) -> ProviderResult<Option<DriveFile>> {
    let chunk = client.opts.chunk_size.clamp(CHUNK_UNIT, CHUNK_MAX) / CHUNK_UNIT * CHUNK_UNIT;
    let total = source.size;
    let mut file = tokio::fs::File::open(source.path).await?;
    let mut offset = 0u64;
    // End of the furthest chunk sent: the session can't have more than that.
    let mut sent = 0u64;
    let mut failures = 0u32;
    // After a failure only the session knows how much arrived, so ask before sending on.
    let mut ask = false;

    loop {
        let asked = std::mem::take(&mut ask);
        let reply = if asked {
            client
                .once
                .unauthenticated(Method::PUT, session, |rb| {
                    rb.header("Content-Range", format!("bytes */{total}"))
                        .header("Content-Length", "0")
                })
                .await
        } else {
            let len = chunk.min(total - offset);
            let end = offset + len;
            let mut buf = vec![0u8; len as usize];
            file.seek(SeekFrom::Start(offset)).await?;
            file.read_exact(&mut buf).await?;
            let data = Bytes::from(buf);
            if end == total {
                source.check().await?;
                if let Some((id, if_match)) = guard
                    && differs(&client.item(id).await?, if_match)
                {
                    return Err(ProviderError::PreconditionFailed);
                }
            }
            tracing::debug!(offset, end, total, "upload chunk");
            sent = sent.max(end);
            client
                .once
                .unauthenticated(Method::PUT, session, |rb| {
                    rb.header(
                        "Content-Range",
                        format!("bytes {offset}-{}/{total}", end - 1),
                    )
                    .header("Content-Length", len.to_string())
                    .body(data.clone())
                })
                .await
        };
        let failure = match read_reply(client, reply).await {
            Ok(Reply::Done(file)) => return Ok(Some(*file)),
            Ok(Reply::Gone) => return Ok(None),
            Ok(Reply::Resume(next)) if next > sent => {
                return Err(ProviderError::Other(format!(
                    "upload session claims {next} bytes, but only {sent} were sent"
                )));
            }
            Ok(Reply::Resume(next)) => {
                let stalled = next == total || (!asked && next <= offset);
                if next > offset && next < total {
                    failures = 0;
                }
                offset = next;
                if !stalled {
                    continue;
                }
                ProviderError::Network("upload session makes no progress".into())
            }
            Err(e) if e.is_transient() => e,
            Err(e) => return Err(e),
        };
        if failures >= client.opts.max_retries {
            return Err(failure);
        }
        client.pause(failures, &failure).await;
        failures += 1;
        ask = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_types_by_extension() {
        assert_eq!(media_type("Report.PDF"), "application/pdf");
        assert_eq!(media_type("noext"), BINARY);
        assert_eq!(media_type("a.weird"), BINARY);
    }
}
