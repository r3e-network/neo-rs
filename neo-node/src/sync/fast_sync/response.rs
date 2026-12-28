//! HTTP response boundaries for streaming and segmented package downloads.
//! Content-Length describes this response only. A 206 may stop short of
//! the end of the archive even for an open-ended request (RFC 9110 section 14.4).

use super::{
    DOWNLOAD_CHUNK_IDLE_TIMEOUT, MAX_DOWNLOAD_BYTES, Phase, SyncProgress, Unit,
    is_valid_sha256_hex, verify_downloaded_file, write_verified_marker,
};
use anyhow::{Context, Result, bail, ensure};
use futures::StreamExt;
use md5::{Digest, Md5};
use neo_cryptography::Hex;
use reqwest::{Client, Response, StatusCode, header};
use std::path::Path;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ByteRange {
    pub start: u64,
    /// Exclusive, so offsets and byte counts use the same convention.
    pub end: u64,
    pub total: Option<u64>,
}

impl ByteRange {
    pub(super) fn parse(value: &str) -> Option<Self> {
        fn number(text: &str) -> Option<u64> {
            text.bytes()
                .all(|c| c.is_ascii_digit())
                .then(|| text.parse().ok())
                .flatten()
        }
        let (unit, rest) = value.trim().split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (span, total) = rest.split_once('/')?;
        let (first, last) = span.split_once('-')?;
        let start = number(first)?;
        let end = number(last)?.checked_add(1)?;
        let total = if total == "*" {
            None
        } else {
            Some(number(total)?)
        };
        (start < end && total.is_none_or(|length| end <= length)).then_some(Self {
            start,
            end,
            total,
        })
    }

    pub(super) fn read(response: &Response, offset: u64) -> Result<Self> {
        let range = response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|s| s.to_str().ok())
            .and_then(Self::parse)
            .context("invalid or missing HTTP 206 Content-Range")?;
        ensure!(
            range.start == offset,
            "HTTP 206 Content-Range mismatch for resume offset {offset}"
        );
        ensure!(
            range.end <= MAX_DOWNLOAD_BYTES && range.total.is_none_or(|n| n <= MAX_DOWNLOAD_BYTES),
            "fast sync package size exceeds {MAX_DOWNLOAD_BYTES} byte cap"
        );
        ensure!(
            response
                .content_length()
                .is_none_or(|len| len == range.end - range.start),
            "HTTP 206 Content-Length differs from Content-Range"
        );
        Ok(range)
    }

    pub(super) fn check_segment(&self, last: u64, total: u64) -> Result<()> {
        ensure!(
            self.end - 1 == last && self.total.is_none_or(|n| n == total),
            "HTTP 206 Content-Range differs from requested segment or probed size"
        );
        Ok(())
    }
}

/// Never credit a partial response with a complete archive's byte count.
/// Continue immediately on a valid subrange, without spending retry slots.
pub(super) async fn download_attempt_single(
    client: &Client,
    url: &str,
    dest: &Path,
    checksum: Option<&str>,
    progress: &SyncProgress,
) -> Result<()> {
    progress.phase(Phase::Downloading);
    let mut offset = if dest.is_file() {
        dest.metadata()?.len()
    } else {
        0
    };
    ensure!(
        offset <= MAX_DOWNLOAD_BYTES,
        "fast sync resume offset exceeds maximum byte cap"
    );
    let mut known_total = None;
    // Bound requests even for an origin returning a byte at a time. If the
    // limit is reached the saved prefix is still usable on the next attempt.
    const MAX_WINDOWS: usize = 1024;
    for _ in 0..MAX_WINDOWS {
        let mut request = client.get(url);
        if offset > 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        let (end, total) = match response.status() {
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let _ = tokio::fs::remove_file(dest).await;
                bail!("range not satisfiable; partial file discarded");
            }
            StatusCode::PARTIAL_CONTENT => {
                ensure!(offset > 0, "unexpected HTTP 206 without a range request");
                let range = ByteRange::read(&response, offset)?;
                let Some(total) = range.total else {
                    // A valid archive header cannot prove this was the last
                    // window. Request an ordinary full body before replacing it.
                    offset = 0;
                    continue;
                };
                if known_total.is_some_and(|size| size != total) {
                    tokio::fs::remove_file(dest).await?;
                    bail!("HTTP 206 package size changed between ranges; partial file discarded");
                }
                known_total = Some(total);
                (Some(range.end), Some(total))
            }
            StatusCode::OK => {
                offset = 0;
                let length = response.content_length();
                ensure!(
                    length.is_none_or(|n| n <= MAX_DOWNLOAD_BYTES),
                    "fast sync package download exceeds maximum byte cap"
                );
                (length, length)
            }
            status => bail!("HTTP {status}"),
        };

        let (done, digest) =
            write_body(response, dest, offset, end, total, checksum, progress).await?;
        if total.is_some_and(|n| done < n) {
            offset = done;
            continue;
        }
        progress.phase(Phase::VerifyingDownload);
        let verified = match (checksum, digest) {
            (Some(expected), Some(actual)) => super::check_digest(expected, &actual),
            _ => verify_downloaded_file(dest, checksum).await,
        };
        if let Err(err) = verified {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(err);
        }
        if checksum.is_none() {
            let _ = write_verified_marker(dest, url, done);
        }
        return Ok(());
    }
    bail!("fast sync reached the limit of {MAX_WINDOWS} partial responses")
}

async fn write_body(
    response: Response,
    dest: &Path,
    start: u64,
    end: Option<u64>,
    total: Option<u64>,
    checksum: Option<&str>,
    progress: &SyncProgress,
) -> Result<(u64, Option<String>)> {
    let mut file = if start > 0 {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(dest)
            .await?
    } else {
        tokio::fs::File::create(dest).await?
    };
    // A fresh 200 can be hashed in one pass. A resumed file needs its
    // complete digest only once, after the final window has been flushed.
    let mut downloaded = start;
    progress.update(Phase::Downloading, Unit::Bytes, downloaded, total);
    let use_sha256 = start == 0 && checksum.is_some_and(is_valid_sha256_hex);
    let mut md5 = (start == 0 && checksum.is_some() && !use_sha256).then(Md5::new);
    let mut sha256 = use_sha256.then(neo_cryptography::Sha256Hasher::new);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .context("fast sync download stalled while reading chunk")?
    {
        let chunk = chunk.map_err(reqwest::Error::without_url)?;
        downloaded = downloaded
            .checked_add(chunk.len() as u64)
            .context("fast sync download size overflow")?;
        ensure!(
            downloaded <= end.unwrap_or(MAX_DOWNLOAD_BYTES),
            "fast sync package exceeded response length or maximum download cap"
        );
        if let Some(hasher) = md5.as_mut() {
            hasher.update(&chunk);
        }
        if let Some(hasher) = sha256.as_mut() {
            hasher.update(&chunk);
        }
        file.write_all(&chunk).await?;
        progress.update(Phase::Downloading, Unit::Bytes, downloaded, total);
    }
    file.flush().await?;
    ensure!(
        end.is_none_or(|n| n == downloaded),
        "short fast sync response after {downloaded} bytes"
    );
    let digest = sha256
        .map(|h| Hex::encode(h.finalize().as_slice()))
        .or_else(|| md5.map(|h| Hex::encode(h.finalize().as_slice())));
    Ok((downloaded, digest))
}
