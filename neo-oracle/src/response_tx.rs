//! Oracle response-transaction construction.
//!
//! Building the transaction that carries an [`OracleResponse`] to the oracle
//! native contract is oracle-domain logic, not host wiring: the quorum size,
//! the valid-until-block window, the signer/attribute/script/witness layout,
//! the verification round-trip that prices the transaction, the size-based fee
//! math and the budget downgrades all come from the reference
//! `create_response_tx`. This module owns that logic.
//!
//! The host supplies only what the oracle domain cannot know on its own:
//! snapshot queries through [`OracleSnapshot`], and the native oracle contract
//! plus verification execution through [`ResponseTxHost`]. Ledger persistence,
//! native-contract storage and the application engine stay in the host node.

use crate::error::OracleServiceError;
use crate::ports::{OracleSnapshot, ResponseTxHost};
use crate::request::OracleRequest;
use neo_cryptography::ECPoint;
use neo_execution::Contract;
use neo_execution::helper::Helper;
use neo_primitives::codec::serializable::helper::{
    get_var_size, get_var_size_bytes, get_var_size_serializable_slice,
};
use neo_primitives::consensus::required_signatures;
use neo_primitives::{OracleResponseCode, UInt160};
use neo_protocol::payloads::Transaction;
use neo_protocol::payloads::{
    OracleResponse, Signer, TransactionAttribute, Witness, get_fixed_script,
    oracle_response::MAX_RESULT_SIZE,
};
use std::collections::HashMap;

/// Serialized size of a Neo transaction header (version, nonce,
/// system fee, network fee, valid-until-block, signer count and attribute
/// count fields), matching the reference `HEADER_SIZE`.
pub const HEADER_SIZE: usize = 25;

