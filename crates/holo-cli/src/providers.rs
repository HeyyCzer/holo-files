//! Provider factory: the only place that knows concrete provider types.

use std::sync::Arc;

use anyhow::bail;
use holo_auth::{FileTokenStore, OAuthConfig, TokenManager, TokenStore};
use holo_core::{CloudProvider, ProviderError, ProviderKind, ProviderResult};
use holo_gdrive::{DriveOptions, GoogleDriveProvider};
use holo_onedrive::{GraphOptions, OneDriveProvider};
use holo_state::AccountRecord;

use crate::config::{Config, Paths};

pub fn oauth_config(cfg: &Config, kind: ProviderKind) -> anyhow::Result<OAuthConfig> {
    match kind {
        ProviderKind::OneDrive => {
            if cfg.onedrive.client_id.trim().is_empty() {
                bail!(
                    "set [onedrive].client_id in the config file first (`holo config` shows where it is)"
                );
            }
            Ok(holo_onedrive::oauth_config(
                &cfg.onedrive.client_id,
                cfg.onedrive.tenant.as_deref(),
            ))
        }
        ProviderKind::GoogleDrive => {
            if cfg.gdrive.client_id.trim().is_empty() {
                bail!(
                    "set [gdrive].client_id and client_secret in the config file first (`holo config` shows where it is; the README tells how to get them)"
                );
            }
            Ok(holo_gdrive::oauth_config(
                &cfg.gdrive.client_id,
                cfg.gdrive
                    .client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ))
        }
    }
}

pub fn token_store(paths: &Paths) -> anyhow::Result<Arc<dyn TokenStore>> {
    Ok(Arc::new(FileTokenStore::new(paths.tokens())?))
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("holo-files/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

pub fn token_manager(
    cfg: &Config,
    paths: &Paths,
    kind: ProviderKind,
    key: &str,
) -> anyhow::Result<Arc<TokenManager>> {
    Ok(Arc::new(TokenManager::new(
        oauth_config(cfg, kind)?,
        http(),
        token_store(paths)?,
        key,
    )))
}

/// The messages from below don't know the provider, and `holo login` alone means OneDrive.
fn sign_in_hint(kind: ProviderKind) -> String {
    format!("run `holo login --provider {}`", kind.as_str())
}

pub async fn connect(
    cfg: &Config,
    kind: ProviderKind,
    tokens: Arc<TokenManager>,
) -> anyhow::Result<Arc<dyn CloudProvider>> {
    let result = open(cfg, kind, tokens).await;
    result.map_err(|e| {
        let name = match kind {
            ProviderKind::OneDrive => "OneDrive",
            ProviderKind::GoogleDrive => "Google Drive",
        };
        let hint = match e {
            ProviderError::Unauthorized(_) => {
                format!(" (to sign in again, {})", sign_in_hint(kind))
            }
            _ => String::new(),
        };
        anyhow::Error::new(e).context(format!("connecting to {name}{hint}"))
    })
}

async fn open(
    cfg: &Config,
    kind: ProviderKind,
    tokens: Arc<TokenManager>,
) -> ProviderResult<Arc<dyn CloudProvider>> {
    match kind {
        ProviderKind::OneDrive => {
            let opts = GraphOptions {
                concurrency: cfg.sync.concurrency().max() + 4,
                ..GraphOptions::default()
            };
            Ok(Arc::new(OneDriveProvider::connect(tokens, opts).await?))
        }
        ProviderKind::GoogleDrive => {
            let opts = DriveOptions {
                concurrency: cfg.sync.concurrency().max() + 4,
                ..DriveOptions::default()
            };
            Ok(Arc::new(GoogleDriveProvider::connect(tokens, opts).await?))
        }
    }
}

pub async fn for_account(
    cfg: &Config,
    paths: &Paths,
    account: &AccountRecord,
) -> anyhow::Result<Arc<dyn CloudProvider>> {
    let tokens = token_manager(cfg, paths, account.provider, &account.id)?;
    if token_store(paths)?.load(&account.id)?.is_none() {
        bail!(
            "not signed in to {}; {}",
            account.id,
            sign_in_hint(account.provider)
        );
    }
    connect(cfg, account.provider, tokens).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_missing_sign_in_names_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data: dir.path().join("data"),
        };
        let mut cfg = Config::default();
        cfg.gdrive.client_id = "id".into();
        let account = AccountRecord {
            id: "gdrive-1".into(),
            provider: ProviderKind::GoogleDrive,
            remote_id: "1".into(),
            display_name: "A".into(),
            email: None,
            created_at: chrono::Utc::now(),
        };
        let Err(e) = for_account(&cfg, &paths, &account).await else {
            panic!("connected without tokens");
        };
        assert!(format!("{e:#}").contains("`holo login --provider gdrive`"));
    }
}
