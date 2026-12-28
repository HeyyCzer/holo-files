//! An in-process Drive: enough of API v3 over real HTTP to test the provider, and
//! whatever is built on it, against the behaviour that matters for syncing.
//!
//! It is stricter than it is complete: a request the provider has no business sending
//! gets an error instead of a guess.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use chrono::{DateTime, SecondsFormat, Utc};
use holo_auth::{AuthResult, OAuthConfig, TokenManager, TokenSet, TokenStore};
use holo_core::{HashAlgo, ProviderResult, hash::hasher_for};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

use crate::{DriveOptions, GoogleDriveProvider, dto::FOLDER_MIME};

/// Id of My Drive.
pub const ROOT: &str = "0AFakeMyDriveRootPVA";
const CHUNK_UNIT: usize = 256 * 1024;

/// A file or folder as the fake stores it.
#[derive(Debug, Clone)]
pub struct FakeFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub parent: Option<String>,
    pub content: Vec<u8>,
    pub modified: DateTime<Utc>,
    pub created: DateTime<Utc>,
    /// Trashed itself, as opposed to lying in a trashed folder.
    pub trashed: bool,
    pub can_download: bool,
    /// By the user, as opposed to someone who shares the folder: only owners can trash.
    pub owned: bool,
    /// Whether the user may remove it from its folder although it isn't theirs.
    pub can_take_out: bool,
    pub head_revision: u64,
    /// Bumped by everything, even a mere view.
    pub version: u64,
}

impl FakeFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    fn is_blob(&self) -> bool {
        !self.mime_type.starts_with("application/vnd.google-apps.")
    }
}

/// How a request goes wrong.
#[derive(Debug, Clone)]
pub enum Fault {
    /// Answer with this error without doing anything.
    Reply {
        status: u16,
        reason: &'static str,
        /// Seconds.
        retry_after: Option<u64>,
    },
    /// Close the connection without doing anything.
    DropBefore,
    /// Do what was asked, then close the connection instead of answering.
    DropAfter,
    /// Session chunk: store only the first bytes, then close the connection.
    KeepBytes(usize),
}

impl Fault {
    /// An error reply without `Retry-After`.
    pub fn status(status: u16, reason: &'static str) -> Self {
        Self::Reply {
            status,
            reason,
            retry_after: None,
        }
    }

    /// The 403 Drive throttles with, asking for no wait so tests stay fast.
    pub fn rate_limit() -> Self {
        Self::Reply {
            status: 403,
            reason: "userRateLimitExceeded",
            retry_after: Some(0),
        }
    }
}

/// A request the fake received.
#[derive(Debug, Clone)]
pub struct FakeRequest {
    pub method: String,
    /// Raw path and query.
    pub target: String,
    /// Names in lowercase.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl FakeRequest {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// Decoded query parameter.
    pub fn query(&self, name: &str) -> Option<String> {
        let (_, query) = self.target.split_once('?')?;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    }

    fn matches(&self, method: &str, target: &str) -> bool {
        self.method == method && self.target.contains(target)
    }

    fn json(&self) -> Result<Value, Reply> {
        serde_json::from_slice(&self.body).map_err(|_| error(400, "parseError", "bad JSON body"))
    }
}

struct Rule {
    method: String,
    target: String,
    times: u32,
    fault: Fault,
}

struct Hook {
    method: String,
    target: String,
    /// Matching requests to let through first.
    skip: u32,
    run: Box<dyn FnOnce() + Send>,
}

struct Session {
    /// The file to replace, if any.
    target: Option<String>,
    metadata: Value,
    mime: String,
    fields: Option<String>,
    total: usize,
    data: Vec<u8>,
    done: Option<Value>,
}

struct State {
    base: String,
    files: BTreeMap<String, FakeFile>,
    /// Ids handed out by `generateIds` or used internally.
    counter: u64,
    issued: HashSet<String>,
    clock: DateTime<Utc>,
    /// Ids in the order they changed; `None` is a change of a shared drive.
    feed: Vec<Option<String>>,
    /// Oldest change token still accepted.
    oldest_change: usize,
    /// Listing continuations: the query and the ids still to return.
    pages: HashMap<String, (String, Vec<String>)>,
    sessions: HashMap<String, Session>,
    token: u64,
    rules: Vec<Rule>,
    hooks: Vec<Hook>,
    requests: Vec<FakeRequest>,
    /// When `edit` last changed a file.
    edited: HashMap<String, Instant>,
    overwritten: Vec<(Vec<u8>, Duration)>,
    grouped_queries_broken: bool,
    incomplete_search: bool,
}