/// Builds the raw oracle response transaction, downgrading `response` in place
/// when the result is too large or the request budget is insufficient.
///
/// # Errors
///
/// Returns [`OracleServiceError::RequestTransactionNotFound`] when the request's
/// original transaction is not in the snapshot, [`OracleServiceError::BuildFailed`]
/// when no oracles are designated, the oracle contract is missing, its `verify`
/// method is absent, or verification does not halt, and
/// [`OracleServiceError::Processing`] for host/port failures, including a
/// missing or corrupt ledger current-block pointer.
pub fn create_response_tx(
    host: &dyn ResponseTxHost,
    snapshot: &dyn OracleSnapshot,
    request: &OracleRequest,
    response: &mut OracleResponse,
    oracle_nodes: &[ECPoint],
    use_current_height: bool,
) -> Result<Transaction, OracleServiceError> {
    let block_index = snapshot
        .transaction_block_index(&request.original_tx_id)?
        .ok_or(OracleServiceError::RequestTransactionNotFound)?;

    let n = oracle_nodes.len();
    if n == 0 {
        return Err(OracleServiceError::Processing(
            "oracle nodes not designated".to_string(),
        ));
    }
    let m = required_signatures(n);
    let oracle_sign_contract = Contract::create_multi_sig_contract(m, oracle_nodes);
    let oracle_contract_hash = host.oracle_contract_hash();

    let valid_until_block = try_compute_response_vub(
        block_index,
        snapshot.current_index()?,
        snapshot.max_valid_until_block_increment(),
        use_current_height,
    )?;

    let mut tx = Transaction::new();
    tx.set_version(0);
    tx.set_nonce(response.id as u32);
    tx.set_valid_until_block(valid_until_block);
    tx.set_signers(vec![
        Signer::new(oracle_contract_hash, neo_primitives::WitnessScope::NONE),
        Signer::new(
            oracle_sign_contract.script_hash(),
            neo_primitives::WitnessScope::NONE,
        ),
    ]);
    tx.set_attributes(vec![TransactionAttribute::OracleResponse(response.clone())]);
    tx.set_script(get_fixed_script());
    tx.set_witnesses(vec![Witness::empty(), Witness::new()]);

    let witness_map: HashMap<UInt160, Witness> = vec![
        (
            oracle_sign_contract.script_hash(),
            Witness::new_with_scripts(Vec::new(), oracle_sign_contract.script.clone()),
        ),
        (oracle_contract_hash, Witness::empty()),
    ]
    .into_iter()
    .collect();

    // Neo transaction verification requires witnesses to be ordered exactly as
    // returned by GetScriptHashesForVerifying: the transaction sender (first
    // signer), the additional signers in order, then the contract hashes that
    // must verify the transaction. For an oracle response that is the oracle
    // multisig contract witness (holding the signatures) followed by the oracle
    // native contract witness (empty; verification happens inside the contract).
    let hashes = tx.signer_accounts();
    let witnesses = hashes
        .iter()
        .map(|hash| {
            witness_map
                .get(hash)
                .cloned()
                .unwrap_or_else(Witness::empty)
        })
        .collect::<Vec<_>>();
    tx.set_witnesses(witnesses);

    let oracle_contract = host
        .contract_state(snapshot, &oracle_contract_hash)?
        .ok_or_else(|| OracleServiceError::BuildFailed("oracle contract missing".to_string()))?;

    let mut abi = oracle_contract.manifest.abi.clone();
    let method = abi
        .get_method(
            neo_primitives::ContractBasicMethod::VERIFY,
            neo_primitives::ContractBasicMethod::VERIFY_P_COUNT,
        )
        .ok_or_else(|| OracleServiceError::BuildFailed("oracle verify method missing".to_string()))?
        .clone();

    let outcome = host.execute_verification(
        snapshot,
        &tx,
        &oracle_contract,
        &method,
        neo_primitives::CallFlags::NONE,
    )?;
    if outcome.state != neo_vm::VmState::HALT {
        return Err(OracleServiceError::BuildFailed(
            "oracle verify failed".to_string(),
        ));
    }
    tx.set_network_fee(outcome.fee_consumed);

    // v3.11.2 `OracleService.CreateResponseTx`: parse the multi-sig
    // parameters from the redemption script and price the contract with the
    // shape-aware cost helper at the verification index (current index + 1,
    // i.e. the snapshot ledger height).
    let (parameters, _) = Helper::parse_multi_sig_contract_full(&oracle_sign_contract.script)
        .ok_or_else(|| {
            OracleServiceError::BuildFailed("invalid oracle multisig script".to_string())
        })?;
    let multi_sig_cost = Helper::multi_signature_contract_cost(
        snapshot.protocol_settings(),
        snapshot.ledger_height()?,
        snapshot.exec_fee_factor_with_decimals()?,
        &parameters,
    );
    tx.set_network_fee(tx.network_fee().saturating_add(multi_sig_cost));

    let size_inv = 66 * m;
    // Neo v3.11.6 (`OracleService.CreateResponseTx`, PR #1201): enforce witness script bounds.
    if size_inv > neo_protocol::witness::MAX_INVOCATION_SCRIPT {
        return Err(OracleServiceError::BuildFailed(format!(
            "oracle invocation script size {size_inv} exceeds maximum {}",
            neo_protocol::witness::MAX_INVOCATION_SCRIPT
        )));
    }
    if oracle_sign_contract.script.len() > neo_protocol::witness::MAX_VERIFICATION_SCRIPT {
        return Err(OracleServiceError::BuildFailed(format!(
            "oracle verification script size {} exceeds maximum {}",
            oracle_sign_contract.script.len(),
            neo_protocol::witness::MAX_VERIFICATION_SCRIPT
        )));
    }
    let oracle_witness_size = Witness::empty().size();
    let mut size = HEADER_SIZE
        + get_var_size_serializable_slice(tx.signers())
        + get_var_size_bytes(tx.script())
        + get_var_size(hashes.len() as u64)
        + oracle_witness_size
        + get_var_size(size_inv as u64)
        + size_inv
        + get_var_size(oracle_sign_contract.script.len() as u64)
        + oracle_sign_contract.script.len();

    let fee_per_byte = snapshot.fee_per_byte();

    if response.result.len() > MAX_RESULT_SIZE {
        response.code = OracleResponseCode::ResponseTooLarge;
        response.result = Vec::new();
        tx.set_attributes(vec![TransactionAttribute::OracleResponse(response.clone())]);
    } else if tx.network_fee().saturating_add(
        ((size + get_var_size_serializable_slice(tx.attributes())) as i64)
            .saturating_mul(fee_per_byte),
    ) > request.gas_for_response
    {
        response.code = OracleResponseCode::InsufficientFunds;
        response.result = Vec::new();
        tx.set_attributes(vec![TransactionAttribute::OracleResponse(response.clone())]);
    }

    size += get_var_size_serializable_slice(tx.attributes());
    let comp3 = (size as i64).saturating_mul(fee_per_byte);
    let final_network_fee = tx.network_fee().saturating_add(comp3);
    if final_network_fee > request.gas_for_response {
        return Err(OracleServiceError::BuildFailed(format!(
            "insufficient gas for oracle response: required network fee {final_network_fee}, available {}",
            request.gas_for_response
        )));
    }
    tx.set_network_fee(final_network_fee);
    tx.set_system_fee(request.gas_for_response - final_network_fee);

    Ok(tx)
}

