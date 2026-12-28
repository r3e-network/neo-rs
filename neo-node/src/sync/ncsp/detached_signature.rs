//! Post-quantum `ML-DSA-65` (NIST FIPS 204) detached signature verification for
//! `NCSP v1` packages and fast-sync JSON catalogs.
//!
//! Envelope layout (`NMS1`, exact 5,269 bytes):
//! `magic(4)="NMS1" | version(1)=1 | reserved(3)=0 | pubkey(1952) | sig(3309)`.

use anyhow::{Context, Result, bail};
use neo_cryptography::pqc::{ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN, ml_dsa_65_verify};
use neo_cryptography::{Hex, Sha256Hasher};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

/// Magic bytes identifying a framed `ML-DSA-65` NCSP signature envelope.
pub(crate) const NCSP_SIG_MAGIC: [u8; 4] = *b"NMS1";
/// Current `NMS1` envelope version.
pub(crate) const NCSP_SIG_VERSION: u8 = 1;
/// Exact wire length of an `NMS1` detached signature envelope.
pub(crate) const NCSP_SIG_ENVELOPE_LEN: usize =
    8 + ML_DSA_65_PUBLIC_KEY_LEN + ML_DSA_65_SIGNATURE_LEN;

/// Domain-separation prefix for `.ncsp` package file signatures.
const FILE_DOMAIN: &[u8] = b"neo-ncsp-v1-sha256:";
/// Domain-separation prefix for fast-sync catalog JSON signatures.
const CATALOG_DOMAIN: &[u8] = b"neo-ncsp-catalog-v1-sha256:";

/// Environment variable pinning an operator-trusted `ML-DSA-65` public key
/// (3,904 hex chars = 1,952 bytes). When set, `import_ncsp_file` requires a valid
/// detached `<package>.sig` file matching this exact key.
pub(crate) const NCSP_ML_DSA_PUBKEY_ENV: &str = "NEO_NCSP_ML_DSA_PUBKEY";

/// Strictly decoded `NMS1` `ML-DSA-65` detached signature envelope.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NcspPqcSignature {
    pub(crate) public_key: Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>,
    pub(crate) signature: Box<[u8; ML_DSA_65_SIGNATURE_LEN]>,
}

impl NcspPqcSignature {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(NCSP_SIG_ENVELOPE_LEN);
        out.extend_from_slice(&NCSP_SIG_MAGIC);
        out.push(NCSP_SIG_VERSION);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(self.public_key.as_slice());
        out.extend_from_slice(self.signature.as_slice());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != NCSP_SIG_ENVELOPE_LEN {
            bail!(
                "invalid NCSP ML-DSA-65 signature envelope length {} (expected {NCSP_SIG_ENVELOPE_LEN})",
                bytes.len()
            );
        }
        if bytes[0..4] != NCSP_SIG_MAGIC {
            bail!("invalid NCSP ML-DSA-65 signature magic (expected 'NMS1')");
        }
        if bytes[4] != NCSP_SIG_VERSION {
            bail!("unsupported NCSP ML-DSA-65 signature version {}", bytes[4]);
        }
        if bytes[5..8] != [0u8; 3] {
            bail!("non-zero reserved bytes in NCSP ML-DSA-65 signature envelope");
        }
        let mut public_key = Box::new([0u8; ML_DSA_65_PUBLIC_KEY_LEN]);
        public_key.copy_from_slice(&bytes[8..8 + ML_DSA_65_PUBLIC_KEY_LEN]);
        let mut signature = Box::new([0u8; ML_DSA_65_SIGNATURE_LEN]);
        signature.copy_from_slice(&bytes[8 + ML_DSA_65_PUBLIC_KEY_LEN..]);
        Ok(Self {
            public_key,
            signature,
        })
    }
}

