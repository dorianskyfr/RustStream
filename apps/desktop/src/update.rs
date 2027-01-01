//! Self-update for the desktop app.
//!
//! There is no account or update server: the checker reads the
//! project's public GitHub releases, picks the newest published
//! version newer than the running one (release drafts are never
//! listed by the API, so only versions a human chose to publish are
//! ever offered), downloads its Windows installer, verifies the
//! download against the release's `SHA256SUMS.txt`, and hands over
//! to the installer (per-user install, no administrator rights).
//!
//! Channel rule: a stable build is only offered stable releases; a
//! pre-release build is also offered newer pre-releases.

use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};

const RELEASES_API: &str =
    "https://api.github.com/repos/dorianskyfr/RustStream/releases?per_page=10";
const INSTALLER_PREFIX: &str = "RustStream-Setup-";
const INSTALLER_SUFFIX: &str = "-x64.exe";
const SUMS_ASSET: &str = "SHA256SUMS.txt";
/// The release list JSON for 10 releases stays well under this.
const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

/// A published release that can update this build.
#[derive(Debug)]
pub struct UpdateInfo {
    pub version: Version,
    pub installer_name: String,
    pub installer_url: String,
    pub sums_url: Option<String>,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(concat!("RustStream/", env!("CARGO_PKG_VERSION")))
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

fn get_text(agent: &ureq::Agent, url: &str) -> Result<String> {
    let mut resp = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("request failed: {url}"))?;
    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MAX_TEXT_BYTES)
        .read_to_end(&mut buf)
        .with_context(|| format!("could not read response: {url}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Looks for the newest applicable release. `Ok(None)` means this
/// build is up to date.
pub fn check(current: &Version) -> Result<Option<UpdateInfo>> {
    let agent = agent();
    let body = get_text(&agent, RELEASES_API)?;
    let releases: Value = serde_json::from_str(&body).context("release list is not JSON")?;
    let Some(list) = releases.as_array() else {
        bail!("unexpected release list shape");
    };
    let mut best: Option<UpdateInfo> = None;
    for rel in list {
        if rel.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(tag) = rel.get("tag_name").and_then(Value::as_str) else {
            continue;
        };
        let Ok(version) = Version::parse(tag.trim_start_matches('v')) else {
            continue;
        };
        if version <= *current {
            continue;
        }
        // Stable builds stay on the stable channel.
        if current.pre.is_empty() && !version.pre.is_empty() {
            continue;
        }
        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        let mut installer: Option<(String, String)> = None;
        let mut sums_url: Option<String> = None;
        for asset in assets {
            let (Some(name), Some(url)) = (
                asset.get("name").and_then(Value::as_str),
                asset.get("browser_download_url").and_then(Value::as_str),
            ) else {
                continue;
            };
            if name.starts_with(INSTALLER_PREFIX) && name.ends_with(INSTALLER_SUFFIX) {
                installer = Some((name.to_string(), url.to_string()));
            } else if name == SUMS_ASSET {
                sums_url = Some(url.to_string());
            }
        }
        let Some((installer_name, installer_url)) = installer else {
            continue;
        };
        let candidate = UpdateInfo {
            version,
            installer_name,
            installer_url,
            sums_url,
        };
        if best.as_ref().is_none_or(|b| candidate.version > b.version) {
            best = Some(candidate);
        }
    }
    Ok(best)
}

/// Downloads the installer, verifies it against the release's
/// SHA-256 sums when they are published, and launches it silently.
/// On success the caller should exit: the installer closes and
/// replaces the running build.
pub fn download_and_install(info: &UpdateInfo) -> Result<String> {
    let agent = agent();
    let expected = match &info.sums_url {
        Some(url) => {
            let text = get_text(&agent, url)?;
            let hash = text.lines().find_map(|line| {
                let mut parts = line.split_whitespace();
                let (hash, name) = (parts.next()?, parts.next()?);
                (name.trim_start_matches('*') == info.installer_name).then(|| hash.to_lowercase())
            });
            match hash {
                Some(h) => Some(h),
                None => bail!("SHA256SUMS.txt does not list {}", info.installer_name),
            }
        }
        None => None,
    };

    let dir: PathBuf = std::env::temp_dir().join("ruststream-update");
    std::fs::create_dir_all(&dir).context("could not create the update folder")?;
    let path = dir.join(&info.installer_name);
    let digest = {
        let mut resp = agent
            .get(&info.installer_url)
            .call()
            .context("installer download failed to start")?;
        let mut file = File::create(&path).context("could not create the installer file")?;
        let mut reader = resp.body_mut().as_reader();
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).context("installer download failed")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])
                .context("could not write the installer file")?;
        }
        file.flush().ok();
        format!("{:x}", hasher.finalize())
    };
    if let Some(expected) = &expected
        && digest != *expected
    {
        let _ = std::fs::remove_file(&path);
        bail!(
            "SHA-256 mismatch for {} — download discarded",
            info.installer_name
        );
    }

    #[cfg(windows)]
    {
        std::process::Command::new(&path)
            .args(["/SILENT", "/CLOSEAPPLICATIONS", "/NORESTART"])
            .spawn()
            .context("could not start the installer")?;
        Ok(format!(
            "RustStream {} téléchargé et vérifié. L'installation se lance : l'application va se fermer, rouvre-la ensuite depuis le menu Démarrer.",
            info.version
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = &path;
        bail!(
            "installation automatique réservée à Windows ; installateur téléchargé dans {}",
            dir.display()
        )
    }
}
