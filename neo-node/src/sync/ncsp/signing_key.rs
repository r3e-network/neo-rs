//! Operator key files for NCSP `ML-DSA-65` signing.

use anyhow::{Context, Result, bail};
use neo_cryptography::Hex;
use neo_cryptography::pqc::{ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SEED_LEN, MlDsa65KeyPair};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use zeroize::Zeroizing;

const KEY_FORMAT: &str = "neo-ncsp-mldsa65-v1";
const KEY_ALGORITHM: &str = "ML-DSA-65";
const SCRYPT_LOG_N: u8 = 15;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
pub(crate) const SIGNING_PASSWORD_ENV: &str = "NEO_NCSP_SIGNING_PASSWORD";

#[derive(Debug, Serialize, Deserialize)]
struct NcspSigningKeyFile {
    format: String,
    algorithm: String,
    public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    n: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    r: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ciphertext: Option<String>,
}

/// Creates a new signing key file. Refuses to overwrite unless `force` is set.
pub(crate) fn generate_key_file(
    path: &Path,
    password: Option<&str>,
    force: bool,
) -> Result<MlDsa65KeyPair> {
    if path.exists() && !force {
        bail!(
            "refusing to overwrite existing signing key {}; pass --force to replace it",
            path.display()
        );
    }
    let keypair =
        MlDsa65KeyPair::generate().map_err(|e| anyhow::anyhow!("generate ML-DSA-65 key: {e}"))?;
    write_key_file(path, &keypair, password)?;
    Ok(keypair)
}

/// Loads a signing key file, decrypting the seed when the file is encrypted.
pub(crate) fn load_key_file(path: &Path, password: Option<&str>) -> Result<MlDsa65KeyPair> {
    let raw = fs::read(path).with_context(|| format!("read signing key {}", path.display()))?;
    let file: NcspSigningKeyFile = serde_json::from_slice(&raw)
        .with_context(|| format!("parse signing key {}", path.display()))?;
    if file.format != KEY_FORMAT || file.algorithm != KEY_ALGORITHM {
        bail!(
            "unsupported signing key format {} / {}",
            file.format,
            file.algorithm
        );
    }
    let public_key = decode_fixed::<ML_DSA_65_PUBLIC_KEY_LEN>(&file.public_key, "public_key")?;
    let seed = if let Some(seed_hex) = file.seed.as_deref() {
        if file.ciphertext.is_some() {
            bail!("signing key cannot contain both seed and ciphertext");
        }
        decode_fixed::<ML_DSA_65_SEED_LEN>(seed_hex, "seed")?
    } else {
        decrypt_seed(&file, password)?
    };
    let keypair = MlDsa65KeyPair::from_seed(seed)
        .map_err(|e| anyhow::anyhow!("reconstruct ML-DSA-65 key: {e}"))?;
    if keypair.public_key() != &public_key {
        bail!("signing key public_key does not match the stored seed");
    }
    Ok(keypair)
}

/// Resolves the signing password from `--password-file` or the environment.
pub(crate) fn load_signing_password(
    password_file: Option<&Path>,
) -> Result<Option<Zeroizing<String>>> {
    if let Some(path) = password_file {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read password file {}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            bail!("password file {} is empty", path.display());
        }
        return Ok(Some(Zeroizing::new(trimmed)));
    }
    match std::env::var(SIGNING_PASSWORD_ENV) {
        Ok(value) if !value.is_empty() => Ok(Some(Zeroizing::new(value))),
        _ => Ok(None),
    }
}

fn write_key_file(path: &Path, keypair: &MlDsa65KeyPair, password: Option<&str>) -> Result<()> {
    let public_key = Hex::encode(keypair.public_key());
    let file = if let Some(password) = password {
        let (salt, nonce, ciphertext) = encrypt_seed(keypair.seed().as_slice(), password)?;
        NcspSigningKeyFile {
            format: KEY_FORMAT.to_string(),
            algorithm: KEY_ALGORITHM.to_string(),
            public_key,
            seed: None,
            kdf: Some("scrypt".to_string()),
            n: Some(1 << SCRYPT_LOG_N),
            r: Some(SCRYPT_R),
            p: Some(SCRYPT_P),
            salt: Some(Hex::encode(&salt)),
            nonce: Some(Hex::encode(&nonce)),
            ciphertext: Some(Hex::encode(&ciphertext)),
        }
    } else {
        NcspSigningKeyFile {
            format: KEY_FORMAT.to_string(),
            algorithm: KEY_ALGORITHM.to_string(),
            public_key,
            seed: Some(Hex::encode(keypair.seed().as_slice())),
            kdf: None,
            n: None,
            r: None,
            p: None,
            salt: None,
            nonce: None,
            ciphertext: None,
        }
    };
    let json = serde_json::to_vec_pretty(&file).context("encode signing key")?;
    write_secret_file(path, &json)
}

fn encrypt_seed(seed: &[u8], password: &str) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};

    let mut salt = vec![0u8; SALT_LEN];
    let mut nonce_bytes = vec![0u8; NONCE_LEN];
    getrandom_bytes(&mut salt)?;
    getrandom_bytes(&mut nonce_bytes)?;
    let key = derive_key(password, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_slice())
        .map_err(|e| anyhow::anyhow!("init AES-256-GCM: {e}"))?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), seed)
        .map_err(|e| anyhow::anyhow!("encrypt signing seed: {e}"))?;
    Ok((salt, nonce_bytes, ciphertext))
}

