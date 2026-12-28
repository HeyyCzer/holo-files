//! Microsoft Graph on top of [`ApiClient`]: error mapping and `If-Match` helpers.

use std::{sync::Arc, time::Duration};

use holo_auth::TokenManager;
use holo_core::{ProviderError, ProviderResult};
use holo_http::{ApiClient, ErrorResponse, HttpOptions};
use reqwest::{Method, Response, StatusCode};
use serde::de::DeserializeOwned;

use crate::dto::GraphErrorBody;

pub const GRAPH: &str = "https://graph.microsoft.com/v1.0";

#[derive(Debug, Clone)]
pub struct GraphOptions {
    /// Max requests in flight to Graph (and to the download CDN).
    pub concurrency: usize,
    pub max_retries: u32,
    pub request_timeout: Duration,
    /// Simple PUT upload threshold; above it an upload session is used.
    pub simple_upload_max: u64,
    /// Upload session chunk size; rounded down to a multiple of 320 KiB.
    pub chunk_size: u64,
}

impl Default for GraphOptions {
    fn default() -> Self {
        let http = HttpOptions::default();
        Self {
            concurrency: http.concurrency,
            max_retries: http.max_retries,
            request_timeout: http.request_timeout,
            simple_upload_max: 4 * 1024 * 1024,
            chunk_size: 10 * 1024 * 1024,
        }
    }
}

pub struct GraphClient {
    pub api: ApiClient,
    pub opts: GraphOptions,
}

fn map_error(r: ErrorResponse<'_>) -> ProviderError {
    let (code, message) = serde_json::from_str::<GraphErrorBody>(r.body)
        .map(|b| (b.error.code, b.error.message.unwrap_or_default()))
        .unwrap_or_else(|_| (String::new(), r.body.chars().take(300).collect()));
    match r.status {
        StatusCode::NOT_FOUND => ProviderError::NotFound,
        StatusCode::CONFLICT => ProviderError::NameConflict,
        StatusCode::PRECONDITION_FAILED => ProviderError::PreconditionFailed,
        StatusCode::GONE => ProviderError::ResyncRequired,
        StatusCode::UNAUTHORIZED => ProviderError::Unauthorized(message),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            ProviderError::Throttled {
                retry_after: r.retry_after,
            }
        }
        _ if code == "resyncRequired" => ProviderError::ResyncRequired,
        s => ProviderError::Http {
            status: s.as_u16(),
            message: format!("{code} {message}").trim().to_owned(),
        },
    }
}

impl GraphClient {
    pub fn new(tokens: Arc<TokenManager>, opts: GraphOptions) -> ProviderResult<Self> {
        let http = HttpOptions {
            concurrency: opts.concurrency,
            max_retries: opts.max_retries,
            request_timeout: opts.request_timeout,
        };
        Ok(Self {
            api: ApiClient::new(tokens, &http, map_error)?,
            opts,
        })
    }

    pub async fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<&serde_json::Value>,
        if_match: Option<&str>,
    ) -> ProviderResult<Response> {
        self.api
            .send(method, url, |mut rb| {
                if let Some(b) = body {
                    rb = rb.json(b);
                }
                if let Some(tag) = if_match {
                    rb = rb.header("If-Match", tag);
                }
                rb
            })
            .await
    }

    pub async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        body: Option<&serde_json::Value>,
        if_match: Option<&str>,
    ) -> ProviderResult<T> {
        holo_http::json(self.send(method, url, body, if_match).await?).await
    }

    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> ProviderResult<T> {
        self.api.get_json(url).await
    }

    /// Authenticated PUT of raw bytes (simple upload).
    pub async fn put_bytes(
        &self,
        url: &str,
        data: bytes::Bytes,
        if_match: Option<&str>,
    ) -> ProviderResult<Response> {
        self.api
            .send(Method::PUT, url, |rb| {
                let rb = rb
                    .header("Content-Type", "application/octet-stream")
                    .body(data.clone());
                match if_match {
                    Some(tag) => rb.header("If-Match", tag),
                    None => rb,
                }
            })
            .await
    }
}