struct Server(tokio::task::JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Handle on a running fake; clones share it, and the last one dropped stops it.
#[derive(Clone)]
pub struct FakeDrive {
    state: Arc<Mutex<State>>,
    base: String,
    _server: Arc<Server>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Credentials that never leave memory.
struct MemoryStore(Mutex<Option<TokenSet>>);

impl TokenStore for MemoryStore {
    fn load(&self, _key: &str) -> AuthResult<Option<TokenSet>> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, _key: &str, tokens: &TokenSet) -> AuthResult<()> {
        *self.0.lock().unwrap() = Some(tokens.clone());
        Ok(())
    }
    fn delete(&self, _key: &str) -> AuthResult<()> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

impl FakeDrive {
    /// Start an empty drive on a free local port.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let clock = DateTime::from_timestamp(1_767_225_600, 0).expect("valid time");
        let root = FakeFile {
            id: ROOT.into(),
            name: "My Drive".into(),
            mime_type: FOLDER_MIME.into(),
            parent: None,
            content: Vec::new(),
            modified: clock,
            created: clock,
            trashed: false,
            can_download: true,
            owned: true,
            can_take_out: true,
            head_revision: 1,
            version: 1,
        };
        let state = Arc::new(Mutex::new(State {
            base: base.clone(),
            files: [(ROOT.to_owned(), root)].into(),
            counter: 0,
            issued: HashSet::new(),
            clock,
            feed: Vec::new(),
            oldest_change: 1,
            pages: HashMap::new(),
            sessions: HashMap::new(),
            token: 1,
            rules: Vec::new(),
            hooks: Vec::new(),
            requests: Vec::new(),
            edited: HashMap::new(),
            overwritten: Vec::new(),
            grouped_queries_broken: false,
            incomplete_search: false,
        }));
        let shared = state.clone();
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { return };
                        connections.spawn(serve(stream, shared.clone()));
                    }
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        Self {
            state,
            base,
            _server: Arc::new(Server(server)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Options pointing here, with waits short enough for tests.
    pub fn options(&self) -> DriveOptions {
        DriveOptions {
            api_base: self.base.clone(),
            max_retries: 3,
            retry_delay: Duration::from_millis(2),
            request_timeout: Duration::from_secs(10),
            ..Default::default()
        }
    }

    /// Credentials this drive accepts.
    pub fn tokens(&self) -> Arc<TokenManager> {
        let config = OAuthConfig {
            token_url: format!("{}/token", self.base),
            ..crate::oauth_config("fake-client", None)
        };
        let store = MemoryStore(Mutex::new(Some(TokenSet {
            access_token: format!("token-{}", self.lock().token),
            refresh_token: Some("refresh".into()),
            expires_at: Utc::now() + chrono::Duration::hours(1),
            scope: None,
        })));
        Arc::new(TokenManager::new(
            config,
            reqwest::Client::new(),
            Arc::new(store),
            "fake",
        ))
    }

    pub async fn provider(&self) -> ProviderResult<GoogleDriveProvider> {
        self.provider_with(self.options()).await
    }

    pub async fn provider_with(&self, opts: DriveOptions) -> ProviderResult<GoogleDriveProvider> {
        GoogleDriveProvider::connect(self.tokens(), opts).await
    }

    // --- What a user does in the browser ---

    pub fn add_file(&self, parent: &str, name: &str, content: impl AsRef<[u8]>) -> String {
        self.add(parent, name, "application/octet-stream", content.as_ref())
    }

    pub fn add_folder(&self, parent: &str, name: &str) -> String {
        self.add(parent, name, FOLDER_MIME, &[])
    }

    /// Any type, e.g. `application/vnd.google-apps.document`.
    pub fn add(&self, parent: &str, name: &str, mime_type: &str, content: &[u8]) -> String {
        let mut s = self.lock();
        assert!(s.files.contains_key(parent), "no folder {parent}");
        let id = s.next_id();
        s.insert(&id, name, mime_type, parent, content.to_vec(), None);
        id
    }

    pub fn edit(&self, id: &str, content: impl AsRef<[u8]>) {
        self.change(id, |f, now| {
            f.content = content.as_ref().to_vec();
            f.head_revision += 1;
            f.modified = now;
        });
        self.lock().edited.insert(id.to_owned(), Instant::now());
    }

    pub fn rename(&self, id: &str, name: &str) {
        self.change(id, |f, _| f.name = name.to_owned());
    }

    /// Does nothing if that is in the folder itself.
    pub fn move_to(&self, id: &str, parent: &str) {
        if self.lock().is_in(parent, id) {
            return;
        }
        self.change(id, |f, _| f.parent = Some(parent.to_owned()));
    }

    pub fn trash(&self, id: &str) {
        self.change(id, |f, _| f.trashed = true);
    }

    pub fn untrash(&self, id: &str) {
        self.change(id, |f, _| f.trashed = false);
    }

    /// Look at a file: a new version and a change entry, but no actual change.
    pub fn view(&self, id: &str) {
        self.change(id, |_, _| {});
    }

    pub fn set_can_download(&self, id: &str, allowed: bool) {
        self.change(id, |f, _| f.can_download = allowed);
    }

    /// Hand a file to someone else; `can_take_out` as in [`FakeFile`].
    pub fn give_away(&self, id: &str, can_take_out: bool) {
        self.change(id, |f, _| {
            f.owned = false;
            f.can_take_out = can_take_out;
        });
    }

    /// Delete for good, contents included. Only `id` itself shows up in the change feed.
    pub fn remove(&self, id: &str) {
        let mut s = self.lock();
        let mut doomed = vec![id.to_owned()];
        while let Some(d) = doomed.pop() {
            s.files.remove(&d).expect("file exists");
            doomed.extend(
                s.files
                    .values()
                    .filter(|f| f.parent.as_deref() == Some(&d))
                    .map(|f| f.id.clone()),
            );
        }
        s.feed.push(Some(id.to_owned()));
    }

    /// A change entry about a shared drive rather than a file.
    pub fn change_shared_drive(&self) {
        self.lock().feed.push(None);
    }

    fn change(&self, id: &str, f: impl FnOnce(&mut FakeFile, DateTime<Utc>)) {
        let mut s = self.lock();
        let now = s.tick();
        let file = s.files.get_mut(id).expect("file exists");
        f(file, now);
        file.version += 1;
        s.feed.push(Some(id.to_owned()));
    }

    // --- Inspection ---

    pub fn file(&self, id: &str) -> Option<FakeFile> {
        self.lock().files.get(id).cloned()
    }

    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        self.file(id).map(|f| f.content)
    }

    /// Contents set with `edit` that a client replaced so soon afterwards.
    pub fn overwritten_within(&self, time: Duration) -> Vec<Vec<u8>> {
        let s = self.lock();
        let soon = s.overwritten.iter().filter(|(_, after)| *after < time);
        soon.map(|(content, _)| content.clone()).collect()
    }

    /// What is in a folder and not in the trash, by name.
    pub fn children(&self, parent: &str) -> Vec<FakeFile> {
        let mut found: Vec<_> = self
            .lock()
            .files
            .values()
            .filter(|f| f.parent.as_deref() == Some(parent) && !f.trashed)
            .cloned()
            .collect();
        found.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        found
    }

    /// The live item at a `/`-separated path below My Drive.
    pub fn find(&self, path: &str) -> Option<FakeFile> {
        let mut item = self.file(ROOT)?;
        for name in path.split('/').filter(|s| !s.is_empty()) {
            item = self
                .children(&item.id)
                .into_iter()
                .find(|f| f.name == name)?;
        }
        Some(item)
    }

    /// Requests received so far, in order.
    pub fn requests(&self) -> Vec<FakeRequest> {
        self.lock().requests.clone()
    }

    pub fn clear_requests(&self) {
        self.lock().requests.clear();
    }

    /// Requests with this method whose raw path and query contain `target`.
    pub fn count(&self, method: &str, target: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|r| r.matches(method, target))
            .count()
    }

    // --- Trouble ---

    /// Make the next `times` matching requests fail (see [`FakeDrive::count`] for how
    /// they are matched). Session chunks contain `upload_id=`.
    pub fn fail(&self, method: &str, target: &str, times: u32, fault: Fault) {
        self.lock().rules.push(Rule {
            method: method.into(),
            target: target.into(),
            times,
            fault,
        });
    }

    /// Run `action` right before a matching request is handled, after `skip` others.
    pub fn before(
        &self,
        method: &str,
        target: &str,
        skip: u32,
        action: impl FnOnce() + Send + 'static,
    ) {
        self.lock().hooks.push(Hook {
            method: method.into(),
            target: target.into(),
            skip,
            run: Box::new(action),
        });
    }

    /// Refuse every change token handed out so far.
    pub fn expire_change_tokens(&self) {
        let mut s = self.lock();
        s.feed.push(None);
        s.oldest_change = s.feed.len() + 1;
    }

    /// Refuse every `files.list` page token handed out so far.
    pub fn expire_page_tokens(&self) {
        self.lock().pages.clear();
    }

    pub fn expire_upload_sessions(&self) {
        self.lock().sessions.clear();
    }

    /// Refuse the current access token; the refresh token still works.
    pub fn expire_access_token(&self) {
        self.lock().token += 1;
    }

    /// Emulate the bug where a query for several parents wrongly finds nothing.
    pub fn break_grouped_queries(&self, broken: bool) {
        self.lock().grouped_queries_broken = broken;
    }

    pub fn set_incomplete_search(&self, incomplete: bool) {
        self.lock().incomplete_search = incomplete;
    }
}

// --- HTTP/1.1 ---

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

fn ok(body: &Value) -> Reply {
    Reply {
        status: 200,
        headers: vec![("Content-Type", "application/json".into())],
        body: body.to_string().into_bytes(),
    }
}

fn error_at(status: u16, reason: &str, message: &str, location: Option<&str>) -> Reply {
    let mut detail = json!({ "domain": "global", "reason": reason, "message": message });
    if let Some(l) = location {
        detail["location"] = l.into();
        detail["locationType"] = "parameter".into();
    }
    let body = json!({ "error": { "code": status, "message": message, "errors": [detail] } });
    Reply {
        status,
        ..ok(&body)
    }
}

fn error(status: u16, reason: &str, message: &str) -> Reply {
    error_at(status, reason, message, None)
}

fn not_found(id: &str) -> Reply {
    error(404, "notFound", &format!("File not found: {id}."))
}

async fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<FakeRequest> {
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if stream.read_buf(buf).await.ok()? == 0 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    buf.drain(..head_end + 4);
    let mut lines = head.lines();
    let mut start = lines.next()?.split(' ');
    let (method, target) = (start.next()?.to_owned(), start.next()?.to_owned());
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < len {
        if stream.read_buf(buf).await.ok()? == 0 {
            return None;
        }
    }
    Some(FakeRequest {
        method,
        target,
        headers,
        body: buf.drain(..len).collect(),
    })
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buf = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buf).await {
        // Outside the lock: hooks use the public methods, which take it.
        let hook = lock(&state).take_hook(&request);
        if let Some(run) = hook {
            run();
        }
        let Some(reply) = lock(&state).receive(request) else {
            return;
        };
        let mut head = format!("HTTP/1.1 {} Fake\r\n", reply.status);
        for (k, v) in &reply.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", reply.body.len()));
        let mut out = head.into_bytes();
        out.extend_from_slice(&reply.body);
        if stream.write_all(&out).await.is_err() {
            return;
        }
    }
}

