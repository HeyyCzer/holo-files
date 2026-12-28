//! HTTP client shared by the cloud providers: bearer token, concurrency limit, retry with
//! `Retry-After` and exponential backoff + jitter, throttle counting, download streaming.
//!
//! A provider supplies the URLs and an [`ErrorMapper`]; what a failed response *means* is
//! the only service-specific part.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::StreamExt;
use holo_auth::{AuthError, TokenManager};
use holo_core::{ByteStream, ProviderError, ProviderResult};
use reqwest::{Method, RequestBuilder, Response, StatusCode, redirect};
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;

/// Max silence between two reads of a download body.
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct HttpOptions {
    /// Max requests in flight (API and downloads).
    pub concurrency: usize,
    pub max_retries: u32,
    pub request_timeout: Duration,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            concurrency: 4,
            max_retries: 6,
            request_timeout: Duration::from_secs(120),
        }
    }
}

/// A response that isn't a success, as an error mapper sees it.
pub struct ErrorResponse<'a> {
    pub status: StatusCode,
    pub retry_after: Option<Duration>,
    pub body: &'a str,
}

pub type ErrorMapper = fn(ErrorResponse<'_>) -> ProviderError;

pub struct ApiClient {
    http: reqwest::Client,
    no_redirect: reqwest::Client,
    /// Downloads: no total deadline (a large range takes as long as it needs), only a
    /// limit on silence between reads.
    download: reqwest::Client,
    tokens: Arc<TokenManager>,
    limiter: Semaphore,
    throttled: AtomicU64,
    max_retries: u32,
    map_error: ErrorMapper,
}

/// Only names the host: some URLs (upload sessions, downloads) work without credentials,
/// so they must not end up in logs.
pub fn net(e: reqwest::Error) -> ProviderError {
    let host = e.url().and_then(|u| u.host_str()).map(str::to_owned);
    let e = e.without_url();
    ProviderError::Network(match host {
        Some(host) => format!("{e} ({host})"),
        None => e.to_string(),
    })
}

fn sign_in_error(e: AuthError) -> ProviderError {
    match e {
        AuthError::Http(e) => net(e),
        e if e.is_transient() => ProviderError::Network(e.to_string()),
        e => ProviderError::Unauthorized(e.to_string()),
    }
}

fn retry_after(resp: &Response) -> Option<Duration> {
    resp.headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

fn backoff(attempt: u32) -> Duration {
    let base = 500u64.saturating_mul(1 << attempt.min(6));
    let jitter = rand::random::<u64>() % (base / 2 + 1);
    Duration::from_millis((base + jitter).min(60_000))
}

/// What to do when a request may or may not have been carried out: no answer, or a server
/// error.
#[derive(Clone, Copy, PartialEq)]
enum Repeat {
    Always,
    /// Leave it to the caller. By the time of the second attempt someone else may have
    /// changed the item, which repeating a move, an edit or a deletion would undo.
    IfRefused,
}

type Build<'a> = &'a (dyn Fn(&reqwest::Client) -> RequestBuilder + Send + Sync);

impl ApiClient {
    pub fn new(
        tokens: Arc<TokenManager>,
        opts: &HttpOptions,
        map_error: ErrorMapper,
    ) -> ProviderResult<Self> {
        let builder = || {
            reqwest::Client::builder()
                .user_agent(concat!("holo-files/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(20))
        };
        let api = |policy| {
            builder()
                .timeout(opts.request_timeout)
                .redirect(policy)
                .build()
                .map_err(net)
        };
        Ok(Self {
            http: api(redirect::Policy::limited(5))?,
            no_redirect: api(redirect::Policy::none())?,
            download: builder()
                .read_timeout(DOWNLOAD_READ_TIMEOUT)
                .redirect(redirect::Policy::limited(5))
                .build()
                .map_err(net)?,
            tokens,
            limiter: Semaphore::new(opts.concurrency.max(1)),
            throttled: AtomicU64::new(0),
            max_retries: opts.max_retries,
            map_error,
        })
    }

    /// Throttling responses (429/503 and the like) seen so far.
    pub fn throttle_count(&self) -> u64 {
        self.throttled.load(Ordering::Relaxed)
    }

    /// Map a non-success response to a [`ProviderError`].
    pub async fn error_from(&self, resp: Response) -> ProviderError {
        let status = resp.status();
        let retry_after = retry_after(&resp);
        let body = resp.text().await.unwrap_or_default();
        (self.map_error)(ErrorResponse {
            status,
            retry_after,
            body: &body,
        })
    }

    /// Core retry loop; `build` is called once per attempt. Success and redirect
    /// statuses are returned, everything else becomes an error.
    async fn execute(
        &self,
        client: &reqwest::Client,
        authenticated: bool,
        repeat: Repeat,
        build: Build<'_>,
    ) -> ProviderResult<Response> {
        let mut refreshed = false;
        let mut attempt = 0;
        loop {
            let token = if authenticated {
                match self.tokens.access_token().await.map_err(sign_in_error) {
                    Ok(t) => Ok(Some(t)),
                    Err(e) if e.is_transient() => Err(e),
                    Err(e) => return Err(e),
                }
            } else {
                Ok(None)
            };
            let started = std::time::Instant::now();
            let sent = token.is_ok();
            let result = match token {
                Ok(token) => {
                    let _permit = self
                        .limiter
                        .acquire()
                        .await
                        .expect("semaphore never closed");
                    let mut rb = build(client);
                    if let Some(t) = &token {
                        rb = rb.bearer_auth(t);
                    }
                    rb.send().await.map_err(net)
                }
                Err(e) => Err(e),
            };
            let err = match result {
                Ok(resp) if resp.status().is_success() || resp.status().is_redirection() => {
                    tracing::trace!(status = %resp.status(), ms = started.elapsed().as_millis() as u64, url = %resp.url().path(), "request");
                    return Ok(resp);
                }
                Ok(resp) => {
                    tracing::debug!(status = %resp.status(), url = %resp.url().path(), "request error");
                    self.error_from(resp).await
                }
                Err(e) => e,
            };
            if matches!(err, ProviderError::Throttled { .. }) {
                self.throttled.fetch_add(1, Ordering::Relaxed);
            }
            match &err {
                ProviderError::Unauthorized(_) if authenticated && !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate().await;
                    continue;
                }
                e if e.is_transient()
                    && attempt < self.max_retries
                    && (repeat == Repeat::Always
                        || !sent
                        || matches!(e, ProviderError::Throttled { .. })) =>
                {
                    let wait = match e {
                        ProviderError::Throttled {
                            retry_after: Some(d),
                        } => *d,
                        _ => backoff(attempt),
                    };
                    tracing::warn!(attempt, wait_ms = wait.as_millis() as u64, error = %e, "retrying request");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                _ => return Err(err),
            }
        }
    }

    /// Authenticated API request; `customize` adds the body and headers.
    pub async fn send(
        &self,
        method: Method,
        url: &str,
        customize: impl Fn(RequestBuilder) -> RequestBuilder + Send + Sync,
    ) -> ProviderResult<Response> {
        let repeat = match method {
            Method::PATCH | Method::DELETE => Repeat::IfRefused,
            _ => Repeat::Always,
        };
        self.execute(&self.http, true, repeat, &|c| {
            customize(c.request(method.clone(), url))
        })
        .await
    }

    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> ProviderResult<T> {
        json(self.send(Method::GET, url, |rb| rb).await?).await
    }

    /// Request a pre-authenticated URL (upload session) without the bearer token.
    pub async fn unauthenticated(
        &self,
        method: Method,
        url: &str,
        customize: impl Fn(RequestBuilder) -> RequestBuilder + Send + Sync,
    ) -> ProviderResult<Response> {
        self.execute(&self.http, false, Repeat::Always, &|c| {
            customize(c.request(method.clone(), url))
        })
        .await
    }

    /// Stream `range` of `url` (`None`: all of it). The body may take as long as it keeps
    /// flowing. `authenticated: false` for pre-authenticated CDN URLs.
    pub async fn download(
        &self,
        url: &str,
        authenticated: bool,
        range: Option<Range<u64>>,
    ) -> ProviderResult<ByteStream> {
        let resp = self
            .execute(&self.download, authenticated, Repeat::Always, &|c| {
                let rb = c.get(url);
                match &range {
                    Some(r) if r.end > r.start => {
                        rb.header("Range", format!("bytes={}-{}", r.start, r.end - 1))
                    }
                    _ => rb,
                }
            })
            .await?;
        // A 200 to a ranged request means the server ignored Range: drop the prefix so
        // callers always receive bytes starting at `range.start`.
        let mut skip = match &range {
            Some(r) if resp.status() == StatusCode::OK && r.start > 0 => {
                tracing::debug!("server ignored Range; skipping {} bytes", r.start);
                r.start
            }
            _ => 0,
        };
        let stream = resp.bytes_stream().filter_map(move |r| {
            let out = match r {
                Err(e) => Some(Err(net(e))),
                Ok(chunk) if skip >= chunk.len() as u64 => {
                    skip -= chunk.len() as u64;
                    None
                }
                Ok(chunk) => {
                    let start = std::mem::take(&mut skip) as usize;
                    Some(Ok(chunk.slice(start..)))
                }
            };
            futures::future::ready(out)
        });
        Ok(Box::pin(stream))
    }

    /// GET an endpoint that answers with a redirect and return its `Location`.
    pub async fn redirect_location(&self, url: &str) -> ProviderResult<String> {
        let resp = self
            .execute(&self.no_redirect, true, Repeat::Always, &|c| c.get(url))
            .await?;
        resp.headers()
            .get("Location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| {
                ProviderError::Other(format!("expected redirect, got {}", resp.status()))
            })
    }
}

/// Parse a response body.
pub async fn json<T: DeserializeOwned>(resp: Response) -> ProviderResult<T> {
    resp.json().await.map_err(net)
}
