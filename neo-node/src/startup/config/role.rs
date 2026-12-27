//! Check the requested services before opening any database or listener.

use crate::config::{NodeConfig, NodeRole, SignerProviderSection};
use anyhow::{Context, Result, bail, ensure};
use neo_keystore::signing::{SecurityLevel, SignPurpose};
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_protocol::ProtocolSettings;

#[cfg(test)]
mod tests;

pub(super) fn validate_role(
    config: &NodeConfig,
    settings: &ProtocolSettings,
    has_cli_wallet: bool,
) -> Result<()> {
    use NodeRole::*;

    let key = config.role_key()?;
    ensure!(
        key.is_none()
            || matches!(
                config.role,
                Some(Candidate | Consensus | Council | Oracle | StateValidator)
            ),
        "role_public_key is only valid for candidate, consensus, council, oracle or state-validator"
    );
    let wallet = has_cli_wallet
        || (config.unlock_wallet.is_active
            && config
                .unlock_wallet
                .path
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()));
    let signer = config.signer_service.as_ref().filter(|s| s.enabled);
    if let Some(service) = signer {
        // Even an unnamed node initializes every enabled provider at boot.
        crate::keystore::signing_provider::validate_service_config(service)?;
        ensure!(
            wallet || !crate::keystore::signing_provider::signer_requires_wallet(service),
            "local signer service requires an attached wallet"
        );
    }
    // Resolve explicitly configured dBFT through the same path used at boot.
    // An unnamed or general-purpose profile cannot use role-only sync gates.
    // Leave legacy plugin discovery to its existing startup path.
    if config.dbft.is_some() {
        config.dbft_settings(settings)?;
    }
    let Some(role) = config.role else {
        return Ok(());
    };
    if !matches!(settings.network, MAINNET_MAGIC | TESTNET_MAGIC) {
        ensure!(
            config.network.private_committee.is_some()
                || (role == Dev && settings.seed_list.is_empty()),
            "private role {role} requires [network] standby_committee and private network settings"
        );
    }
    let dbft = config.dbft.as_ref().filter(|s| s.enabled);
    let oracle = config.oracle_service.as_ref().filter(|s| s.enabled);
    let state = config.state_service.as_ref().filter(|s| s.enabled);
    let verify = state.is_some_and(|s| s.auto_verify == Some(true));
    if matches!(role, Rpc | Exchange) {
        ensure!(
            config.rpc.enabled,
            "role {role} requires [rpc] enabled = true"
        );
        ensure!(
            !wallet
                && !config.unlock_wallet.is_active
                && signer.is_none()
                && dbft.is_none()
                && oracle.is_none()
                && !verify,
            "role {role} requires a zero-wallet node without signing services"
        );
    }
    if matches!(role, Exchange | Archive) {
        ensure!(
            state.is_some() && config.application_logs.as_ref().is_some_and(|s| s.enabled),
            "{role} requires state_service and application_logs"
        );
        let tracker = config
            .tokens_tracker
            .as_ref()
            .filter(|s| s.enabled)
            .with_context(|| format!("{role} requires tokens_tracker"))?;
        // Resolve only the explicitly enabled section above, never a
        // fallback plugin file. Match the actual runtime's standard gates.
        let runtime = config
            .tokens_tracker_settings(settings)?
            .context("enabled TokensTracker has no runtime settings")?;
        ensure!(
            runtime.enabled_nep17(),
            "{role} requires the NEP-17 token tracker"
        );
        if role == Archive {
            ensure!(
                state.is_some_and(|s| s.full_state == Some(true)),
                "archive requires [state_service] enabled = true and full_state = true"
            );
            ensure!(
                runtime.enabled_nep11(),
                "archive requires the NEP-11 token tracker"
            );
            ensure!(
                tracker.track_history == Some(true),
                "archive requires [tokens_tracker] track_history = true"
            );
        }
    }
    if role == Exchange {
        ensure!(
            !config
                .rpc
                .disabled_methods
                .iter()
                .any(|m| m.eq_ignore_ascii_case("sendrawtransaction")),
            "exchange requires sendrawtransaction to relay externally signed withdrawals"
        );
    }
    if role == Consensus {
        ensure!(dbft.is_some(), "consensus requires [dbft] enabled = true");
        // Named validators cannot be activated later through startconsensus.
        ensure!(
            dbft.is_some_and(|s| s.auto_start == Some(true)),
            "consensus requires [dbft] auto_start = true"
        );
    }
    if role == Candidate && dbft.is_none() {
        ensure!(
            !wallet && signer.is_none(),
            "candidate observation needs only a public key. To sign when elected, explicitly enable [dbft] and auto_start"
        );
    }
    if role == Council {
        ensure!(
            config.unlock_wallet.password.is_none(),
            "council wallets stay locked at startup. Remove unlock_wallet.password"
        );
        ensure!(
            !config.unlock_wallet.is_active || wallet,
            "council requires unlock_wallet.path when a wallet is attached"
        );
        if let Some(service) = signer {
            crate::keystore::signing_provider::validate_council_signer(service)?;
            config.role_signers(SignPurpose::Transaction)?;
        }
    }
    if matches!(
        role,
        Candidate | Consensus | Council | Oracle | StateValidator
    ) {
        ensure!(
            role == Oracle || oracle.is_none(),
            "role {role} cannot also run oracle_service"
        );
        ensure!(
            role == StateValidator || !verify,
            "role {role} cannot also run state root signing"
        );
        ensure!(
            matches!(role, Candidate | Consensus) || dbft.is_none(),
            "role {role} cannot also run dBFT"
        );
    }
    if matches!(role, Candidate | Consensus)
        && let Some(section) = dbft
    {
        if role == Candidate {
            ensure!(
                key.is_some() && section.auto_start == Some(true),
                "candidate standby requires role_public_key and [dbft] auto_start = true"
            );
        }
        ensure!(
            section.network.is_none_or(|n| n == settings.network),
            "dBFT network mismatch"
        );
        ensure!(
            section.ignore_recovery_logs != Some(true)
                && section
                    .recovery_logs
                    .as_deref()
                    .is_none_or(|s| !s.trim().is_empty()),
            "dBFT requires durable recovery logs"
        );
        if let Some(remote) = section.remote_signer.as_ref().filter(|r| r.enabled) {
            ensure!(
                !remote.endpoint.trim().is_empty(),
                "dbft.remote_signer.endpoint cannot be empty"
            );
            let point = crate::consensus::remote_signer_key(remote)?;
            ensure!(
                key.as_ref().is_none_or(|k| *k == point),
                "dbft.remote_signer.public_key must match role_public_key"
            );
        } else {
            let signers = config.role_signers(SignPurpose::Consensus)?;
            ensure!(
                wallet || !signers.is_empty(),
                "role {role} requires --wallet, [dbft.remote_signer] or a consensus-authorized signer_service"
            );
            // A configured unified signer takes precedence over the wallet.
            if !signers.is_empty() {
                // Without a pinned account the validator election can select
                // any of these bindings, including a non-default provider.
                let mut selected = signers
                    .into_iter()
                    .filter(|(point, _)| key.as_ref().is_none_or(|k| k == point))
                    .peekable();
                ensure!(
                    selected.peek().is_some(),
                    "consensus signer does not match role_public_key"
                );
                for (_, provider) in selected {
                    validate_direct_provider(role, provider, wallet)?;
                }
            }
        }
    }
    if role == Oracle {
        ensure!(
            config.rpc.enabled,
            "oracle requires RPC for response coordination"
        );
        ensure!(
            !config
                .rpc
                .disabled_methods
                .iter()
                .any(|method| method.eq_ignore_ascii_case("submitoracleresponse")),
            "oracle requires submitoracleresponse to receive peer signatures"
        );
        let oracle = config
            .oracle_service_settings(settings)?
            .context("oracle requires [oracle_service] enabled = true")?;
        ensure!(
            oracle.network == settings.network,
            "oracle_service network mismatch"
        );
        ensure!(
            oracle.auto_start,
            "oracle requires [oracle_service] auto_start = true"
        );
        ensure!(
            wallet
                && config
                    .role_signers(SignPurpose::OracleResponse)?
                    .iter()
                    .any(|(k, _)| Some(k) == key.as_ref()),
            "oracle requires a wallet and [signer_service] authorized for OracleResponse"
        );
    }
    if role == StateValidator {
        ensure!(
            verify && wallet,
            "state-validator requires state_service.auto_verify, a wallet and [signer_service] authorized for StateRoot"
        );
        let minimum = crate::state_validator::minimum_sync_peers(settings.network);
        ensure!(
            config.p2p.max_connections.is_none_or(|max| max >= minimum),
            "state-validator requires p2p.max_connections >= {minimum} for synchronization on this network"
        );
        // The runtime routes by account and purpose, even when a different
        // provider is the service default.
        let (_, provider) = config
            .role_signers(SignPurpose::StateRoot)?
            .into_iter()
            .find(|(point, _)| Some(point) == key.as_ref())
            .context("state-validator requires a StateRoot signer for the selected account")?;
        validate_direct_provider(role, provider, wallet)?;
    }
    Ok(())
}

