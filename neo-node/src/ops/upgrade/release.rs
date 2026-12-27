//! Fetch the package produced by .github/workflows/release.yml. Resolve by
//! platform and tag, never by following a URL from a release description.

use super::{
    DEFAULT_UPGRADE_REPO, MAX_BINARY_BYTES, MAX_METADATA_BYTES, atomic_replace_binary,
    extract_binary_from_targz, extract_binary_from_zip, fetch_bounded_bytes, fetch_release,
    host_release_target, validate_github_repo, validate_release_tag,
};
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncWriteExt;

#[derive(Deserialize)]
pub(super) struct Release {
    pub tag_name: String,
    pub html_url: String,
    pub draft: bool,
    pub prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

pub(super) async fn latest(client: &Client, repo: &str) -> Result<Release> {
    let repo = validate_github_repo(repo)?;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let bytes = fetch_bounded_bytes(client, &url, MAX_METADATA_BYTES).await?;
    serde_json::from_slice(&bytes).context("invalid GitHub release metadata")
}

pub(super) struct Package {
    name: String,
    asset: String,
    extension: &'static str,
    pub url: String,
}

impl Package {
    pub(super) fn new(repo: &str, tag: &str) -> Result<Self> {
        let repo = validate_github_repo(repo)?;
        let tag = validate_release_tag(tag)?;
        let (target, extension, _) = host_release_target()?;
        let name = format!("neo-rs-{tag}-{target}");
        let asset = format!("{name}.{extension}");
        let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
        Ok(Self {
            name,
            asset,
            extension,
            url,
        })
    }

    /// Bind the bytes of both assets to a single snapshot of the official
    /// release. The API digest and sidecar have the same publisher.
    pub(super) fn official(release: &Release) -> Result<(Self, Integrity)> {
        let package = Self::new(DEFAULT_UPGRADE_REPO, &release.tag_name)?;
        let archive = release.asset(&package.asset, &package.url, MAX_BINARY_BYTES)?;
        let checksum = release.asset(
            &format!("{}.sha256", package.asset),
            &format!("{}.sha256", package.url),
            MAX_METADATA_BYTES,
        )?;
        Ok((package, Integrity { archive, checksum }))
    }

    /// Download to private scratch storage, capping both advertised and actual
    /// lengths. Never decompress an archive before its digest is verified.
    pub(super) async fn download(
        &self,
        client: &Client,
        scratch: &Path,
        integrity: Option<&Integrity>,
    ) -> Result<()> {
        let sidecar =
            fetch_bounded_bytes(client, &format!("{}.sha256", self.url), MAX_METADATA_BYTES)
                .await?;
        let expected = self.checksum(&sidecar, integrity)?;
        let mut response = fetch_release(client, &self.url).await?;
        if let Some(len) = response.content_length() {
            ensure!(len <= MAX_BINARY_BYTES, "oversized release archive");
            if let Some(proof) = integrity {
                ensure!(len == proof.archive.size, "release archive length changed");
            }
        }
        let file = tokio::fs::File::create(scratch.join(&self.asset)).await?;
        let mut file = tokio::io::BufWriter::with_capacity(128 * 1024, file);
        let mut hash = Sha256::new();
        let mut written = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context("read release archive")?
        {
            written = written.saturating_add(chunk.len() as u64);
            ensure!(written <= MAX_BINARY_BYTES, "oversized release archive");
            file.write_all(&chunk).await?;
            hash.update(&chunk);
        }
        file.flush().await?;
        if let Some(proof) = integrity {
            ensure!(
                written == proof.archive.size,
                "release archive length changed"
            );
        }
        ensure!(
            written > 0 && neo_cryptography::Hex::encode(hash.finalize()) == expected,
            "release archive SHA-256 mismatch for '{}'",
            self.asset
        );
        Ok(())
    }

    fn checksum(&self, bytes: &[u8], integrity: Option<&Integrity>) -> Result<String> {
        let mut fields = std::str::from_utf8(bytes)?.split_whitespace();
        let digest = fields
            .next()
            .context("empty release checksum")?
            .to_ascii_lowercase();
        ensure!(valid_sha256(&digest), "malformed release SHA-256");
        if let Some(proof) = integrity {
            ensure!(
                proof.checksum.size == bytes.len() as u64
                    && proof.checksum.sha256
                        == neo_cryptography::Hex::encode(Sha256::digest(bytes)),
                "checksum file differs from the release metadata"
            );
            let name = fields.next().context("missing archive name in checksum")?;
            ensure!(
                name.strip_prefix('*').unwrap_or(name) == self.asset && fields.next().is_none(),
                "checksum does not name the expected release archive"
            );
            ensure!(
                digest == proof.archive.sha256,
                "archive digest differs from the release metadata"
            );
        }
        Ok(digest)
    }

    pub(super) fn unpack(&self, scratch: &Path, candidate: &Path) -> Result<()> {
        let archive = scratch.join(&self.asset);
        let bin = format!("neo-node{}", std::env::consts::EXE_SUFFIX);
        let extracted = scratch.join(format!(".{bin}.extracted"));
        if self.extension == "zip" {
            extract_binary_from_zip(&archive, &self.name, &bin, &extracted)?;
        } else {
            extract_binary_from_targz(&archive, &self.name, &bin, &extracted)?;
        }
        atomic_replace_binary(&extracted, candidate)
    }
}

pub(super) struct Integrity {
    archive: AssetDigest,
    checksum: AssetDigest,
}

struct AssetDigest {
    size: u64,
    sha256: String,
}

impl Release {
    fn asset(&self, name: &str, url: &str, max_bytes: u64) -> Result<AssetDigest> {
        let mut matches = self.assets.iter().filter(|asset| asset.name == name);
        let asset = matches
            .next()
            .with_context(|| format!("missing release asset '{name}'"))?;
        ensure!(matches.next().is_none(), "duplicate release asset '{name}'");
        ensure!(
            asset.state == "uploaded"
                && asset.browser_download_url == url
                && (1..=max_bytes).contains(&asset.size),
            "unexpected release asset '{name}'"
        );
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .filter(|s| valid_sha256(s))
            .with_context(|| format!("missing SHA-256 for release asset '{name}'"))?
            .to_ascii_lowercase();
        Ok(AssetDigest {
            size: asset.size,
            sha256,
        })
    }
}

#[cfg(test)]
mod tests;

fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