/// Parses an operator-pinned 1,952-byte `ML-DSA-65` public key from environment.
pub(crate) fn pinned_pubkey_from_env() -> Result<Option<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>>> {
    let Some(raw) = std::env::var_os(NCSP_ML_DSA_PUBKEY_ENV) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .context("NEO_NCSP_ML_DSA_PUBKEY must be valid UTF-8 hex")?
        .trim();
    if s.is_empty() {
        return Ok(None);
    }
    let decoded = Hex::try_decode(s).context("NEO_NCSP_ML_DSA_PUBKEY must be valid hex")?;
    if decoded.len() != ML_DSA_65_PUBLIC_KEY_LEN {
        bail!(
            "NEO_NCSP_ML_DSA_PUBKEY must be exactly {ML_DSA_65_PUBLIC_KEY_LEN} bytes (got {})",
            decoded.len()
        );
    }
    let mut out = Box::new([0u8; ML_DSA_65_PUBLIC_KEY_LEN]);
    out.copy_from_slice(&decoded);
    Ok(Some(out))
}

fn verify_domain_digest(
    domain: &[u8],
    digest: &[u8; 32],
    raw_sig_envelope: &[u8],
    pinned_pubkey: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
) -> Result<()> {
    let env = NcspPqcSignature::decode(raw_sig_envelope)?;
    if env.public_key.as_ref() != pinned_pubkey {
        bail!("NCSP ML-DSA-65 signer public key does not match pinned operator key");
    }
    let mut msg = Vec::with_capacity(domain.len() + 32);
    msg.extend_from_slice(domain);
    msg.extend_from_slice(digest);
    ml_dsa_65_verify(pinned_pubkey, &msg, &env.signature)
        .map_err(|e| anyhow::anyhow!("NCSP ML-DSA-65 signature verification failed: {e}"))
}

fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let file = File::open(path).with_context(|| format!("open {} for SHA-256", path.display()))?;
    sha256_reader(file)
}

