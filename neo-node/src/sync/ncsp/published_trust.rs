//! Built-in MainNet trust anchors for the published `NCSP v2` catalog.
//!
//! Operators can override the verifying key with `NEO_NCSP_ML_DSA_PUBKEY` and
//! the state-root RPC list with `NEO_NCSP_STATE_ROOT_RPC` or
//! `NEO_REFERENCE_ROOTS_RPC`. The NGD `.acc` path does not use these anchors.

use anyhow::{Context, Result, bail};
use neo_cryptography::Hex;
use neo_cryptography::pqc::ML_DSA_65_PUBLIC_KEY_LEN;
use neo_primitives::constants::MAINNET_MAGIC;

/// Published `ML-DSA-65` verifying key for the MainNet `NCSP v2` catalog.
pub(crate) const PUBLISHED_ML_DSA_PUBKEY_HEX: &str = "2a8262729b35f1e8515b3f49cec08929dfe089f66f6b82b51120faaf09f5dfdb70993233cb6c2eca09beaadd712633ed9fd041d91332160c993d695d91c2d13a3a9734b218da445a0e46df1176db9497582266ba55e956158a22d76db939de9a572c7b83f0b8150e691c4052e54744c0b1ec4ff2733f596df628945c7e85cf1ba43a1eb12e808522d21cc87e12a699635b3551cd4a64c9f2fac40421f1441319a34f3aa8fd610b093d0479b690cf7ec15303000ba0e6527fbe52983531aaf242ce76fb6503f79ed5adf0de6d36dadacf3fcd4e0526ca25d9cdfa55c7edf04459ad2ab32bb9d589b862289739977b97155ef24aa598fedef66c4a7faba5db8bc31f67b01559cfd0ebdde82c8ed4c3908311bad5b8e69bbd1faa3fb187e969bfb03ed89a0c49f8625b3a09edc34a10ae0e7b591f2e58886df30774e5938b4b62017a6dbc6a6cd41f9fb9c5a5f1b62e7c349d79e7c51ff6264662dad05c78e4c55cfe217bbb32ac45c87543efb9c125946a8ca09aabb1c18a6978c0ddc108cb00a7d2b280db654be52cdd5d7606b261b58d6cd122eb7441d88c1f7c482bc18f0781ec1fc7ea70099d559aa49390abeaad2682626cf20d63b13c91a7a92788cbdca3593e9962a87939278cd76debd389081d6d7e1bd64f2d075ac49d8e584f7530d0714a27ab1d2a917a37e081d5b3229e473f103edc7094c3bef880c1953a2a12d608e4b4964ec4775b30c1a3ae5fa28c33964ed54e099b33befe400ea91037454c3420c522d4ce9588b6c11faf9686b92fba47fc8416f7bb873f2e58c69ab8d45fd4c4b2c81330bf23b8aee96f661563c85cb3e24c8ea92d7f7808d8eef3030829298a94fb49028afe3be40977f506212e1d02bf6323ffe63591f3f1b818dccf4e4efbe8ffc7a704e81233fd63680c0c6d1f05463a00a10cad143907b3df73d24ef1c9f7c4314f7e45ad309662131e5550993a5d39d704358633e69cc89c5028c2859f897b5830dc3ac118b62bf86afc5759cf90098412fc82ba7b631e44dfd12d1d6d5bc21e561b83cd2e5b2bdd23c844d833850dbfe147e03243c0794d24b735da6118472fb5f5126da2a33c40726d644c66b5c6a1caf0021200f5f6d0d78784d816597e993d0ccfccdec1bd04f6e93c37bfa11c49f5bbed322d5752f97855a2efab631a3a5274ed062d01e1fdee7248aed9abbc0df15e9912c3e60d0e324c6a3a78b2f02413370155d55eb19e64d8ccaf1f2053ea6ff4df2f83611ba2aea5521bec45157c49c2ac069f1a0fad2163055ba9c0ea4d067ab77bab5e5a3aa7b64b0f5ec2fade22b07f0ee22686451d3ac81f744546f326b73da968ac63231a7bd29258be3497af7e3ab549e4f0b9a3089cc89d60acfeaebeec6622da3fe768de472ba57a481c089e4006fe5c4501037ad8e9f3f33668576d85e9701cc9222a496491a38a284c6ea0071b231255680b73a4e437e20d837c5195c671ce156c8283247af93e802ebe423f56cdb3106f8395ae3637be2b7d9c7d7155fd6c3e3efe1fe18428167bcf933818c4aca15c7f3e3c8737f722a2e3a2b1bcac9c4d945991820359fd25b3e192aed1bac84e40800283bfd08d2f1bdd3f0ae8a6d619e73829c1802bd8ba811cea741a5cbed40ea067baef87a03f96f613f7930cb92a63877facee6966d14eb1bd71022555f70c08a9f9f9cf37fd46f92ced114f44f925b9fed702546bd401a576c385912ff5db283b11e590fb04ce5d30bcce9cf7babbb8670c292a316827469336b07d9860b0d1dc8fcedef0b3efabee4ed07edf5668c02b92c1a7a4c99a750117870433f3e8dde8fcb74ec28abfbc10f8b563979c516d2d6d74dab1fb014ed545e287c021e0c53252cb49c951dbe8b27cb74f42539140812da290e4711723fcb5ba6083cb360fc795a74fefb832185100b1da40376d52859bb5978dda52b6435928f9b7d1f335844105951b71446148a1121394de41c5f42893799b03ccf182732775687d3c3bb94eebe9f6e13318e3345f328b7cd940b65e77c03f54fef979f1f75a203eebee614de2e4bc6c4fbabec72b8dd826260b1c1929c8accbf8b7d96136556740e0439793beb09f12867d78bfe0adef448889bcf78a28690afb6e1d4f64258776ffe2a533c9114dd64fe9c9db428df9ba42936d1fc77ae96896fb98cebabecb17908efe26846720bff2ee5639c83d0de66002419ec4609193bbce39928ee6f1a181ea448e619b4da6182594ee928572fdc4ccf88af7bca1d7225808898759f62b63c97e77a4e7e9a16af732ccd3c617853dd4eccd802868df50d65c5fd107b6942a82d6e91b5417fff3a59e892a69c866bcb2d2eed65228a1a364e593b3e3f5aef41d4392a7daea2f06b9bdf39c57883e780d74b82c695c5533dfc2b3e5e8e68c97a00da5b1ed9b1e1421e7c415b9353dd7ffdd907e389805831e48698fa5cafa674ac0f5c74590299bde52c909e1d83cac53b7c5614ecd831527dbf63b89aaa286a420015b1d4b9bc5b81e3b877601eea262b2de770f6868d1e4c5d65aa66107bb95a0099c66a68351abda9e50f0fdec3f2328ad30c9062fc4daf6fd24360e685981cf1ffff8bb941cc2884d59de2da4abfc7c8779465888e1b99ee2e685c522839c5374e8d1ad29769cc60ff84f1d6870a33717e3e93c524fe84d9d5483e9ec6c45f9e32d004c2d5e2c028810f9c6867ca1643c26f906b0d1b1cbf00ff8a95372a9c4a1a85ed445a6c17ba400a475814a941cf7e9";

