use std::sync::Arc;

use tokio::sync::Mutex;

use crate::{AuthError, AuthResult, OAuthConfig, TokenSet, TokenStore, flow};

/// Hands out valid access tokens, refreshing (and persisting) them transparently.
pub struct TokenManager {
    cfg: OAuthConfig,
    http: reqwest::Client,
    store: Arc<dyn TokenStore>,
    key: String,
    cached: Mutex<Option<TokenSet>>,
}

impl TokenManager {
    pub fn new(
        cfg: OAuthConfig,
        http: reqwest::Client,
        store: Arc<dyn TokenStore>,
        key: impl Into<String>,
    ) -> Self {
        Self {
            cfg,
            http,
            store,
            key: key.into(),
            cached: Mutex::new(None),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Store a freshly obtained token set (after interactive login).
    pub async fn set(&self, tokens: TokenSet) -> AuthResult<()> {
        self.store.save(&self.key, &tokens)?;
        *self.cached.lock().await = Some(tokens);
        Ok(())
    }

    /// A token valid for at least the next few minutes.
    pub async fn access_token(&self) -> AuthResult<String> {
        let mut guard = self.cached.lock().await;
        loop {
            let current = match &*guard {
                Some(t) => t.clone(),
                None => self.store.load(&self.key)?.ok_or(AuthError::NotLoggedIn)?,
            };
            *guard = Some(current.clone());
            if !current.expires_within(300) {
                return Ok(current.access_token);
            }
            let refreshed = match &current.refresh_token {
                Some(rt) => {
                    tracing::debug!(key = %self.key, "refreshing access token");
                    flow::refresh(&self.cfg, &self.http, rt).await
                }
                None => Err(AuthError::NotLoggedIn),
            };
            match refreshed {
                Ok(fresh) => {
                    self.store.save(&self.key, &fresh)?;
                    let token = fresh.access_token.clone();
                    *guard = Some(fresh);
                    return Ok(token);
                }
                Err(e @ (AuthError::RefreshRejected(_) | AuthError::NotLoggedIn)) => {
                    // Another process may have signed in again since we read the store.
                    *guard = None;
                    match self.store.load(&self.key)? {
                        Some(t) if t.refresh_token != current.refresh_token => *guard = Some(t),
                        _ => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Force the next `access_token()` to refresh (call after an HTTP 401).
    pub async fn invalidate(&self) {
        if let Some(t) = self.cached.lock().await.as_mut() {
            t.expires_at = chrono::Utc::now();
        }
    }

    pub async fn logout(&self) -> AuthResult<()> {
        *self.cached.lock().await = None;
        self.store.delete(&self.key)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use chrono::Utc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    struct Memory(StdMutex<Option<TokenSet>>);

    impl TokenStore for Memory {
        fn load(&self, _: &str) -> AuthResult<Option<TokenSet>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, _: &str, tokens: &TokenSet) -> AuthResult<()> {
            *self.0.lock().unwrap() = Some(tokens.clone());
            Ok(())
        }
        fn delete(&self, _: &str) -> AuthResult<()> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    fn expired(refresh: &str) -> TokenSet {
        TokenSet {
            access_token: "old".into(),
            refresh_token: Some(refresh.into()),
            expires_at: Utc::now(),
            scope: None,
        }
    }

    /// A token endpoint that only takes the refresh token `good`, is down for `down`, and
    /// rejects any other.
    async fn endpoint() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut request = String::new();
                while !request.contains("refresh_token=") {
                    let mut buf = [0; 4096];
                    let n = sock.read(&mut buf).await.unwrap();
                    request.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                let (status, body) = if request.contains("refresh_token=good") {
                    (200, r#"{"access_token":"new","expires_in":3600}"#)
                } else if request.contains("refresh_token=down") {
                    (503, "")
                } else {
                    (400, r#"{"error":"invalid_grant"}"#)
                };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        url
    }

    async fn manager(refresh: &str) -> (TokenManager, Arc<Memory>) {
        let cfg = OAuthConfig {
            authorize_url: String::new(),
            token_url: endpoint().await,
            client_id: "client".into(),
            client_secret: None,
            scopes: Vec::new(),
            extra_authorize_params: Vec::new(),
            redirect_host: "localhost".into(),
        };
        let store = Arc::new(Memory(StdMutex::new(Some(expired(refresh)))));
        let m = TokenManager::new(cfg, reqwest::Client::new(), store.clone(), "k");
        (m, store)
    }

    #[tokio::test]
    async fn picks_up_a_sign_in_by_another_process() {
        let (m, store) = manager("revoked").await;
        for _ in 0..2 {
            let e = m.access_token().await.unwrap_err();
            assert!(matches!(e, AuthError::RefreshRejected(_)), "{e}");
        }
        // Signed in again while we still hold the old set.
        *m.cached.lock().await = Some(expired("revoked"));
        store.save("k", &expired("good")).unwrap();
        assert_eq!(m.access_token().await.unwrap(), "new");
        let kept = store.load("k").unwrap().unwrap();
        assert_eq!(kept.refresh_token.as_deref(), Some("good"));
    }

    #[tokio::test]
    async fn an_unavailable_service_says_nothing_about_the_credentials() {
        let (m, _) = manager("down").await;
        let e = m.access_token().await.unwrap_err();
        assert!(e.is_transient(), "{e}");
        let (m, _) = manager("revoked").await;
        assert!(!m.access_token().await.unwrap_err().is_transient());
    }
}