fn sha256_reader(file: impl Read) -> Result<[u8; 32]> {
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

/// Verifies a detached `<ncsp_path>.sig` `ML-DSA-65` signature over `ncsp_path`.
pub(crate) fn verify_ncsp_file_pqc_signature(
    ncsp_path: &Path,
    sig_path: &Path,
    pinned_pubkey: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
) -> Result<()> {
    let file = File::open(ncsp_path).with_context(|| format!("open {}", ncsp_path.display()))?;
    verify_open_package(&file, sig_path, pinned_pubkey).map(|_| ())
}

/// Return the authenticated digest and leave the caller in control of the
/// same open file, so importing it never requires a second path lookup.
pub(super) fn verify_open_package(
    file: &File,
    sig_path: &Path,
    pinned_pubkey: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
) -> Result<[u8; 32]> {
    let raw_sig = std::fs::read(sig_path)
        .with_context(|| format!("read NCSP ML-DSA-65 signature {}", sig_path.display()))?;
    let digest = sha256_reader(file)?;
    verify_domain_digest(FILE_DOMAIN, &digest, &raw_sig, pinned_pubkey)?;
    Ok(digest)
}

/// Signs `ncsp_path` and writes the detached `NMS1` envelope to `sig_path`.
pub(crate) fn sign_ncsp_file(
    ncsp_path: &Path,
    sig_path: &Path,
    keypair: &neo_cryptography::pqc::MlDsa65KeyPair,
) -> Result<()> {
    let digest = sha256_file(ncsp_path)?;
    let envelope = sign_domain_digest(keypair, FILE_DOMAIN, &digest)?;
    write_atomic(sig_path, &envelope)
}

/// Signs catalog JSON bytes and writes the detached `NMS1` envelope to `sig_path`.
pub(crate) fn sign_ncsp_catalog(
    catalog_bytes: &[u8],
    sig_path: &Path,
    keypair: &neo_cryptography::pqc::MlDsa65KeyPair,
) -> Result<()> {
    let digest = neo_cryptography::Crypto::sha256(catalog_bytes);
    let envelope = sign_domain_digest(keypair, CATALOG_DOMAIN, &digest)?;
    write_atomic(sig_path, &envelope)
}

fn sign_domain_digest(
    keypair: &neo_cryptography::pqc::MlDsa65KeyPair,
    domain: &[u8],
    digest: &[u8; 32],
) -> Result<Vec<u8>> {
    let mut msg = Vec::with_capacity(domain.len() + 32);
    msg.extend_from_slice(domain);
    msg.extend_from_slice(digest);
    let signature = keypair
        .sign(&msg)
        .map_err(|e| anyhow::anyhow!("NCSP ML-DSA-65 signing failed: {e}"))?;
    Ok(NcspPqcSignature {
        public_key: Box::new(*keypair.public_key()),
        signature,
    }
    .encode())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("sig")
    ));
    {
        let mut file =
            std::fs::File::create(&tmp).with_context(|| format!("write {}", tmp.display()))?;
        std::io::Write::write_all(&mut file, bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(path).with_context(|| format!("replace {}", path.display()))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Verifies an `ML-DSA-65` detached signature over a fast-sync catalog JSON payload.
pub(crate) fn verify_ncsp_catalog_pqc_signature(
    catalog_bytes: &[u8],
    raw_sig_envelope: &[u8],
    pinned_pubkey: &[u8; ML_DSA_65_PUBLIC_KEY_LEN],
) -> Result<()> {
    let digest = neo_cryptography::Crypto::sha256(catalog_bytes);
    verify_domain_digest(CATALOG_DOMAIN, &digest, raw_sig_envelope, pinned_pubkey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::pqc::MlDsa65KeyPair;

    fn sign_domain(kp: &MlDsa65KeyPair, domain: &[u8], digest: &[u8; 32]) -> Vec<u8> {
        let mut msg = Vec::with_capacity(domain.len() + 32);
        msg.extend_from_slice(domain);
        msg.extend_from_slice(digest);
        let sig = kp.sign(&msg).expect("sign");
        NcspPqcSignature {
            public_key: Box::new(*kp.public_key()),
            signature: sig,
        }
        .encode()
    }

    #[test]
    fn nms1_envelope_round_trip_and_strict_framing() {
        let kp = MlDsa65KeyPair::generate().expect("keygen");
        let digest = [0x33u8; 32];
        let wire = sign_domain(&kp, FILE_DOMAIN, &digest);
        assert_eq!(wire.len(), NCSP_SIG_ENVELOPE_LEN);

        let decoded = NcspPqcSignature::decode(&wire).expect("decode");
        assert_eq!(decoded.public_key.as_slice(), kp.public_key().as_slice());

        let mut trailing = wire.clone();
        trailing.push(0);
        assert!(NcspPqcSignature::decode(&trailing).is_err());

        let mut bad_reserved = wire;
        bad_reserved[5] = 1;
        assert!(NcspPqcSignature::decode(&bad_reserved).is_err());
    }

    #[test]
    fn ncsp_file_and_catalog_pqc_signatures_verify_and_fail_closed() {
        let kp = MlDsa65KeyPair::generate().expect("keygen");
        let other = MlDsa65KeyPair::generate().expect("other");
        let dir = tempfile::tempdir().expect("tempdir");
        let ncsp_path = dir.path().join("chain.ncsp");
        let sig_path = dir.path().join("chain.ncsp.sig");
        std::fs::write(&ncsp_path, b"synthetic-ncsp-package-bytes").expect("write pkg");
        let file_digest = sha256_file(&ncsp_path).expect("hash");
        let file_sig = sign_domain(&kp, FILE_DOMAIN, &file_digest);
        std::fs::write(&sig_path, &file_sig).expect("write sig");

        assert!(verify_ncsp_file_pqc_signature(&ncsp_path, &sig_path, kp.public_key()).is_ok());
        assert!(verify_ncsp_file_pqc_signature(&ncsp_path, &sig_path, other.public_key()).is_err());

        // Flip 1 byte in file -> must fail.
        std::fs::write(&ncsp_path, b"synthetic-ncsp-package-byteS").expect("tamper");
        assert!(verify_ncsp_file_pqc_signature(&ncsp_path, &sig_path, kp.public_key()).is_err());

        // Catalog domain separation: file signature must not verify as catalog signature.
        let catalog = br#"{"version":1,"packages":[]}"#;
        let cat_digest = neo_cryptography::Crypto::sha256(catalog);
        let cat_sig = sign_domain(&kp, CATALOG_DOMAIN, &cat_digest);
        assert!(verify_ncsp_catalog_pqc_signature(catalog, &cat_sig, kp.public_key()).is_ok());
        assert!(verify_ncsp_catalog_pqc_signature(catalog, &file_sig, kp.public_key()).is_err());
        assert!(verify_ncsp_catalog_pqc_signature(b"{}", &cat_sig, kp.public_key()).is_err());
    }
}