/// Default independent RPC endpoints used when the operator did not set one.
pub(crate) const DEFAULT_STATE_ROOT_RPC: &[&str] = &[
    "http://seed1.neo.org:10332",
    "https://mainnet1.neo.coz.io:443",
];

/// Decodes [`PUBLISHED_ML_DSA_PUBKEY_HEX`].
pub(crate) fn published_ml_dsa_pubkey() -> Result<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>> {
    let decoded = Hex::try_decode(PUBLISHED_ML_DSA_PUBKEY_HEX)
        .context("published NCSP ML-DSA-65 public key must be valid hex")?;
    if decoded.len() != ML_DSA_65_PUBLIC_KEY_LEN {
        bail!(
            "published NCSP ML-DSA-65 public key must be exactly {ML_DSA_65_PUBLIC_KEY_LEN} bytes (got {})",
            decoded.len()
        );
    }
    let mut out = Box::new([0u8; ML_DSA_65_PUBLIC_KEY_LEN]);
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Operator-pinned key when set, otherwise the published MainNet key.
pub(crate) fn import_verifying_pubkey() -> Result<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>> {
    if let Some(pinned) = crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()? {
        return Ok(pinned);
    }
    published_ml_dsa_pubkey()
}

/// Resolves the `ML-DSA-65` verifying key for an `NCSP v1` package import.
///
/// Honors `NEO_NCSP_ML_DSA_PUBKEY` whenever set. On production MainNet (`!is_test`),
/// falls back to the built-in published MainNet verifying key instead of silently
/// skipping detached signature verification.
pub(crate) fn resolve_v1_verifying_pubkey(
    network: u32,
    is_test: bool,
) -> Result<Option<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>>> {
    if let Some(pinned) = crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()? {
        return Ok(Some(pinned));
    }
    if !is_test && network == MAINNET_MAGIC {
        return Ok(Some(published_ml_dsa_pubkey()?));
    }
    Ok(None)
}

/// Resolves the `ML-DSA-65` verifying key for `NCSP v1` using the current build profile.
pub(crate) fn v1_verifying_pubkey(
    network: u32,
) -> Result<Option<Box<[u8; ML_DSA_65_PUBLIC_KEY_LEN]>>> {
    resolve_v1_verifying_pubkey(network, cfg!(test))
}

/// Default RPC list as owned strings.
pub(crate) fn default_state_root_rpc_endpoints() -> Vec<String> {
    DEFAULT_STATE_ROOT_RPC
        .iter()
        .map(|endpoint| (*endpoint).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_ml_dsa_pubkey_decodes_to_mldsa65_length() {
        let key = published_ml_dsa_pubkey().expect("published key");
        assert_eq!(key.len(), ML_DSA_65_PUBLIC_KEY_LEN);
        assert_eq!(
            PUBLISHED_ML_DSA_PUBKEY_HEX.len(),
            ML_DSA_65_PUBLIC_KEY_LEN * 2
        );
    }

    #[test]
    fn default_state_root_rpc_endpoints_are_https_or_http_urls() {
        let endpoints = default_state_root_rpc_endpoints();
        assert_eq!(endpoints.len(), 2);
        assert!(
            endpoints
                .iter()
                .all(|endpoint| endpoint.starts_with("http"))
        );
    }

    #[test]
    fn v1_verifying_pubkey_requires_published_key_on_production_mainnet() {
        // SAFETY: isolated to unit tests in this crate.
        unsafe {
            std::env::remove_var("NEO_NCSP_ML_DSA_PUBKEY");
        }
        let mainnet_prod = resolve_v1_verifying_pubkey(MAINNET_MAGIC, false)
            .expect("resolve mainnet prod")
            .expect("production MainNet v1 must require the published ML-DSA-65 key");
        assert_eq!(
            mainnet_prod.as_slice(),
            published_ml_dsa_pubkey().expect("published").as_slice()
        );
        assert!(
            resolve_v1_verifying_pubkey(MAINNET_MAGIC, true)
                .expect("resolve mainnet test")
                .is_none()
        );
        assert!(
            resolve_v1_verifying_pubkey(neo_primitives::constants::TESTNET_MAGIC, false)
                .expect("resolve testnet prod")
                .is_none()
        );
    }
}
