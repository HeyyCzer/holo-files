//! Updates from GitHub releases. The tray looks for a newer one on the user's channel: on
//! `stable` that is `releases/latest`, which never is a pre-release; on `beta` the highest
//! version of all, so a beta also reaches the final release. Going back to `stable` never
//! downgrades: a beta stays until a stable release is newer.
//!
//! For an installed copy it downloads `holo-setup-<version>.exe`, checks it against the release's
//! `SHA256SUMS.txt` and runs it silently. The installer stops the daemon and the tray,
//! replaces the binaries and starts both again (`/relaunch=1`, see `installer/holo.iss`).
//! Portable copies only get a link to the release page.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::Context as _;
use holo_cli::config::UpdateChannel;
pub use semver::Version;
use sha2::{Digest, Sha256};

const REPO: &str = "HeyyCzer/holo-files";
/// `AppId` in `installer/holo.iss`: Inno Setup's uninstall key is `<AppId>_is1`.
const UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{B31B6BE9-5ED5-4619-8672-5ADB8AB099F1}_is1";

/// `1.2.3`, `v1.2.3` or `v1.2.3-beta.4`.
pub fn parse_version(s: &str) -> Option<Version> {
    Version::parse(s.strip_prefix('v').unwrap_or(s)).ok()
}

pub fn current() -> Version {
    parse_version(env!("CARGO_PKG_VERSION")).expect("cargo only takes valid versions")
}

pub fn display(version: &Version) -> String {
    format!("v{version}")
}

#[derive(Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    /// Release page, for portable copies.
    pub page: String,
    setup: Option<Asset>,
    sums: Option<Asset>,
}

#[derive(Debug, PartialEq)]
struct Asset {
    name: String,
    url: String,
}

/// The parts of a published release (GitHub API) that matter here.
fn parse_release(json: &serde_json::Value) -> Option<Release> {
    if json["draft"].as_bool() == Some(true) {
        return None;
    }
    let version = parse_version(json["tag_name"].as_str()?)?;
    let setup_name = format!("holo-setup-{version}.exe");
    let asset = |name: &str| {
        json["assets"].as_array()?.iter().find_map(|a| {
            if a["name"].as_str()? != name {
                return None;
            }
            Some(Asset {
                name: name.to_string(),
                url: a["browser_download_url"].as_str()?.to_string(),
            })
        })
    };
    Some(Release {
        version,
        page: json["html_url"].as_str().unwrap_or_default().to_string(),
        setup: asset(&setup_name),
        sums: asset("SHA256SUMS.txt"),
    })
}

/// The release in a `releases/latest` response.
fn stable_release(json: &serde_json::Value) -> Option<Release> {
    let release = parse_release(json)?;
    let stable = json["prerelease"].as_bool() != Some(true) && release.version.pre.is_empty();
    stable.then_some(release)
}

