//! Optional interactive transfer or committee signing. The wallet stays locked between
//! approvals. A signing profile must bind every enabled key to this wallet.
use super::{NeoSystem, NodeConfig, NodeSignerRuntime, NodeWalletProvider};
use crate::config::{SignerProviderKind, parse_public_key};
use anyhow::{Context, ensure};
use neo_keystore::signing::SignPurpose;
use neo_wallets::{Contract, Nep6Wallet, Wallet};
use std::{path::Path, sync::Arc};

pub(super) fn validate_signing_profile(
    config: &NodeConfig,
    wallet_override: Option<&Path>,
) -> anyhow::Result<()> {
    ensure!(
        config.unlock_wallet.password.is_none(),
        "keep the signing wallet password outside the node profile"
    );
    let service = config
        .signer_service
        .as_ref()
        .filter(|s| s.enabled)
        .context("--admin-signing requires an enabled signer_service")?;
    crate::keystore::signing_provider::validate_service_config(service)?;
    ensure!(
        service.max_fee_units > 0,
        "--admin-signing requires a positive combined fee limit in datoshi"
    );
    let mut providers = service.providers.iter().filter(|p| p.enabled);
    let provider = providers.next().context("manual signer unavailable")?;
    ensure!(
        providers.next().is_none()
            && provider.default
            && provider.kind == SignerProviderKind::Nep6
            && provider.purposes == [SignPurpose::Transaction]
            && provider
                .keys
                .iter()
                .all(|k| k.purposes == [SignPurpose::Transaction]),
        "--admin-signing requires a single transaction-only NEP-6 signer_service provider"
    );
    if config.role == Some(crate::config::NodeRole::Council) {
        let member = config
            .role_key()?
            .context("Council signing requires --role-public-key")?;
        ensure!(
            provider.keys.len() == 1
                && parse_public_key(&provider.keys[0].public_key_hex, "Council signer key")?
                    == member,
            "Council signing requires exactly one transaction key matching the role public key"
        );
    }
    let settings = config.protocol_settings();
    ensure!(
        config.dbft_settings(&settings)?.is_none()
            && config.oracle_service_settings(&settings)?.is_none()
            && !config
                .state_service
                .as_ref()
                .is_some_and(|s| s.enabled && s.auto_verify == Some(true)),
        "use a dedicated wallet for web signing, separate from automatic validator or oracle duties"
    );
    let path = wallet_override
        .or_else(|| {
            config
                .unlock_wallet
                .path
                .as_deref()
                .filter(|_| config.unlock_wallet.is_active)
                .map(Path::new)
        })
        .and_then(Path::to_str)
        .context("configure a dedicated NEP-6 wallet for web signing")?;
    let wallet = Nep6Wallet::open_locked(path, settings.into())
        .map_err(|_| anyhow::anyhow!("cannot read the configured NEP-6 wallet"))?;
    for key in &provider.keys {
        let public = parse_public_key(&key.public_key_hex, "transaction signer key")?;
        let contract = Contract::create_signature_contract(public);
        let address = contract.script_hash();
        // Transfer approval resolves the sender by its exact display string.
        ensure!(
            key.account == address.to_string(),
            "the transaction signer account must be the public key's lowercase script hash with the 0x prefix"
        );
        ensure!(
            wallet.get_account(&address).is_some_and(
                |a| a.has_key() && a.contract().is_some_and(|c| c.script == contract.script)
            ),
            "transaction signer account and public key must match a key in the selected wallet"
        );
        // The preflight session is deliberately locked. A persistent file
        // lock would also keep this account unavailable during approval.
        ensure!(
            wallet.is_account_locked_in_file(&address) == Some(false),
            "the transaction signer account is locked in the selected NEP-6 wallet"
        );
    }
    Ok(())
}

/// Revoke wallet and outstanding account handles on every return path.
struct TemporaryUnlock<'a>(&'a dyn neo_wallets::Wallet);

impl<'a> TemporaryUnlock<'a> {
    fn acquire(wallet: &'a dyn neo_wallets::Wallet, password: &str) -> Result<Self, String> {
        let guard = Self(wallet);
        if !wallet.unlock(password).unwrap_or(false) {
            return Err("wallet unlock failed".into());
        }
        Ok(guard)
    }
}

impl Drop for TemporaryUnlock<'_> {
    fn drop(&mut self) {
        self.0.lock();
    }
}

pub(super) fn manual_signer(
    system: Arc<NeoSystem>,
    provider: Option<Arc<NodeWalletProvider>>,
    signer: Option<&NodeSignerRuntime>,
    max_fees: u64,
    council: Option<super::council::CouncilBridge>,
) -> neo_rpc_server::admin::AdminSigning {
    use neo_rpc_server::admin::SigningStage;
    use neo_wallets::WalletProvider;
    let runtime = signer.map(NodeSignerRuntime::transaction_runtime);
    let exclusive = parking_lot::Mutex::new(());
    Arc::new(move |stage, value, password| {
        let _operation = exclusive
            .try_lock()
            .ok_or("another signing operation is in progress")?;
        let wallet = provider
            .as_ref()
            .and_then(|p| p.get_wallet())
            .ok_or("no active transaction wallet")?;
        let runtime = runtime.as_ref().ok_or("transaction signer unavailable")?;
        if council.is_some()
            && !crate::consensus::signing_tip_is_current(&system, system.current_block_index())
        {
            return Err("wait for the local ledger to catch up before reviewing or signing Council transactions".into());
        }
        let _unlock = match stage {
            SigningStage::Approve { .. } => Some(TemporaryUnlock::acquire(
                wallet.as_ref(),
                password.ok_or("wallet password required")?,
            )?),
            SigningStage::Preview => None,
        };
        if let Some(council) = &council {
            let key = council
                .key
                .as_ref()
                .ok_or("Council member public key unavailable")?;
            let mut report = neo_rpc_server::RpcServerWallet::admin_council(
                &system,
                wallet.as_ref(),
                runtime,
                stage,
                value,
                key,
                max_fees,
                council.vm_limit,
            )?;
            drop(_unlock);
            if matches!(stage, SigningStage::Approve { .. }) {
                council.offer(&mut report);
            }
            return Ok(report);
        }
        neo_rpc_server::RpcServerWallet::admin_transfer(
            &system,
            wallet.as_ref(),
            runtime,
            stage,
            value,
            max_fees,
        )
    })
}
