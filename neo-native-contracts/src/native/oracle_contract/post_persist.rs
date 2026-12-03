//! Oracle post-persist cleanup and node rewards.
//!
//! Migrated from `neo-core/src/smart_contract/native/oracle_contract/post_persist.rs`.
//! Import adaptation: `crate::UInt160` → `neo_primitives::UInt160`;
//! `crate::cryptography::*` → `neo_cryptography::*`; `crate::error::*` →
//! `neo_smart_contract::error::*`; `crate::network::p2p::payloads::*` →
//! `neo_protocol::payloads::*`; `crate::smart_contract::application_engine::*` →
//! `neo_smart_contract::application_engine::*`; `crate::smart_contract::contract::*`
//! → `neo_smart_contract::contract::*`; `crate::smart_contract::native::*` →
//! `crate::native::*`.

use super::OracleContract;
use crate::native::{GasToken, Role, RoleManagement};
use neo_cryptography::Crypto;
use neo_primitives::UInt160;
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::error::{CoreError as Error, CoreResult as Result};
use num_bigint::{BigInt, Sign};

impl OracleContract {
    pub(super) fn cleanup_persisted_responses(
        &self,
        engine: &mut ApplicationEngine,
    ) -> Result<Vec<u64>> {
        let Some(block) = engine.persisting_block() else {
            return Ok(Vec::new());
        };

        // Collect the completed response ids while the block is still borrowed.
        // An empty block, or one whose transactions carry no OracleResponse
        // attribute, has nothing to clean up, so the snapshot handle is never
        // taken and no storage read is issued. Ordering is unchanged: the ids are
        // visited in the same transaction-then-attribute order as before, and the
        // read/delete sequence per id stays sequential.
        let response_ids: Vec<u64> = block
            .transactions
            .iter()
            .flat_map(|transaction| transaction.attributes().iter())
            .filter_map(|attribute| match attribute {
                TransactionAttribute::OracleResponse(response) => Some(response.id),
                _ => None,
            })
            .collect();
        if response_ids.is_empty() {
            return Ok(Vec::new());
        }

        let snapshot_arc = engine.snapshot_cache();
        let snapshot = snapshot_arc.as_ref();
        let mut completed_response_ids = Vec::new();

        for response_id in response_ids {
            if let Some(request) = self.read_request(snapshot, response_id)? {
                let url_hash = self.compute_url_hash(&request.url);
                self.delete_request(snapshot, response_id);
                self.remove_request_id(snapshot, &url_hash, response_id)?;
                completed_response_ids.push(response_id);
            }
        }

        Ok(completed_response_ids)
    }

    pub(super) fn reward_oracle_nodes(
        &self,
        engine: &mut ApplicationEngine,
        response_ids: &[u64],
    ) -> Result<()> {
        if response_ids.is_empty() {
            return Ok(());
        }

        // Only the block index is needed; keep the borrow read-only instead of
        // cloning the whole block.
        let Some(block_index) = engine.persisting_block().map(|block| block.header.index()) else {
            return Ok(());
        };

        let snapshot = engine.snapshot_cache();
        let snapshot_ref = snapshot.as_ref();
        let price = self.get_price_value(snapshot_ref);
        if price.sign() != Sign::Plus {
            return Ok(());
        }

        let recipients = self.resolve_oracle_accounts(engine, block_index);
        if recipients.is_empty() {
            return Ok(());
        }

        let recipient_count = u64::try_from(recipients.len())
            .map_err(|_| Error::invalid_operation("Too many oracle recipients"))?;
        // Match Neo's `PostPersist`: rewards are accumulated per designated
        // oracle node and minted while walking the designated node array in
        // order, so the emitted Transfer notifications are deterministic.
        // Accumulating through a `HashMap` would mint in randomized iteration
        // order instead.
        let mut rewards: Vec<(UInt160, BigInt)> = recipients
            .iter()
            .map(|account| (*account, BigInt::from(0)))
            .collect();
        for response_id in response_ids {
            let index = usize::try_from(*response_id % recipient_count)
                .map_err(|_| Error::invalid_operation("Oracle recipient index overflow"))?;
            let Some((_, reward)) = rewards.get_mut(index) else {
                return Err(Error::invalid_operation(
                    "Oracle recipient index out of range",
                ));
            };
            // C# accumulates rewards with BigInteger; BigInt keeps large totals
            // exact instead of wrapping the way unchecked i64 addition would.
            *reward += &price;
        }

        let gas = GasToken::new();
        for (account, amount) in rewards {
            if amount.sign() != Sign::Plus {
                continue;
            }
            gas.mint(engine, &account, &amount, false)?;
        }

        Ok(())
    }

    fn resolve_oracle_accounts(&self, engine: &mut ApplicationEngine, index: u32) -> Vec<UInt160> {
        // Use the typed RoleManagement API directly. The previous implementation
        // round-tripped through `call_native_contract` and parsed raw bytes, but
        // `getDesignatedByRole` returns a BinarySerializer-encoded `Array<ByteString(33)>`
        // (see `RoleManagement::serialize_public_keys`), not concatenated 33-byte points.
        // Misparsing left only the first key decodable, funneling all rewards to
        // recipients[0] and breaking the response_id % count distribution at block 754,772.
        let role_mgmt = RoleManagement::new();
        let snapshot_arc = engine.snapshot_cache();
        let snapshot = snapshot_arc.as_ref();
        match role_mgmt.get_designated_by_role_at(snapshot, Role::Oracle, index) {
            Ok(public_keys) => public_keys
                .into_iter()
                .filter_map(|pk| {
                    let script = Contract::create_signature_redeem_script(pk);
                    UInt160::from_bytes(&Crypto::hash160(&script)).ok()
                })
                .collect(),
            Err(err) => {
                tracing::debug!("failed to fetch designated oracle nodes: {err}");
                Vec::new()
            }
        }
    }
}