/// The highest version in a list of releases, pre-releases included. The list is by date,
/// so a fix of the stable version may come before a newer beta. Releases that don't have
/// their files (yet) don't count.
fn newest_release(json: &serde_json::Value) -> Option<Release> {
    json.as_array()?
        .iter()
        .filter_map(parse_release)
        .filter(|r| r.setup.is_some() && r.sums.is_some())
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// Hash of `name` in a `sha256sum`-style file (`<hex>  <name>`).
fn sha256_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.trim().split_once(char::is_whitespace)?;
        (file.trim_start().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn hex_sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn client() -> anyhow::Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .user_agent(concat!("holo-ui/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(300))
        .build()?)
}

fn get(client: &reqwest::blocking::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    client
        .get(url)
        .send()?
        .error_for_status()?
        .read_to_end(&mut body)?;
    Ok(body)
}

/// Whether this executable is the one the installer put in place (vs. a portable copy).
pub fn installed() -> bool {
    let Ok(out) = crate::actions::hidden(Command::new("reg").args([
        "query",
        UNINSTALL_KEY,
        "/v",
        "InstallLocation",
    ]))
    .stdin(Stdio::null())
    .output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(location) = text
        .lines()
        .find_map(|l| l.split_once("REG_SZ").map(|(_, v)| v.trim().to_string()))
    else {
        return false;
    };
    let dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    dir.is_some_and(|d| same_dir(&d, Path::new(&location)))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// Result of a check.
#[derive(Debug)]
pub enum Found {
    UpToDate,
    /// Installed copy: verified installer ready to run.
    Ready {
        version: Version,
        installer: PathBuf,
    },
    /// Portable copy (or a release without an installer): only the page.
    Manual {
        version: Version,
        page: String,
    },
}

/// The release an up to date copy on `channel` has, if there is any.
fn newest(
    client: &reqwest::blocking::Client,
    channel: UpdateChannel,
) -> anyhow::Result<Option<Release>> {
    let path = match channel {
        UpdateChannel::Stable => "releases/latest",
        UpdateChannel::Beta => "releases?per_page=30",
    };
    let res = client
        .get(format!("https://api.github.com/repos/{REPO}/{path}"))
        .send()
        .context("querying GitHub releases")?;
    // No published release yet.
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let json = res.error_for_status()?.json()?;
    Ok(match channel {
        UpdateChannel::Stable => stable_release(&json),
        UpdateChannel::Beta => newest_release(&json),
    })
}

/// Look for a newer release on `channel` and, for an installed copy, download and verify its installer.
/// Blocking: run it off the UI thread.
pub fn check(channel: UpdateChannel) -> anyhow::Result<Found> {
    let client = client()?;
    let Some(release) = newest(&client, channel)?.filter(|r| r.version > current()) else {
        return Ok(Found::UpToDate);
    };
    let (Some(setup), Some(sums), true) = (&release.setup, &release.sums, installed()) else {
        return Ok(Found::Manual {
            version: release.version,
            page: release.page,
        });
    };

    let sums = String::from_utf8(get(&client, &sums.url)?).context("SHA256SUMS.txt")?;
    let expected = sha256_for(&sums, &setup.name)
        .with_context(|| format!("{} missing from SHA256SUMS.txt", setup.name))?;
    let dir = std::env::temp_dir().join("holo-update");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(&setup.name);
    // Already downloaded by an earlier check.
    if std::fs::read(&path).is_ok_and(|d| hex_sha256(&d) == expected) {
        return Ok(Found::Ready {
            version: release.version,
            installer: path,
        });
    }
    let data = get(&client, &setup.url).context("downloading the installer")?;
    let actual = hex_sha256(&data);
    anyhow::ensure!(
        actual == expected,
        "{}: SHA-256 {actual} does not match {expected}",
        setup.name
    );
    std::fs::write(&path, data)?;
    Ok(Found::Ready {
        version: release.version,
        installer: path,
    })
}

/// Run the installer silently, logging to `logs`. It closes this process (and the window,
/// and the daemon) and starts the tray again when done, so if the returned process ends
/// while the caller is still alive, the update failed.
///
/// `attempt` remembers the version: if the tray comes back still older than it, the
/// update failed and [`failed_attempt`] keeps `auto` mode from trying it in a loop.
pub fn install(
    installer: &Path,
    version: &Version,
    attempt: &Path,
    logs: &Path,
) -> anyhow::Result<Child> {
    std::fs::write(attempt, display(version))
        .with_context(|| format!("writing {}", attempt.display()))?;
    let log = logs.join(format!("update-{}.log", display(version)));
    Command::new(installer)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/SP-",
            "/relaunch=1",
        ])
        .arg(format!("/LOG={}", log.display()))
        .spawn()
        .with_context(|| format!("starting {}", installer.display()))
}

/// The version of an earlier [`install`] that didn't get installed, if any.
pub fn failed_attempt(attempt: &Path, current: &Version) -> Option<Version> {
    let version = parse_version(std::fs::read_to_string(attempt).ok()?.trim())?;
    if version > *current {
        return Some(version);
    }
    let _ = std::fs::remove_file(attempt);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A release with the files `release.yml` attaches.
    fn release(tag: &str) -> serde_json::Value {
        let version = tag.trim_start_matches('v');
        json!({
            "tag_name": tag,
            "html_url": format!("https://github.com/{REPO}/releases/tag/{tag}"),
            "draft": false,
            "prerelease": tag.contains('-'),
            "assets": [
                {"name": format!("holo-setup-{version}.exe"), "browser_download_url": format!("https://x/{tag}/setup")},
                {"name": "SHA256SUMS.txt", "browser_download_url": format!("https://x/{tag}/sums")},
                {"name": "holo.exe", "browser_download_url": format!("https://x/{tag}/holo")}
            ]
        })
    }

    fn v(s: &str) -> Version {
        parse_version(s).unwrap()
    }

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(parse_version("v0.10.2"), Some(Version::new(0, 10, 2)));
        assert_eq!(parse_version("1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("nightly"), None);
        let order = [
            "0.9.9",
            "0.10.0-beta.0",
            "0.10.0-beta.2",
            "0.10.0-beta.10",
            "0.10.0",
            "0.10.1-beta.0",
        ];
        assert!(order.windows(2).all(|w| v(w[0]) < v(w[1])));
        assert_eq!(display(&v("1.2.3-beta.4")), "v1.2.3-beta.4");
        assert_eq!(v(env!("CARGO_PKG_VERSION")), current());
    }

    #[test]
    fn release_picks_the_matching_installer_and_sums() {
        for tag in ["v0.2.0", "v0.2.0-beta.1"] {
            let r = parse_release(&release(tag)).unwrap();
            assert_eq!(r.version, v(tag));
            assert_eq!(r.setup.unwrap().url, format!("https://x/{tag}/setup"));
            assert_eq!(r.sums.unwrap().url, format!("https://x/{tag}/sums"));
            assert!(r.page.ends_with(tag));
        }
        // The installer name must carry the release's own version.
        let mut j = release("v0.2.0");
        j["tag_name"] = json!("v0.3.0");
        assert!(parse_release(&j).unwrap().setup.is_none());
    }

    #[test]
    fn stable_takes_no_drafts_prereleases_or_odd_tags() {
        assert!(stable_release(&release("v0.2.0")).is_some());
        for (key, tag) in [("draft", "v0.2.0"), ("prerelease", "v0.2.0")] {
            let mut j = release(tag);
            j[key] = json!(true);
            assert!(stable_release(&j).is_none(), "{key}");
        }
        // Published as a normal release by mistake.
        let mut j = release("v0.2.0-beta.0");
        j["prerelease"] = json!(false);
        assert!(stable_release(&j).is_none());
        assert!(stable_release(&release("nightly")).is_none());
    }

    #[test]
    fn beta_takes_the_highest_version_whatever_the_date() {
        let newest = |tags: &[&str]| {
            let list = tags.iter().map(|t| release(t)).collect();
            newest_release(&serde_json::Value::Array(list)).map(|r| r.version)
        };
        // A stable fix published after a beta of the next version.
        let tags = ["v0.1.8", "v0.2.0-beta.10", "v0.2.0-beta.9", "v0.1.7"];
        assert_eq!(newest(&tags), Some(v("0.2.0-beta.10")));
        // The final release, over its betas.
        assert_eq!(newest(&["v0.2.0-beta.2", "v0.2.0"]), Some(v("0.2.0")));
        assert_eq!(newest(&["nightly"]), None);
        assert_eq!(newest(&[]), None);
    }

    #[test]
    fn beta_skips_drafts_and_releases_without_their_files() {
        let mut draft = release("v0.4.0-beta.0");
        draft["draft"] = json!(true);
        let mut uploading = release("v0.3.0-beta.0");
        uploading["assets"] = json!([]);
        let list = json!([draft, uploading, release("v0.2.0-beta.0")]);
        assert_eq!(newest_release(&list).unwrap().version, v("0.2.0-beta.0"));
    }

    #[test]
    fn sums_lookup() {
        let sums = "ABC123  holo-setup-0.2.0.exe\r\ndef456 *holo.exe\n";
        assert_eq!(
            sha256_for(sums, "holo-setup-0.2.0.exe").as_deref(),
            Some("abc123")
        );
        assert_eq!(sha256_for(sums, "holo.exe").as_deref(), Some("def456"));
        assert_eq!(sha256_for(sums, "holo-ui.exe"), None);
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn failed_attempt_is_remembered_until_installed() {
        let file = std::env::temp_dir().join(format!("holo-attempt-{}", std::process::id()));
        let (old, new) = (v("0.2.0-beta.0"), v("0.2.0-beta.1"));
        assert_eq!(failed_attempt(&file, &old), None);
        std::fs::write(&file, display(&new)).unwrap();
        assert_eq!(failed_attempt(&file, &old), Some(new.clone()));
        assert!(file.exists());
        assert_eq!(failed_attempt(&file, &new), None);
        assert!(!file.exists());
    }

    #[test]
    fn install_dir_comparison_ignores_case_and_trailing_slash() {
        assert!(same_dir(
            Path::new(r"C:\Users\a\AppData\Local\Programs\holo"),
            Path::new(r"c:\users\a\appdata\local\programs\holo\")
        ));
        assert!(!same_dir(Path::new(r"C:\holo"), Path::new(r"C:\holo2")));
    }
}