// --- The drive itself ---

impl State {
    fn next_id(&mut self) -> String {
        self.counter += 1;
        format!("1Fake{:028}", self.counter)
    }

    /// Time moves on one second per change.
    fn tick(&mut self) -> DateTime<Utc> {
        self.clock += chrono::Duration::seconds(1);
        self.clock
    }

    fn insert(
        &mut self,
        id: &str,
        name: &str,
        mime_type: &str,
        parent: &str,
        content: Vec<u8>,
        modified: Option<DateTime<Utc>>,
    ) {
        let now = self.tick();
        let file = FakeFile {
            id: id.to_owned(),
            name: name.to_owned(),
            mime_type: mime_type.to_owned(),
            parent: Some(parent.to_owned()),
            content,
            modified: modified.unwrap_or(now),
            created: now,
            trashed: false,
            can_download: true,
            owned: true,
            can_take_out: true,
            head_revision: 1,
            version: 1,
        };
        self.files.insert(id.to_owned(), file);
        self.feed.push(Some(id.to_owned()));
    }

    fn take_hook(&mut self, r: &FakeRequest) -> Option<Box<dyn FnOnce() + Send>> {
        let i = self
            .hooks
            .iter()
            .position(|h| r.matches(&h.method, &h.target))?;
        if self.hooks[i].skip > 0 {
            self.hooks[i].skip -= 1;
            return None;
        }
        Some(self.hooks.remove(i).run)
    }