fn validate_direct_provider(
    role: NodeRole,
    provider: &SignerProviderSection,
    wallet: bool,
) -> Result<()> {
    use crate::config::SignerProviderKind::*;
    let level = match provider.kind {
        Nep6 => SecurityLevel::Software,
        Hsm => {
            ensure!(
                cfg!(feature = "hsm"),
                "{role} HSM signing requires the hsm feature"
            );
            SecurityLevel::Hsm
        }
        Tpm2Cng => {
            ensure!(
                cfg!(all(windows, feature = "windows-tpm")),
                "{role} TPM2 CNG signing requires Windows and the windows-tpm feature"
            );
            SecurityLevel::Hsm
        }
        HostSealedTee | HardwareTee => {
            ensure!(
                cfg!(feature = "tee"),
                "{role} TEE signing requires the tee feature"
            );
            if provider.kind == HardwareTee {
                SecurityLevel::HardwareTee
            } else {
                SecurityLevel::HostSealed
            }
        }
        // Remote and TSS services require a canonical slot payload for
        // Consensus and StateRoot. Both N3 adapters sign wire data directly.
        Remote | RemoteTee | RemoteTss => bail!(
            "role {role} needs direct {} signing but provider '{}' requires a remote slot payload",
            crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING,
            provider.id
        ),
    };
    ensure!(
        wallet || provider.kind == Tpm2Cng,
        "role {role} signer provider '{}' requires an attached wallet",
        provider.id
    );
    ensure!(
        provider.security_level == Some(level),
        "role {role} provider '{}' requires security_level {level:?}",
        provider.id
    );
    Ok(())
}