fn decrypt_seed(
    file: &NcspSigningKeyFile,
    password: Option<&str>,
) -> Result<[u8; ML_DSA_65_SEED_LEN]> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};

    let Some(password) = password else {
        bail!("encrypted signing key requires --password-file or NEO_NCSP_SIGNING_PASSWORD");
    };
    if file.kdf.as_deref() != Some("scrypt") {
        bail!("encrypted signing key must use scrypt");
    }
    let salt = decode_hex(file.salt.as_deref().unwrap_or(""), "salt")?;
    let nonce = decode_hex(file.nonce.as_deref().unwrap_or(""), "nonce")?;
    let ciphertext = decode_hex(file.ciphertext.as_deref().unwrap_or(""), "ciphertext")?;
    if nonce.len() != NONCE_LEN {
        bail!("encrypted signing key nonce must be {NONCE_LEN} bytes");
    }
    let key = derive_key_with_params(password, &salt, file.n, file.r, file.p)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_slice())
        .map_err(|e| anyhow::anyhow!("init AES-256-GCM: {e}"))?;
    let plain = cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_slice())
        .map_err(|_| {
            anyhow::anyhow!("signing key password is incorrect or the key file is corrupt")
        })?;
    if plain.len() != ML_DSA_65_SEED_LEN {
        bail!("decrypted signing seed has the wrong length");
    }
    let mut seed = [0u8; ML_DSA_65_SEED_LEN];
    seed.copy_from_slice(&plain);
    Ok(seed)
}

fn derive_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    derive_key_with_params(
        password,
        salt,
        Some(1u32 << SCRYPT_LOG_N),
        Some(SCRYPT_R),
        Some(SCRYPT_P),
    )
}

fn derive_key_with_params(
    password: &str,
    salt: &[u8],
    n: Option<u32>,
    r: Option<u32>,
    p: Option<u32>,
) -> Result<Zeroizing<[u8; 32]>> {
    let n_val = n.unwrap_or(1u32 << SCRYPT_LOG_N);
    if !n_val.is_power_of_two() {
        bail!("encrypted signing key scrypt n ({n_val}) must be a power of two");
    }
    let log_n = u8::try_from(n_val.trailing_zeros())
        .map_err(|_| anyhow::anyhow!("encrypted signing key scrypt n out of range"))?;
    if !(12..=20).contains(&log_n) {
        bail!("encrypted signing key scrypt log_n ({log_n}) is outside safe bounds 12..=20");
    }
    let r_val = r.unwrap_or(SCRYPT_R);
    if !(1..=32).contains(&r_val) {
        bail!("encrypted signing key scrypt r ({r_val}) is outside safe bounds 1..=32");
    }
    let p_val = p.unwrap_or(SCRYPT_P);
    if !(1..=16).contains(&p_val) {
        bail!("encrypted signing key scrypt p ({p_val}) is outside safe bounds 1..=16");
    }
    let params = scrypt::Params::new(log_n, r_val, p_val, 32)
        .map_err(|e| anyhow::anyhow!("scrypt params: {e}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    scrypt::scrypt(password.as_bytes(), salt, &params, key.as_mut())
        .map_err(|e| anyhow::anyhow!("scrypt: {e}"))?;
    Ok(key)
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create signing key directory {}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }
    set_secret_permissions(&tmp)?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("replace {}", path.display()))?;
    }
    fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    set_secret_permissions(path)?;
    Ok(())
}

fn set_secret_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn decode_fixed<const N: usize>(hex: &str, field: &str) -> Result<[u8; N]> {
    let bytes = decode_hex(hex, field)?;
    if bytes.len() != N {
        bail!("signing key {field} must be {N} bytes");
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn decode_hex(hex: &str, field: &str) -> Result<Vec<u8>> {
    Hex::try_decode(hex.trim()).with_context(|| format!("signing key {field} must be hex"))
}

fn getrandom_bytes(out: &mut [u8]) -> Result<()> {
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ncsp_signing_keyfile_sign_and_verify_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key_path = dir.path().join("signer.json");
        let pkg = dir.path().join("chain.ncsp");
        let sig = dir.path().join("chain.ncsp.sig");
        std::fs::write(&pkg, b"package-bytes").expect("write pkg");

        let generated = generate_key_file(&key_path, Some("correct horse"), false).expect("keygen");
        assert!(generate_key_file(&key_path, Some("correct horse"), false).is_err());
        assert!(load_key_file(&key_path, None).is_err());
        assert!(load_key_file(&key_path, Some("wrong")).is_err());
        let loaded = load_key_file(&key_path, Some("correct horse")).expect("load");
        assert_eq!(loaded.public_key(), generated.public_key());

        super::super::detached_signature::sign_ncsp_file(&pkg, &sig, &loaded).expect("sign");
        super::super::detached_signature::verify_ncsp_file_pqc_signature(
            &pkg,
            &sig,
            loaded.public_key(),
        )
        .expect("verify");
        std::fs::write(&pkg, b"package-byteS").expect("tamper");
        assert!(
            super::super::detached_signature::verify_ncsp_file_pqc_signature(
                &pkg,
                &sig,
                loaded.public_key()
            )
            .is_err()
        );

        let catalog = dir.path().join("config.json");
        let catalog_sig = dir.path().join("config.json.sig");
        let catalog_bytes = br#"{"version":1,"packages":[]}"#;
        std::fs::write(&catalog, catalog_bytes).expect("write catalog");
        super::super::detached_signature::sign_ncsp_catalog(catalog_bytes, &catalog_sig, &loaded)
            .expect("sign catalog");
        let raw_sig = std::fs::read(&catalog_sig).expect("read catalog sig");
        super::super::detached_signature::verify_ncsp_catalog_pqc_signature(
            catalog_bytes,
            &raw_sig,
            loaded.public_key(),
        )
        .expect("verify catalog");
        assert!(
            super::super::detached_signature::verify_ncsp_catalog_pqc_signature(
                br#"{"version":1,"packages":[1]}"#,
                &raw_sig,
                loaded.public_key(),
            )
            .is_err()
        );
    }
}