    /// `None` means closing the connection.
    fn receive(&mut self, request: FakeRequest) -> Option<Reply> {
        self.requests.push(request.clone());
        let fault = self
            .rules
            .iter_mut()
            .find(|r| r.times > 0 && request.matches(&r.method, &r.target))
            .map(|r| {
                r.times -= 1;
                r.fault.clone()
            });
        let result = match fault {
            None => self.handle(&request, None),
            Some(Fault::Reply {
                status,
                reason,
                retry_after,
            }) => {
                let mut reply = error(status, reason, "injected failure");
                if let Some(s) = retry_after {
                    reply.headers.push(("Retry-After", s.to_string()));
                }
                Ok(reply)
            }
            Some(Fault::DropBefore) => return None,
            Some(Fault::DropAfter) => {
                let _ = self.handle(&request, None);
                return None;
            }
            Some(Fault::KeepBytes(n)) => {
                let _ = self.handle(&request, Some(n));
                return None;
            }
        };
        Some(result.unwrap_or_else(|e| e))
    }

    fn handle(&mut self, r: &FakeRequest, keep: Option<usize>) -> Result<Reply, Reply> {
        if r.path() == "/token" {
            return Ok(ok(&json!({
                "access_token": format!("token-{}", self.token),
                "expires_in": 3600,
                "token_type": "Bearer",
            })));
        }
        if let Some(session) = r.query("upload_id") {
            return self.session(r, &session, keep);
        }
        if r.headers.get("authorization") != Some(&format!("Bearer token-{}", self.token)) {
            return Err(error(401, "authError", "Invalid Credentials"));
        }
        if let Some(rest) = r.path().strip_prefix("/upload/drive/v3/files") {
            let id = match rest.strip_prefix('/') {
                Some(id) => Some(self.resolve(id)?),
                None => None,
            };
            return self.upload(r, id);
        }
        let path = r.path().strip_prefix("/drive/v3/").unwrap_or_default();
        match (r.method.as_str(), path) {
            ("GET", "about") => {
                let fields = r
                    .query("fields")
                    .ok_or_else(|| error(400, "required", "fields is required"))?;
                let used: usize = self.files.values().map(|f| f.content.len()).sum();
                let about = json!({
                    "user": { "permissionId": "42", "displayName": "Fake User",
                        "emailAddress": "fake@example.com" },
                    "storageQuota": { "limit": "16106127360", "usage": used.to_string() },
                });
                Ok(ok(&masked(&about, Some(&fields))))
            }
            ("GET", "changes/startPageToken") => Ok(ok(
                &json!({ "startPageToken": (self.feed.len() + 1).to_string() }),
            )),
            ("GET", "changes") => self.changes(r),
            ("GET", "files/generateIds") => {
                let count: usize = r.query("count").and_then(|c| c.parse().ok()).unwrap_or(10);
                if !(1..=1000).contains(&count) {
                    return Err(error(400, "invalidParameter", "bad count"));
                }
                let ids: Vec<_> = (0..count).map(|_| self.next_id()).collect();
                self.issued.extend(ids.iter().cloned());
                Ok(ok(&json!({ "ids": ids, "space": "drive" })))
            }
            ("GET", "files") => self.list(r),
            ("POST", "files") => {
                let metadata = r.json()?;
                let id = self.create(&metadata, None, Vec::new())?;
                Ok(self.answer(&id, r.query("fields").as_deref()))
            }
            (method, _) => {
                let id = path
                    .strip_prefix("files/")
                    .ok_or_else(|| error(404, "notFound", "no such endpoint"))?;
                let id = self.resolve(id)?;
                match method {
                    "GET" if r.query("alt").as_deref() == Some("media") => self.media(r, &id),
                    "GET" => Ok(self.answer(&id, r.query("fields").as_deref())),
                    "PATCH" => self.patch(r, &id),
                    _ => Err(error(400, "badRequest", "unsupported method")),
                }
            }
        }
    }

