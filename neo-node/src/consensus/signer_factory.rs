use super::controller::{UnifiedConsensusSigner, WalletConsensusSigner};
use super::secure_signer::SecureSignGrpcConsensusSigner;
use super::{ensure_signer_can_validate, recovery::resolve_recovery_path};
use crate::config::DbftSettings;
use crate::keystore::signing_provider::NodeSignerRuntime;
use crate::keystore::wallet_provider::NodeWalletProvider;
use anyhow::Context;
use neo_consensus::ConsensusSigner;
use neo_keystore::signing::{DoubleSignGuard, SignPurpose};
use neo_primitives::UInt160;
use neo_system::NeoSystem;
use neo_wallets::WalletProvider;
use std::path::Path;
use std::sync::Arc;

/// Builds the single consensus signer for dBFT from the bottom up.
///
/// Priority: `[dbft.remote_signer]` SecureSign gRPC -> consensus-capable unified
/// signer runtime -> active wallet protected by the durable double-sign ledger.
pub(crate) fn build_consensus_signer(
    system: &Arc<NeoSystem>,
    settings: &DbftSettings,
    signer_runtime: Option<&Arc<NodeSignerRuntime>>,
    wallet_provider: Option<&Arc<NodeWalletProvider>>,
) -> anyhow::Result<Arc<dyn ConsensusSigner>> {
    let network = settings.network;
    let signer: Arc<dyn ConsensusSigner> = if let Some(section) =
        settings.remote_signer.as_ref().filter(|s| s.enabled)
    {
        let guard = open_watermark_guard(settings, network)?;
        Arc::new(
            SecureSignGrpcConsensusSigner::new(network, section)
                .context("failed to initialize SecureSign consensus signer bridge")?
                .with_watermark(guard),
        )
    } else if let Some(runtime) =
        signer_runtime.filter(|rt| rt.has_purpose(&SignPurpose::Consensus))
    {
        Arc::new(
            UnifiedConsensusSigner::new(network, runtime, settings.role.is_some())
                .context("failed to initialize unified consensus signer bridge")?,
        )
    } else {
        let provider = wallet_provider.context(
                "dBFT validator mode requires a wallet provider or consensus-authorized unified signer; refusing to start a node that cannot produce blocks",
            )?;
        let wallet = provider.get_wallet().context(
                "dBFT validator mode requires a loaded wallet or consensus-authorized unified signer; refusing to start a node that cannot produce blocks",
            )?;
        let guard = open_watermark_guard(settings, network)?;
        Arc::new(WalletConsensusSigner::with_watermark(
            wallet, network, guard,
        ))
    };

    let Some(role) = settings.role else {
        ensure_signer_can_validate(system, signer.as_ref()).map_err(anyhow::Error::msg)?;
        return Ok(signer);
    };
    if let Some(account) = role.account {
        anyhow::ensure!(
            signer.can_sign(&account),
            "no unlocked, authorized consensus account matches role_public_key"
        );
    } else {
        anyhow::ensure!(!role.standby, "candidate standby requires role_public_key");
        // Without a pinned identity, retain the legacy admission check.
        ensure_signer_can_validate(system, signer.as_ref()).map_err(anyhow::Error::msg)?;
    }
    // A pinned account may have been elected after our local snapshot.
    // The actor admits it only at a synchronized tip and for an elected seat.
    Ok(Arc::new(RoleSigner {
        inner: signer,
        account: role.account,
        system: Arc::downgrade(system),
    }))
}

/// Keep the identity check at the signing boundary as well as validator selection.
/// A wallet may contain other validators, or gain accounts after startup.
struct RoleSigner {
    inner: Arc<dyn ConsensusSigner>,
    account: Option<UInt160>,
    system: std::sync::Weak<NeoSystem>,
}

impl ConsensusSigner for RoleSigner {
    fn can_sign(&self, script_hash: &UInt160) -> bool {
        self.account.is_none_or(|key| key == *script_hash) && self.inner.can_sign(script_hash)
    }

    fn sign(
        &self,
        data: &[u8],
        script_hash: &UInt160,
        context: &neo_consensus::ConsensusSignContext,
    ) -> neo_consensus::ConsensusResult<Vec<u8>> {
        if !self.can_sign(script_hash) {
            return Err(neo_consensus::ConsensusError::state_error(
                "consensus account not authorized by role_public_key",
            ));
        }
        if !self
            .system
            .upgrade()
            .is_some_and(|system| super::at_signing_tip(&system, context.block_index))
        {
            return Err(neo_consensus::ConsensusError::state_error(
                "consensus round no longer follows the synchronized chain tip",
            ));
        }
        self.inner.sign(data, script_hash, context)
    }
}

fn open_watermark_guard(
    settings: &DbftSettings,
    network: u32,
) -> anyhow::Result<Arc<DoubleSignGuard>> {
    let recovery_path = resolve_recovery_path(&settings.recovery_logs);
    let base_dir = recovery_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(base_dir)
        .with_context(|| format!("create watermark dir '{}'", base_dir.display()))?;
    let path = base_dir.join(format!("consensus-watermark-{network:08x}.jsonl"));
    DoubleSignGuard::open(&path)
        .map(Arc::new)
        .map_err(|err| anyhow::anyhow!("open '{}': {err}", path.display()))
}