fn try_compute_response_vub(
    block_index: u32,
    height: u32,
    max_vub: u32,
    use_current_height: bool,
) -> Result<u32, OracleServiceError> {
    let mut valid_until_block = u64::from(block_index) + u64::from(max_vub);
    let height_u64 = u64::from(height);
    if max_vub > 0 && use_current_height && valid_until_block <= height_u64 {
        let step = u64::from(max_vub);
        let rounds = ((height_u64 - valid_until_block) / step) + 1;
        valid_until_block = valid_until_block.saturating_add(rounds.saturating_mul(step));
    }
    u32::try_from(valid_until_block).map_err(|_| {
        OracleServiceError::BuildFailed("response valid_until_block overflows u32".to_string())
    })
}

#[cfg(test)]
fn compute_response_vub(
    block_index: u32,
    height: u32,
    max_vub: u32,
    use_current_height: bool,
) -> u32 {
    try_compute_response_vub(block_index, height, max_vub, use_current_height).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::{OracleServiceError, compute_response_vub, create_response_tx};
    use crate::ports::{OracleSnapshot, ResponseTxHost, VerificationOutcome};
    use crate::request::OracleRequest;
    use neo_cryptography::ECPoint;
    use neo_execution::{
        ContractMethodDescriptor, ContractState, contract_state::NefFile,
        manifest::ContractManifest,
    };
    use neo_primitives::{CallFlags, OracleResponseCode, UInt160, UInt256};
    use neo_protocol::payloads::{OracleResponse, Transaction};
    use neo_protocol::protocol_settings::ProtocolSettings;
    use neo_vm::VmState;

    struct BudgetSnapshot {
        settings: ProtocolSettings,
    }

    impl OracleSnapshot for BudgetSnapshot {
        fn ledger_height(&self) -> Result<u32, OracleServiceError> {
            Ok(10)
        }
        fn designated_oracles(&self, _height: u32) -> Result<Vec<ECPoint>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn get_request(&self, _id: u64) -> Result<Option<OracleRequest>, OracleServiceError> {
            Ok(None)
        }
        fn get_requests(&self) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn get_requests_by_url(
            &self,
            _url: &str,
        ) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn transaction_block_index(
            &self,
            _tx_hash: &UInt256,
        ) -> Result<Option<u32>, OracleServiceError> {
            Ok(Some(5))
        }
        fn max_valid_until_block_increment(&self) -> u32 {
            100
        }
        fn protocol_settings(&self) -> &ProtocolSettings {
            &self.settings
        }
        fn exec_fee_factor_with_decimals(&self) -> Result<i64, OracleServiceError> {
            Ok(30)
        }
        fn fee_per_byte(&self) -> i64 {
            1000
        }
    }

    struct StubHost {
        oracle_hash: UInt160,
        contract: ContractState,
    }

    impl ResponseTxHost for StubHost {
        fn oracle_contract_hash(&self) -> UInt160 {
            self.oracle_hash
        }
        fn contract_state(
            &self,
            _snapshot: &dyn OracleSnapshot,
            hash: &UInt160,
        ) -> Result<Option<ContractState>, OracleServiceError> {
            Ok((*hash == self.oracle_hash).then(|| self.contract.clone()))
        }
        fn execute_verification(
            &self,
            _snapshot: &dyn OracleSnapshot,
            _tx: &Transaction,
            _contract: &ContractState,
            _method: &ContractMethodDescriptor,
            _call_flags: CallFlags,
        ) -> Result<VerificationOutcome, OracleServiceError> {
            Ok(VerificationOutcome {
                state: VmState::Halt,
                fee_consumed: 1_000,
            })
        }
    }

    #[test]
    fn compute_response_vub_advances_strictly_past_ledger_height_and_terminates_on_zero() {
        // When ledger_height == block_index + max_vub (20), backup tx must advance
        // to 30 because valid_until_block == ledger_height is already expired.
        assert_eq!(compute_response_vub(10, 20, 10, true), 30);
        // Primary tx keeps initial block_index + max_vub.
        assert_eq!(compute_response_vub(10, 20, 10, false), 20);
        // Zero max_vub terminates immediately instead of looping forever.
        assert_eq!(compute_response_vub(10, 20, 0, true), 10);
    }

    #[test]
    fn create_response_tx_rejects_negative_system_fee_when_budget_below_network_fee() {
        let settings = ProtocolSettings::mainnet();
        let oracle_nodes = vec![settings.standby_committee[0].clone()];
        let snapshot = BudgetSnapshot { settings };
        let oracle_hash = UInt160::from_bytes(&[0x11; 20]).expect("oracle hash");
        let manifest = ContractManifest::parse_bytes(
            br#"{"name":"Oracle","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"verify","parameters":[],"returntype":"Boolean","offset":0,"safe":true}],"events":[]},"permissions":[],"trusts":"*","extra":null}"#,
        )
        .expect("oracle manifest");
        let host = StubHost {
            oracle_hash,
            contract: ContractState::new(-9, oracle_hash, NefFile::default(), manifest),
        };
        let request = OracleRequest::new(
            UInt256::from([0x22; 32]),
            1, // far smaller than final_network_fee
            "https://example.com".to_string(),
            None,
            UInt160::zero(),
            "cb".to_string(),
            Vec::new(),
        );
        let mut response = OracleResponse::new(1, OracleResponseCode::Success, b"ok".to_vec());

        let err = create_response_tx(
            &host,
            &snapshot,
            &request,
            &mut response,
            &oracle_nodes,
            false,
        )
        .expect_err("must reject when final_network_fee > gas_for_response");
        assert!(matches!(err, OracleServiceError::BuildFailed(_)));
    }

    struct CorruptTipSnapshot {
        settings: ProtocolSettings,
    }

    impl OracleSnapshot for CorruptTipSnapshot {
        fn ledger_height(&self) -> Result<u32, OracleServiceError> {
            Err(OracleServiceError::Processing(
                "Ledger current-block pointer is missing from a store that already contains genesis"
                    .to_string(),
            ))
        }
        fn current_index(&self) -> Result<u32, OracleServiceError> {
            Err(OracleServiceError::Processing(
                "Ledger current-block pointer is missing from a store that already contains genesis"
                    .to_string(),
            ))
        }
        fn designated_oracles(&self, _height: u32) -> Result<Vec<ECPoint>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn get_request(&self, _id: u64) -> Result<Option<OracleRequest>, OracleServiceError> {
            Ok(None)
        }
        fn get_requests(&self) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn get_requests_by_url(
            &self,
            _url: &str,
        ) -> Result<Vec<(u64, OracleRequest)>, OracleServiceError> {
            Ok(Vec::new())
        }
        fn transaction_block_index(
            &self,
            _tx_hash: &UInt256,
        ) -> Result<Option<u32>, OracleServiceError> {
            Ok(Some(5))
        }
        fn max_valid_until_block_increment(&self) -> u32 {
            100
        }
        fn protocol_settings(&self) -> &ProtocolSettings {
            &self.settings
        }
        fn exec_fee_factor_with_decimals(&self) -> Result<i64, OracleServiceError> {
            Err(OracleServiceError::Processing(
                "Ledger current-block pointer is missing from a store that already contains genesis"
                    .to_string(),
            ))
        }
        fn fee_per_byte(&self) -> i64 {
            1000
        }
    }

    #[test]
    fn create_response_tx_refuses_corrupt_ledger_current_index() {
        let settings = ProtocolSettings::mainnet();
        let oracle_nodes = vec![settings.standby_committee[0].clone()];
        let snapshot = CorruptTipSnapshot { settings };
        let oracle_hash = UInt160::from_bytes(&[0x11; 20]).expect("oracle hash");
        let manifest = ContractManifest::parse_bytes(
            br#"{"name":"Oracle","groups":[],"features":{},"supportedstandards":[],"abi":{"methods":[{"name":"verify","parameters":[],"returntype":"Boolean","offset":0,"safe":true}],"events":[]},"permissions":[],"trusts":"*","extra":null}"#,
        )
        .expect("oracle manifest");
        let host = StubHost {
            oracle_hash,
            contract: ContractState::new(-9, oracle_hash, NefFile::default(), manifest),
        };
        let request = OracleRequest::new(
            UInt256::from([0x22; 32]),
            100_000_000,
            "https://example.com".to_string(),
            None,
            UInt160::zero(),
            "cb".to_string(),
            Vec::new(),
        );
        let mut response = OracleResponse::new(1, OracleResponseCode::Success, b"ok".to_vec());

        let err = create_response_tx(
            &host,
            &snapshot,
            &request,
            &mut response,
            &oracle_nodes,
            true,
        )
        .expect_err("corrupt current_index must refuse response tx construction");
        assert!(
            matches!(&err, OracleServiceError::Processing(message) if message.contains("current-block pointer")),
            "unexpected error: {err}"
        );
        assert_eq!(response.code, OracleResponseCode::Success);
        assert_eq!(response.result, b"ok");
    }
}