    /// Id of an existing file; `root` is an alias.
    fn known(&self, id: &str) -> Result<String, Reply> {
        let id = if id == "root" { ROOT } else { id };
        if !self.files.contains_key(id) {
            return Err(not_found(id));
        }
        Ok(id.to_owned())
    }

    /// Same, for an id still percent-encoded as a path segment.
    fn resolve(&self, segment: &str) -> Result<String, Reply> {
        let pair = format!("id={segment}");
        let decoded = url::form_urlencoded::parse(pair.as_bytes()).next();
        self.known(&decoded.map_or(Default::default(), |(_, id)| id))
    }

    /// Trashed itself or through a folder above.
    fn in_trash(&self, id: &str) -> bool {
        let mut at = self.files.get(id);
        while let Some(f) = at {
            if f.trashed {
                return true;
            }
            at = f.parent.as_ref().and_then(|p| self.files.get(p));
        }
        false
    }

    /// Whether `id` is `folder` or somewhere in it.
    fn is_in(&self, id: &str, folder: &str) -> bool {
        let mut at = self.files.get(id);
        while let Some(f) = at {
            if f.id == folder {
                return true;
            }
            at = f.parent.as_ref().and_then(|p| self.files.get(p));
        }
        false
    }

    fn describe(&self, id: &str) -> Value {
        let f = &self.files[id];
        let time = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut v = json!({
            "kind": "drive#file",
            "id": f.id,
            "name": f.name,
            "mimeType": f.mime_type,
            "modifiedTime": time(f.modified),
            "createdTime": time(f.created),
            "trashed": self.in_trash(id),
            "version": f.version.to_string(),
            "capabilities": { "canDownload": f.can_download, "canEdit": true },
        });
        if let Some(p) = &f.parent {
            v["parents"] = json!([p]);
        }
        if f.is_blob() {
            let mut h = hasher_for(HashAlgo::Md5).expect("md5 is implemented");
            h.update(&f.content);
            v["size"] = f.content.len().to_string().into();
            v["md5Checksum"] = h.finish().value.into();
            v["headRevisionId"] = format!("{}-r{}", f.id, f.head_revision).into();
        } else if !f.is_folder() {
            // Google documents do report a size.
            v["size"] = "1024".into();
        }
        v
    }

    fn answer(&self, id: &str, fields: Option<&str>) -> Reply {
        ok(&masked(
            &self.describe(id),
            Some(fields.unwrap_or("kind,id,name,mimeType")),
        ))
    }

    fn create(
        &mut self,
        metadata: &Value,
        media: Option<&str>,
        content: Vec<u8>,
    ) -> Result<String, Reply> {
        let id = match metadata["id"].as_str() {
            Some(id) if self.files.contains_key(id) => {
                let message = "A file already exists with the provided ID.";
                return Err(error(409, "fileIdInUse", message));
            }
            Some(id) if !self.issued.contains(id) => {
                let message = "The provided file ID is not usable.";
                return Err(error(400, "fileIdNotUsable", message));
            }
            Some(id) => id.to_owned(),
            None => self.next_id(),
        };
        let parent = metadata["parents"][0].as_str().unwrap_or("root");
        let parent = self.known(parent)?;
        let name = metadata["name"].as_str().unwrap_or("Untitled");
        let mime = metadata["mimeType"]
            .as_str()
            .or(media)
            .unwrap_or("application/octet-stream");
        self.insert(&id, name, mime, &parent, content, modified(metadata)?);
        Ok(id)
    }

    fn replace(
        &mut self,
        id: &str,
        metadata: &Value,
        mime: &str,
        content: Vec<u8>,
    ) -> Result<(), Reply> {
        let now = self.tick();
        let modified = modified(metadata)?.unwrap_or(now);
        let file = self.files.get_mut(id).ok_or_else(|| not_found(id))?;
        let old = std::mem::replace(&mut file.content, content);
        if let Some(edited) = self.edited.remove(id) {
            self.overwritten.push((old, edited.elapsed()));
        }
        file.mime_type = mime.to_owned();
        file.modified = modified;
        file.head_revision += 1;
        file.version += 1;
        self.feed.push(Some(id.to_owned()));
        Ok(())
    }

