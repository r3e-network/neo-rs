//! Catalog and package URL selection for fast sync.
//!
//! A fresh MainNet node uses the signed `NCSP v2` catalog unless the operator
//! names the NGD catalog, an NGD host, or an `.acc` package. TestNet keeps the
//! NGD catalog as its default because no TestNet `NCSP v2` catalog is published.

use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};

use crate::config::FastSyncSection;

/// Official NGD sync catalog. Serves `.acc` packages.
pub(crate) const NGD_CATALOG_URL: &str = "https://sync.ngd.network/config.json";
/// Published MainNet `NCSP v2` catalog.
pub(crate) const NCSP_MAINNET_CATALOG_URL: &str =
    "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/config.json";

const NGD_HOST: &str = "sync.ngd.network";
const NCSP_CATALOG_HOST: &str = "pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev";

/// Returns true when `url` names the NGD catalog, an NGD host, or an `.acc` package.
pub(crate) fn url_selects_ngd_package(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    let lower_path = parsed.path().to_ascii_lowercase();
    if lower_path.ends_with(".acc") || lower_path.ends_with(".acc.zip") {
        return true;
    }
    parsed.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.');
        host.eq_ignore_ascii_case(NGD_HOST)
            || host.to_ascii_lowercase().ends_with(&format!(".{NGD_HOST}"))
    })
}

/// Returns true when `url` is the published MainNet `NCSP v2` catalog.
pub(crate) fn url_is_published_ncsp_catalog(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case(NCSP_MAINNET_CATALOG_URL) {
        return true;
    }
    reqwest::Url::parse(trimmed).ok().is_some_and(|parsed| {
        parsed
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(NCSP_CATALOG_HOST))
            && parsed.path().eq_ignore_ascii_case("/config.json")
    })
}

/// Default catalog when the operator did not set `url` or `source_url`.
pub(crate) fn default_catalog_url(network: u32) -> &'static str {
    match network {
        MAINNET_MAGIC => NCSP_MAINNET_CATALOG_URL,
        TESTNET_MAGIC => NGD_CATALOG_URL,
        _ => NGD_CATALOG_URL,
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolves the catalog or package URL that fast sync will download.
pub(crate) fn effective_fast_sync_url(settings: &FastSyncSection, network: u32) -> &str {
    nonempty(settings.url.as_deref())
        .or_else(|| nonempty(settings.source_url.as_deref()))
        .unwrap_or_else(|| default_catalog_url(network))
}

/// Catalog signature policy for a fetched JSON catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogSignaturePolicy {
    /// NGD catalogs are unsigned.
    None,
    /// Custom catalogs verify a sidecar signature only when a key is pinned.
    IfPubkeyPresent,
    /// The published `NCSP v2` catalog always requires `config.json.sig`.
    Required,
}

/// Selects how strictly a catalog URL must present an `ML-DSA-65` signature.
pub(crate) fn catalog_signature_policy(url: &str) -> CatalogSignaturePolicy {
    if url_selects_ngd_package(url) {
        CatalogSignaturePolicy::None
    } else if url_is_published_ncsp_catalog(url) {
        CatalogSignaturePolicy::Required
    } else {
        CatalogSignaturePolicy::IfPubkeyPresent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FastSyncSection;

    #[test]
    fn url_selects_ngd_package_for_acc_and_ngd_hosts() {
        assert!(url_selects_ngd_package(NGD_CATALOG_URL));
        assert!(url_selects_ngd_package(
            "https://cdn.sync.ngd.network/config.json"
        ));
        assert!(url_selects_ngd_package(
            "https://sync.ngd.network/mainnet/chain.0.acc.zip"
        ));
        assert!(url_selects_ngd_package(
            "https://mirror.example.com/chain.0.acc"
        ));
        assert!(url_selects_ngd_package(
            "https://mirror.example.com/chain.0.acc?token=1"
        ));
        assert!(!url_selects_ngd_package(NCSP_MAINNET_CATALOG_URL));
        assert!(!url_selects_ngd_package(
            "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/mainnet/mainnet-15929943.ncsp"
        ));
        // Host/query/path spoofing must never match the NGD host allowlist.
        assert!(!url_selects_ngd_package(
            "https://evil.example/config.json?ref=sync.ngd.network"
        ));
        assert!(!url_selects_ngd_package(
            "https://evilsync.ngd.network/config.json"
        ));
        assert!(!url_selects_ngd_package(
            "https://evil.example/sync.ngd.network/config.json"
        ));
        assert!(!url_selects_ngd_package(
            "https://evil.example/config.json?file=chain.0.acc"
        ));
    }

    #[test]
    fn default_catalog_url_uses_ncsp_on_mainnet_and_ngd_on_testnet() {
        assert_eq!(default_catalog_url(MAINNET_MAGIC), NCSP_MAINNET_CATALOG_URL);
        assert_eq!(default_catalog_url(TESTNET_MAGIC), NGD_CATALOG_URL);
    }

    #[test]
    fn effective_fast_sync_url_honors_explicit_ngd_source() {
        let mut settings = FastSyncSection::default();
        assert_eq!(
            effective_fast_sync_url(&settings, MAINNET_MAGIC),
            NCSP_MAINNET_CATALOG_URL
        );

        settings.source_url = Some(NGD_CATALOG_URL.to_string());
        assert_eq!(
            effective_fast_sync_url(&settings, MAINNET_MAGIC),
            NGD_CATALOG_URL
        );

        settings.source_url = None;
        settings.url = Some("https://sync.ngd.network/mainnet/chain.0.acc.zip".to_string());
        assert_eq!(
            effective_fast_sync_url(&settings, MAINNET_MAGIC),
            "https://sync.ngd.network/mainnet/chain.0.acc.zip"
        );
    }

    #[test]
    fn catalog_signature_policy_requires_sig_only_for_published_ncsp() {
        assert_eq!(
            catalog_signature_policy(NGD_CATALOG_URL),
            CatalogSignaturePolicy::None
        );
        assert_eq!(
            catalog_signature_policy(NCSP_MAINNET_CATALOG_URL),
            CatalogSignaturePolicy::Required
        );
        assert_eq!(
            catalog_signature_policy("https://mirror.example.com/config.json"),
            CatalogSignaturePolicy::IfPubkeyPresent
        );
    }
}
