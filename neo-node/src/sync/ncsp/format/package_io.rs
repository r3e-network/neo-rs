//! Manifest readers, writers, and package header probes.

use super::constants::*;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use super::codec::{compress_payload, decompress_payload, sha256_prefix4};
use super::header::NcspFileHeader;
use super::manifest_v1::NcspManifest;
use super::manifest_v2::NcspV2Manifest;
use super::manifest_v3::NcspV3Manifest;

pub(crate) fn write_manifest(
    w: &mut impl Write,
    manifest: &NcspManifest,
    flags: u8,
    zstd_level: i32,
) -> Result<u64> {
    let raw = manifest.encode()?;
    if raw.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP manifest exceeds max size");
    }
    let compressed = compress_payload(&raw, zstd_level)?;
    if compressed.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP compressed manifest exceeds max size");
    }
    let header = NcspFileHeader {
        version: NCSP_VERSION,
        flags,
        manifest_uncompressed_len: raw.len() as u32,
        manifest_compressed_len: compressed.len() as u32,
        manifest_sha256_prefix4: sha256_prefix4(&compressed),
    };
    w.write_all(&header.encode())?;
    w.write_all(&compressed)?;
    Ok((NCSP_HEADER_SIZE + compressed.len()) as u64)
}

pub(crate) fn read_manifest(r: &mut impl Read) -> Result<(NcspFileHeader, NcspManifest)> {
    let mut hdr_buf = [0u8; NCSP_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)
        .context("read NCSP file header")?;
    let header = NcspFileHeader::decode(&hdr_buf)?;
    let mut compressed = vec![0u8; header.manifest_compressed_len as usize];
    r.read_exact(&mut compressed)
        .context("read NCSP compressed manifest")?;
    let got_tag = sha256_prefix4(&compressed);
    if got_tag != header.manifest_sha256_prefix4 {
        bail!("NCSP manifest SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, header.manifest_uncompressed_len as usize)?;
    let manifest = NcspManifest::decode(&raw)?;
    if ((header.flags & FLAG_HAS_ZK_PROOF) != 0) != manifest.zk_empty_chain_proof.is_some() {
        bail!("NCSP header FLAG_HAS_ZK_PROOF disagrees with manifest payload");
    }
    Ok((header, manifest))
}

/// Returns `true` if `path` has a `.ncsp` extension or begins with the `NCSP` magic.
pub(crate) fn is_ncsp_file(path: &Path) -> Result<bool> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ncsp"))
    {
        return Ok(true);
    }
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    Ok(n == 4 && magic == NCSP_MAGIC)
}

/// Fast pre-flight validation of an `.ncsp` file header and manifest integrity tag.
pub(crate) fn verify_ncsp_file_header(path: &Path) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    match peek_ncsp_version(path)? {
        Some(NCSP_VERSION_V2) => {
            let (_hdr, _manifest) = read_v2_manifest(&mut file)?;
        }
        Some(NCSP_VERSION_V3) => {
            let (_hdr, _manifest) = read_v3_manifest(&mut file)?;
        }
        _ => {
            let (_hdr, _manifest) = read_manifest(&mut file)?;
        }
    }
    Ok(())
}

/// Writes an `NCSP v2` header and manifest.
pub(crate) fn write_v2_manifest(
    w: &mut impl Write,
    manifest: &NcspV2Manifest,
    zstd_level: i32,
) -> Result<u64> {
    let raw = manifest.encode()?;
    if raw.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP v2 manifest exceeds max size");
    }
    let compressed = compress_payload(&raw, zstd_level)?;
    let header = NcspFileHeader {
        version: NCSP_VERSION_V2,
        flags: 0,
        manifest_uncompressed_len: raw.len() as u32,
        manifest_compressed_len: compressed.len() as u32,
        manifest_sha256_prefix4: sha256_prefix4(&compressed),
    };
    w.write_all(&header.encode())?;
    w.write_all(&compressed)?;
    Ok((NCSP_HEADER_SIZE + compressed.len()) as u64)
}

/// Reads an `NCSP v2` header and manifest.
pub(crate) fn read_v2_manifest(r: &mut impl Read) -> Result<(NcspFileHeader, NcspV2Manifest)> {
    let mut hdr_buf = [0u8; NCSP_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)
        .context("read NCSP v2 file header")?;
    let header = NcspFileHeader::decode(&hdr_buf)?;
    if header.version != NCSP_VERSION_V2 {
        bail!(
            "NCSP v2 manifest reader expected version {NCSP_VERSION_V2}, found {}",
            header.version
        );
    }
    let mut compressed = vec![0u8; header.manifest_compressed_len as usize];
    r.read_exact(&mut compressed)
        .context("read NCSP v2 compressed manifest")?;
    if sha256_prefix4(&compressed) != header.manifest_sha256_prefix4 {
        bail!("NCSP v2 manifest SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, header.manifest_uncompressed_len as usize)?;
    let manifest = NcspV2Manifest::decode(&raw)?;
    Ok((header, manifest))
}

/// Writes an `NCSP v3` header and manifest.
pub(crate) fn write_v3_manifest(
    w: &mut impl Write,
    manifest: &NcspV3Manifest,
    zstd_level: i32,
) -> Result<u64> {
    let raw = manifest.encode()?;
    if raw.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP v3 manifest exceeds max size");
    }
    let compressed = compress_payload(&raw, zstd_level)?;
    if compressed.len() > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP v3 compressed manifest exceeds max size");
    }
    let header = NcspFileHeader {
        version: NCSP_VERSION_V3,
        flags: 0,
        manifest_uncompressed_len: raw.len() as u32,
        manifest_compressed_len: compressed.len() as u32,
        manifest_sha256_prefix4: sha256_prefix4(&compressed),
    };
    w.write_all(&header.encode())?;
    w.write_all(&compressed)?;
    Ok((NCSP_HEADER_SIZE + compressed.len()) as u64)
}

/// Reads an `NCSP v3` header and manifest.
pub(crate) fn read_v3_manifest(r: &mut impl Read) -> Result<(NcspFileHeader, NcspV3Manifest)> {
    let mut hdr_buf = [0u8; NCSP_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)
        .context("read NCSP v3 file header")?;
    let header = NcspFileHeader::decode(&hdr_buf)?;
    if header.version != NCSP_VERSION_V3 {
        bail!(
            "NCSP v3 manifest reader expected version {NCSP_VERSION_V3}, found {}",
            header.version
        );
    }
    let mut compressed = vec![0u8; header.manifest_compressed_len as usize];
    r.read_exact(&mut compressed)
        .context("read NCSP v3 compressed manifest")?;
    if sha256_prefix4(&compressed) != header.manifest_sha256_prefix4 {
        bail!("NCSP v3 manifest SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, header.manifest_uncompressed_len as usize)?;
    let manifest = NcspV3Manifest::decode(&raw)?;
    Ok((header, manifest))
}

/// Returns the NCSP header version, or `None` when the file is shorter than a header.
pub(crate) fn peek_ncsp_version(path: &Path) -> Result<Option<u8>> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hdr = [0u8; NCSP_HEADER_SIZE];
    let n = file.read(&mut hdr)?;
    if n < NCSP_HEADER_SIZE || hdr[0..4] != NCSP_MAGIC {
        return Ok(None);
    }
    Ok(Some(hdr[4]))
}