    fn patch(&mut self, r: &FakeRequest, id: &str) -> Result<Reply, Reply> {
        let body = r.json()?;
        let modified = modified(&body)?;
        let file = &self.files[id];
        let takes_out = r.query("removeParents").is_some() && r.query("addParents").is_none();
        if !file.owned && (body["trashed"] == true || (takes_out && !file.can_take_out)) {
            let message = "The user does not have sufficient permissions for this file.";
            return Err(error(403, "insufficientFilePermissions", message));
        }
        let mut parent = file.parent.clone();
        if let Some(removed) = r.query("removeParents")
            && removed.split(',').any(|p| Some(p) == parent.as_deref())
        {
            parent = None;
        }
        if let Some(added) = r.query("addParents") {
            let added = self.known(&added)?;
            if parent.as_ref().is_some_and(|p| *p != added) {
                let message = "Increasing the number of parents is not allowed";
                return Err(error(403, "cannotAddParent", message));
            }
            if self.is_in(&added, id) {
                let message = "The new parent is in the folder itself.";
                return Err(error(400, "badRequest", message));
            }
            parent = Some(added);
        }
        self.tick();
        let file = self.files.get_mut(id).expect("resolved");
        file.parent = parent;
        if let Some(name) = body["name"].as_str() {
            file.name = name.to_owned();
        }
        if let Some(t) = body["trashed"].as_bool() {
            file.trashed = t;
        }
        file.modified = modified.unwrap_or(file.modified);
        file.version += 1;
        self.feed.push(Some(id.to_owned()));
        Ok(self.answer(id, r.query("fields").as_deref()))
    }

    fn media(&self, r: &FakeRequest, id: &str) -> Result<Reply, Reply> {
        let f = &self.files[id];
        if !f.is_blob() || !f.can_download {
            let message = "Only files with binary content can be downloaded.";
            return Err(error(403, "fileNotDownloadable", message));
        }
        let len = f.content.len();
        let mut reply = Reply {
            status: 200,
            headers: vec![("Content-Type", f.mime_type.clone())],
            body: f.content.clone(),
        };
        if let Some(range) = r.headers.get("range") {
            let (from, to) = range
                .strip_prefix("bytes=")
                .and_then(|s| s.split_once('-'))
                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
                .ok_or_else(|| error(400, "badRequest", "unsupported Range"))?;
            if from >= len {
                let message = "Request range not satisfiable";
                return Err(error(416, "requestedRangeNotSatisfiable", message));
            }
            let end = (to + 1).min(len);
            reply.status = 206;
            reply.body = f.content[from..end].to_vec();
            let range = format!("bytes {from}-{}/{len}", end - 1);
            reply.headers.push(("Content-Range", range));
        }
        Ok(reply)
    }

    fn list(&mut self, r: &FakeRequest) -> Result<Reply, Reply> {
        let q = r.query("q").unwrap_or_default();
        let size = page_size(r)?;
        let ids = match r.query("pageToken") {
            Some(t) => match self.pages.get(&t) {
                Some((of, rest)) if *of == q => rest.clone(),
                _ => return Err(bad_page_token()),
            },
            None => {
                let mut query = Query::parse(&q)
                    .ok_or_else(|| error_at(400, "invalid", "Invalid Value", Some("q")))?;
                for parent in &mut query.parents {
                    *parent = self.known(parent).map_err(|_| not_found(""))?;
                }
                if self.grouped_queries_broken && query.parents.len() > 1 {
                    Vec::new()
                } else {
                    self.files
                        .keys()
                        .filter(|id| self.selected(id, &query))
                        .cloned()
                        .collect()
                }
            }
        };
        let (page, rest) = ids.split_at(size.min(ids.len()));
        let files: Vec<_> = page
            .iter()
            .filter(|id| self.files.contains_key(*id))
            .map(|id| self.describe(id))
            .collect();
        let mut body = json!({ "files": files, "incompleteSearch": self.incomplete_search });
        if !rest.is_empty() {
            self.counter += 1;
            let token = format!("~!!~page/{}+=", self.counter);
            self.pages.insert(token.clone(), (q, rest.to_vec()));
            body["nextPageToken"] = token.into();
        }
        Ok(ok(&masked(
            &body,
            r.query("fields")
                .as_deref()
                .or(Some("nextPageToken,files(id,name)")),
        )))
    }

    fn selected(&self, id: &str, q: &Query) -> bool {
        let f = &self.files[id];
        q.name
            .as_ref()
            .is_none_or(|n| n.to_lowercase() == f.name.to_lowercase())
            && f.parent.as_ref().is_some_and(|p| q.parents.contains(p))
            && !self.in_trash(id)
    }

    fn changes(&self, r: &FakeRequest) -> Result<Reply, Reply> {
        let size = page_size(r)?;
        let token: usize = r
            .query("pageToken")
            .and_then(|t| t.parse().ok())
            .filter(|t| (self.oldest_change..=self.feed.len() + 1).contains(t))
            .ok_or_else(bad_page_token)?;
        let end = (token - 1 + size).min(self.feed.len());
        let changes: Vec<_> = (token - 1..end)
            // Each file is reported once, at its latest change.
            .filter(|i| self.feed[*i].is_none() || !self.feed[i + 1..].contains(&self.feed[*i]))
            .map(|i| match &self.feed[i] {
                None => json!({ "changeType": "drive", "driveId": "shared", "removed": false }),
                Some(id) if self.files.contains_key(id) => json!({
                    "changeType": "file", "fileId": id, "removed": false,
                    "file": self.describe(id),
                }),
                Some(id) => json!({ "changeType": "file", "fileId": id, "removed": true }),
            })
            .collect();
        let mut body = json!({ "changes": changes });
        let next = if end < self.feed.len() {
            "nextPageToken"
        } else {
            "newStartPageToken"
        };
        body[next] = (end + 1).to_string().into();
        Ok(ok(&masked(&body, r.query("fields").as_deref())))
    }

