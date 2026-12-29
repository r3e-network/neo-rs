//! State-root signing is local to the designated role. The signer never
//! accepts a root or an arbitrary signable payload from RPC or the network.
use super::{Signer, TipChanged, root_is_current};
use crate::keystore::signing_provider::NEO_SIGN_DATA_ENCODING;
use anyhow::{Context, Result, ensure};
use neo_cryptography::Crypto;
use neo_execution::{Contract, LedgerContract, Role, RoleManagement};
use neo_keystore::signing::{
    FrozenSignIntent, ProtocolContext, SIGNING_SCHEMA_VERSION, SignPayload, SignPurpose,
};
use neo_primitives::Verifiable;
use neo_protocol::{
    get_sign_data_vec,
    payloads::{Witness, extensible::Extensible},
};
use neo_system::state_service::{StateRoot, commit_handlers::read_state_root_record};
use neo_vm::ScriptBuilder;
use std::collections::{BTreeMap, BTreeSet};

impl Signer {
    /// Re-read the durable root and current assignment at the signing boundary.
    /// A previous round cannot authorize work after a rotation or shutdown.
    pub(super) fn check(&self, root: &StateRoot) -> Result<()> {
        let height = self.system.current_block_index();
        ensure!(
            self.authorized() && crate::consensus::signing_tip_is_current(&self.system, height),
            TipChanged
        );
        let snap = self.system.try_read_snapshot()?;
        let cache = snap.data_cache();
        ensure!(
            LedgerContract::new().current_index(cache)? == height,
            TipChanged
        );
        let roles = RoleManagement::new();
        let keys = roles.get_designated_by_role_at(cache, Role::StateValidator, height)?;
        ensure!(
            keys.contains(&self.key) && root_is_current(cache, height, root.index, &keys)?,
            TipChanged
        );
        let persisted = read_state_root_record(&snap, root.index)
            .map_err(|e| anyhow::anyhow!(e))
            .context("invalid persisted local state root")?
            .context("state root not persisted")?;
        ensure!(
            persisted.version == root.version
                && persisted.index == root.index
                && persisted.witness.is_none()
                && persisted.root_hash == root.root_hash,
            "local state root changed"
        );
        Ok(())
    }

    pub(super) async fn sign<V: Verifiable + Sync>(
        &self,
        root: &StateRoot,
        phase: &'static str,
        value: &V,
    ) -> Result<Vec<u8>> {
        self.check(root)?;
        let network = self.system.settings().network;
        let account = self.account.to_string();
        let bytes = get_sign_data_vec(value, network)?;
        let intent = FrozenSignIntent {
            schema_version: SIGNING_SCHEMA_VERSION,
            network,
            purpose: SignPurpose::StateRoot,
            key_ref: self.client.resolve_key(&account, &SignPurpose::StateRoot)?,
            payload: SignPayload::Canonical {
                encoding: NEO_SIGN_DATA_ENCODING.to_owned(),
                bytes: bytes.clone(),
            },
            protocol_context: ProtocolContext {
                schema_version: SIGNING_SCHEMA_VERSION,
                protocol: "neo-n3-state-service".into(),
                protocol_version: "1".into(),
                fields: BTreeMap::from([
                    ("root_index".to_owned(), root.index.to_string()),
                    ("root_hash".to_owned(), root.root_hash.to_string()),
                    ("phase".to_owned(), phase.to_owned()),
                ]),
            },
            policy_version: self.client.policy_version().to_owned(),
            fee_units: 0,
            quota_units: 1,
            account: Some(account.clone()),
            targets: BTreeSet::new(),
        };
        // All retries, including after a process restart, bind to the same
        // operation and immutable intent. The durable watermark is separate.
        let operation = format!("{phase}:{network}:{}:{account}", root.index);
        let signature = tokio::time::timeout(
            self.client.request_timeout(),
            self.client.resume_or_start(&operation, intent),
        )
        .await
        .context("state signer timed out")??
        .signature;
        ensure!(
            signature.len() == 64
                && Crypto::verify_signature(&bytes, &signature, self.key.as_bytes()),
            "state signer returned an invalid signature"
        );
        Ok(signature)
    }

    pub(super) async fn witness(
        &self,
        root: &StateRoot,
        phase: &'static str,
        payload: &mut Extensible,
    ) -> Result<()> {
        let sig = self.sign(root, phase, payload).await?;
        let mut invocation = ScriptBuilder::new();
        invocation.emit_push(&sig);
        payload.witness = Witness::new_with_scripts(
            invocation.to_array(),
            Contract::create_signature_redeem_script(self.key.clone()),
        );
        Ok(())
    }
}
