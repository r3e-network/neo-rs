//! `NCSP v3` manifest readers, writers, and package header probes.

use super::codec::{compress_payload, decompress_payload, sha256_prefix4};
use super::constants::*;
use super::header::NcspFileHeader;
use super::manifest_v3::NcspV3Manifest;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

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

/// Fast pre-flight validation of an `NCSP v3` file header and manifest integrity tag.
pub(crate) fn verify_ncsp_file_header(path: &Path) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let (_hdr, _manifest) = read_v3_manifest(&mut file)?;
    Ok(())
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
    read_manifest(r, super::ImportLayout::V3)
}

pub(in crate::sync::ncsp) fn read_manifest(
    r: &mut impl Read,
    layout: super::ImportLayout,
) -> Result<(NcspFileHeader, NcspV3Manifest)> {
    let mut hdr_buf = [0u8; NCSP_HEADER_SIZE];
    r.read_exact(&mut hdr_buf)
        .context("read NCSP v3 file header")?;
    let header = NcspFileHeader::decode(&hdr_buf, layout)?;
    let mut compressed = vec![0u8; header.manifest_compressed_len as usize];
    r.read_exact(&mut compressed)
        .context("read NCSP v3 compressed manifest")?;
    if sha256_prefix4(&compressed) != header.manifest_sha256_prefix4 {
        bail!("NCSP v3 manifest SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, header.manifest_uncompressed_len as usize)?;
    let manifest = NcspV3Manifest::decode(&raw, layout)?;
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