    fn upload(&mut self, r: &FakeRequest, target: Option<String>) -> Result<Reply, Reply> {
        let expected = if target.is_some() { "PATCH" } else { "POST" };
        if r.method != expected {
            return Err(error(400, "badRequest", "wrong method for an upload"));
        }
        let fields = r.query("fields");
        match r.query("uploadType").as_deref() {
            Some("multipart") => {
                let (metadata, mime, content) =
                    parse_multipart(r).ok_or_else(|| error(400, "badContent", "bad multipart"))?;
                let id = self.store(target, &metadata, &mime, content)?;
                Ok(self.answer(&id, fields.as_deref()))
            }
            Some("resumable") => {
                let metadata = r.json()?;
                if metadata["id"]
                    .as_str()
                    .is_some_and(|id| self.files.contains_key(id))
                {
                    let message = "A file already exists with the provided ID.";
                    return Err(error(409, "fileIdInUse", message));
                }
                let header = |name: &str| r.headers.get(name).cloned();
                let total = header("x-upload-content-length")
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| error(400, "badRequest", "no upload length"))?;
                self.counter += 1;
                let id = format!("session-{}", self.counter);
                let location = format!(
                    "{}/upload/drive/v3/files?uploadType=resumable&upload_id={id}",
                    self.base
                );
                let session = Session {
                    target,
                    metadata,
                    mime: header("x-upload-content-type").unwrap_or_default(),
                    fields,
                    total,
                    data: Vec::new(),
                    done: None,
                };
                self.sessions.insert(id, session);
                Ok(Reply {
                    status: 200,
                    headers: vec![("Location", location)],
                    body: Vec::new(),
                })
            }
            _ => Err(error(400, "badRequest", "unsupported uploadType")),
        }
    }

    fn store(
        &mut self,
        target: Option<String>,
        metadata: &Value,
        mime: &str,
        content: Vec<u8>,
    ) -> Result<String, Reply> {
        match target {
            Some(id) => {
                self.replace(&id, metadata, mime, content)?;
                Ok(id)
            }
            None => self.create(metadata, Some(mime), content),
        }
    }

    fn session(&mut self, r: &FakeRequest, id: &str, keep: Option<usize>) -> Result<Reply, Reply> {
        let s = self
            .sessions
            .get_mut(id)
            .ok_or_else(|| error(404, "notFound", "no such upload session"))?;
        if r.method == "DELETE" {
            self.sessions.remove(id);
            return Ok(Reply {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            });
        }
        if let Some(done) = &s.done {
            return Ok(ok(done));
        }
        let bad = |message| error(400, "badRequest", message);
        let (span, total) = r
            .headers
            .get("content-range")
            .and_then(|v| v.strip_prefix("bytes ")?.split_once('/'))
            .ok_or_else(|| bad("no Content-Range"))?;
        if total.parse() != Ok(s.total) {
            return Err(bad("wrong total size"));
        }
        if span != "*" {
            let (first, last) = span
                .split_once('-')
                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
                .ok_or_else(|| bad("bad Content-Range"))?;
            if last + 1 - first != r.body.len() || last >= s.total {
                return Err(bad("Content-Range doesn't match the body"));
            }
            if last + 1 != s.total && !r.body.len().is_multiple_of(CHUNK_UNIT) {
                return Err(bad("chunk size isn't a multiple of 256 KiB"));
            }
            // A chunk that doesn't continue where we are is ignored.
            if first == s.data.len() {
                s.data
                    .extend_from_slice(&r.body[..keep.unwrap_or(usize::MAX).min(r.body.len())]);
            }
        }
        if s.data.len() < s.total {
            let mut headers = Vec::new();
            if !s.data.is_empty() {
                headers.push(("Range", format!("bytes=0-{}", s.data.len() - 1)));
            }
            return Ok(Reply {
                status: 308,
                headers,
                body: Vec::new(),
            });
        }
        let (target, metadata) = (s.target.clone(), s.metadata.clone());
        let (mime, fields) = (s.mime.clone(), s.fields.clone());
        let data = std::mem::take(&mut s.data);
        let file = self.store(target, &metadata, &mime, data)?;
        let answer = masked(&self.describe(&file), fields.as_deref());
        if let Some(s) = self.sessions.get_mut(id) {
            s.done = Some(answer.clone());
        }
        Ok(ok(&answer))
    }
}

fn bad_page_token() -> Reply {
    error_at(400, "invalid", "Invalid Value", Some("pageToken"))
}

fn page_size(r: &FakeRequest) -> Result<usize, Reply> {
    r.query("pageSize")
        .map_or(Some(100), |s| s.parse().ok())
        .filter(|n| (1..=1000).contains(n))
        .ok_or_else(|| error_at(400, "invalidParameter", "Invalid Value", Some("pageSize")))
}

