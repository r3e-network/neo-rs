//! Operator CLI for NCSP `ML-DSA-65` key generation, signing, and verification.

use anyhow::{Context, Result, bail};

fn default_detached_sig_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(".sig");
    std::path::PathBuf::from(raw)
}

fn parse_ncsp_pubkey_hex(
    raw: &str,
) -> Result<Box<[u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN]>> {
    let decoded = neo_cryptography::Hex::try_decode(raw.trim())
        .context("NCSP ML-DSA-65 public key must be valid hex")?;
    if decoded.len() != neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN {
        bail!(
            "NCSP ML-DSA-65 public key must be exactly {} bytes (got {})",
            neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN,
            decoded.len()
        );
    }
    let mut out = Box::new([0u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN]);
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn resolve_ncsp_verify_pubkey(
    cli_pubkey: Option<&str>,
) -> Result<Box<[u8; neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN]>> {
    if let Some(raw) = cli_pubkey {
        return parse_ncsp_pubkey_hex(raw);
    }
    crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?.ok_or_else(|| {
        anyhow::anyhow!(
            "NCSP verify requires --pubkey or {}",
            crate::sync::ncsp::detached_signature::NCSP_ML_DSA_PUBKEY_ENV
        )
    })
}

pub(crate) fn run_ncsp_signing_command(command: &crate::cli::NcspCommand) -> Result<()> {
    use crate::cli::NcspCommand;
    use crate::sync::ncsp::detached_signature::{
        sign_ncsp_catalog, sign_ncsp_file, verify_ncsp_catalog_pqc_signature,
        verify_ncsp_file_pqc_signature,
    };
    use crate::sync::ncsp::signing_key::{generate_key_file, load_key_file, load_signing_password};

    match command {
        NcspCommand::Stage(_) => {
            anyhow::bail!("ncsp stage requires the dedicated storage bootstrap")
        }
        NcspCommand::Keygen {
            out,
            password_file,
            force,
        } => {
            let password = load_signing_password(password_file.as_deref())?;
            let keypair = generate_key_file(out, password.as_deref().map(String::as_str), *force)?;
            println!("wrote signing key {}", out.display());
            println!(
                "public_key: {}",
                neo_cryptography::Hex::encode(keypair.public_key())
            );
            Ok(())
        }
        NcspCommand::Pubkey { key, password_file } => {
            let password = load_signing_password(password_file.as_deref())?;
            let keypair = load_key_file(key, password.as_deref().map(String::as_str))?;
            println!("{}", neo_cryptography::Hex::encode(keypair.public_key()));
            Ok(())
        }
        NcspCommand::Sign {
            key,
            package,
            password_file,
            output,
        } => {
            let password = load_signing_password(password_file.as_deref())?;
            let keypair = load_key_file(key, password.as_deref().map(String::as_str))?;
            let sig_path = output
                .clone()
                .unwrap_or_else(|| default_detached_sig_path(package));
            sign_ncsp_file(package, &sig_path, &keypair)?;
            println!("wrote package signature {}", sig_path.display());
            Ok(())
        }
        NcspCommand::Verify {
            package,
            sig,
            pubkey,
        } => {
            let pinned = resolve_ncsp_verify_pubkey(pubkey.as_deref())?;
            let sig_path = sig
                .clone()
                .unwrap_or_else(|| default_detached_sig_path(package));
            verify_ncsp_file_pqc_signature(package, &sig_path, &pinned)?;
            println!("package signature verified: {}", package.display());
            Ok(())
        }
        NcspCommand::Inspect {
            package,
            sig,
            pubkey,
            pins,
            state_input,
            state_stream,
            target,
        } => {
            let pinned = resolve_ncsp_verify_pubkey(pubkey.as_deref())?;
            let sig = sig
                .clone()
                .unwrap_or_else(|| default_detached_sig_path(package));
            let report = super::indexed::inspect(
                package,
                &sig,
                &pinned,
                pins,
                state_input.as_deref(),
                state_stream.as_deref(),
                target,
            )?;
            println!("{report}");
            Ok(())
        }
        NcspCommand::SignCatalog {
            key,
            catalog,
            password_file,
            output,
        } => {
            let password = load_signing_password(password_file.as_deref())?;
            let keypair = load_key_file(key, password.as_deref().map(String::as_str))?;
            let catalog_bytes = std::fs::read(catalog)
                .with_context(|| format!("read catalog {}", catalog.display()))?;
            let sig_path = output
                .clone()
                .unwrap_or_else(|| default_detached_sig_path(catalog));
            sign_ncsp_catalog(&catalog_bytes, &sig_path, &keypair)?;
            println!("wrote catalog signature {}", sig_path.display());
            Ok(())
        }
        NcspCommand::VerifyCatalog {
            catalog,
            sig,
            pubkey,
        } => {
            let pinned = resolve_ncsp_verify_pubkey(pubkey.as_deref())?;
            let catalog_bytes = std::fs::read(catalog)
                .with_context(|| format!("read catalog {}", catalog.display()))?;
            let sig_path = sig
                .clone()
                .unwrap_or_else(|| default_detached_sig_path(catalog));
            let raw_sig = std::fs::read(&sig_path)
                .with_context(|| format!("read catalog signature {}", sig_path.display()))?;
            verify_ncsp_catalog_pqc_signature(&catalog_bytes, &raw_sig, &pinned)?;
            println!("catalog signature verified: {}", catalog.display());
            Ok(())
        }
    }
}