fn modified(metadata: &Value) -> Result<Option<DateTime<Utc>>, Reply> {
    match metadata["modifiedTime"].as_str() {
        None => Ok(None),
        Some(s) => DateTime::parse_from_rfc3339(s)
            .map(|t| Some(t.to_utc()))
            .map_err(|_| error(400, "invalid", "bad modifiedTime")),
    }
}

fn parse_multipart(r: &FakeRequest) -> Option<(Value, String, Vec<u8>)> {
    let boundary = r
        .headers
        .get("content-type")?
        .strip_prefix("multipart/related; boundary=")?;
    let find =
        |data: &[u8], what: &str| data.windows(what.len()).position(|w| w == what.as_bytes());
    let mut rest = r
        .body
        .strip_prefix(format!("--{boundary}\r\n").as_bytes())?;
    let mut part = |delimiter: &str| {
        let head_end = find(rest, "\r\n\r\n")?;
        let head = String::from_utf8_lossy(&rest[..head_end]).into_owned();
        let body = &rest[head_end + 4..];
        let end = find(body, delimiter)?;
        rest = &body[end + delimiter.len()..];
        let mime = head.strip_prefix("Content-Type: ")?.to_owned();
        Some((mime, &body[..end]))
    };
    let (kind, metadata) = part(&format!("\r\n--{boundary}\r\n"))?;
    if !kind.starts_with("application/json") {
        return None;
    }
    let (mime, content) = part(&format!("\r\n--{boundary}--"))?;
    Some((
        serde_json::from_slice(metadata).ok()?,
        mime,
        content.to_vec(),
    ))
}

/// The searches the provider sends: an optional name, one or more parents, and
/// `trashed = false`, which is required because leaving it out would be a bug.
#[derive(Debug, Default, PartialEq)]
struct Query {
    name: Option<String>,
    parents: Vec<String>,
}

impl Query {
    fn parse(q: &str) -> Option<Self> {
        let mut query = Self::default();
        let mut rest = q.strip_suffix(" and trashed = false")?;
        if let Some(r) = rest.strip_prefix("name = ") {
            let (name, r) = literal(r)?;
            query.name = Some(name);
            rest = r.strip_prefix(" and ")?;
        }
        if let Some(r) = rest.strip_prefix('(') {
            rest = r.strip_suffix(')')?;
        }
        loop {
            let (parent, r) = literal(rest)?;
            query.parents.push(parent);
            rest = r.strip_prefix(" in parents")?;
            if rest.is_empty() {
                return Some(query);
            }
            rest = rest.strip_prefix(" or ")?;
        }
    }
}

/// A quoted, backslash-escaped string at the start of `s`, and what follows it.
fn literal(s: &str) -> Option<(String, &str)> {
    let mut chars = s.strip_prefix('\'')?.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' => return Some((out, &s[i + 2..])),
            '\\' => match chars.next()?.1 {
                c @ ('\'' | '\\') => out.push(c),
                _ => return None,
            },
            c => out.push(c),
        }
    }
    None
}

/// Apply a `fields` mask such as `next,files(id,capabilities/canDownload)`.
fn masked(value: &Value, fields: Option<&str>) -> Value {
    let Some(fields) = fields else {
        return value.clone();
    };
    match value {
        Value::Array(all) => all.iter().map(|v| masked(v, Some(fields))).collect(),
        Value::Object(all) => {
            let mut out = Map::new();
            for field in split_fields(fields) {
                let (name, inner) = match field.find(['(', '/']) {
                    Some(i) if field[i..].starts_with('(') => {
                        (&field[..i], Some(&field[i + 1..field.len() - 1]))
                    }
                    Some(i) => (&field[..i], Some(&field[i + 1..])),
                    None => (field, None),
                };
                if let Some(v) = all.get(name) {
                    out.insert(name.to_owned(), masked(v, inner));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Split at the commas outside parentheses.
fn split_fields(fields: &str) -> Vec<&str> {
    let (mut depth, mut start, mut out) = (0, 0, Vec::new());
    for (i, c) in fields.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&fields[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&fields[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_queries() {
        let q = Query::parse(r"name = 'O\'Brien\\x' and 'P' in parents and trashed = false");
        assert_eq!(
            q,
            Some(Query {
                name: Some(r"O'Brien\x".into()),
                parents: vec!["P".into()],
            })
        );
        let q = Query::parse("('A' in parents or 'B' in parents) and trashed = false").unwrap();
        assert_eq!(q.parents, ["A", "B"]);
        assert_eq!(Query::parse("'A' in parents"), None);
        assert_eq!(
            Query::parse("name = 'O'Brien' and 'P' in parents and trashed = false"),
            None
        );
    }

    #[test]
    fn masks_fields() {
        let v = json!({"a": 1, "b": {"c": 2, "d": 3}, "e": [{"f": 4, "g": {"h": 5, "i": 6}}]});
        assert_eq!(
            masked(&v, Some("b/c,e(g(h))")),
            json!({"b": {"c": 2}, "e": [{"g": {"h": 5}}]})
        );
    }
}
