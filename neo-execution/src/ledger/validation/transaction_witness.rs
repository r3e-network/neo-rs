use super::witness::load_contract_verification;
use crate::application_engine::ApplicationEngine;
use crate::helper::{Helper, MultiSigContractParameters};
use neo_cryptography::{CryptoError, Secp256r1Crypto};
use neo_primitives::{CallFlags, TriggerType, UInt160, Verifiable, VerifyResult};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::witness::Witness;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::validate_strict_script;
use std::sync::Arc;

use super::transaction_workers as workers;
pub use workers::{WitnessWorkerStatus, witness_worker_status};

/// The result of the state-independent standard-witness check (the C#
/// `Transaction.VerifyStateIndependent` quick path).
///
/// The crypto verification lives here; since v3.11.2 the fee estimate is
/// derived by the state-dependent caller from the captured contract shape via
/// `Helper::signature_contract_cost` / `Helper::multi_signature_contract_cost`,
/// which need the protocol settings and the verification index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardWitnessVerification {
    /// Witness does not match a standard signature or multi-signature template and requires VM execution.
    NonStandard,
    /// Witness verified via the single-signature fast path.
    Signature,
    /// Witness verified via the multi-signature fast path with parsed `(m, n)` parameters.
    MultiSignature(MultiSigContractParameters),
}

/// Fast-path verification for standard single-signature and multi-signature transaction witnesses.
pub fn verify_standard_witness(
    hash: &UInt160,
    witness: &Witness,
    sign_data: &[u8],
) -> Result<StandardWitnessVerification, VerifyResult> {
    evaluate_standard_witness(hash, witness, Some(sign_data), true)
}

/// Fast-path verification for standard witnesses without writing into the global
/// `VerifiedWitnessCache` (used for block headers whose hashes are unique per height
/// and would otherwise evict reusable mempool transaction witnesses).
pub fn verify_standard_witness_uncached(
    hash: &UInt160,
    witness: &Witness,
    sign_data: &[u8],
) -> Result<StandardWitnessVerification, VerifyResult> {
    evaluate_standard_witness_slices(
        hash,
        witness.invocation_script(),
        witness.verification_script(),
        Some(witness),
        Some(sign_data),
        false,
    )
}

/// Slice-based variant of [`verify_standard_witness_uncached`] that avoids
/// allocating a synthetic [`Witness`] for scriptless version-1 headers.
pub fn verify_standard_witness_slices_uncached(
    hash: &UInt160,
    invocation_script: &[u8],
    verification_script: &[u8],
    sign_data: &[u8],
) -> Result<StandardWitnessVerification, VerifyResult> {
    evaluate_standard_witness_slices(
        hash,
        invocation_script,
        verification_script,
        None,
        Some(sign_data),
        false,
    )
}

/// Classifies a witness as single-signature, multi-signature, or non-standard without
/// re-running ECDSA signature verification (for transactions whose signatures already passed
/// state-independent verification). Still enforces `witness.script_hash() == *hash` and
/// quick invocation script layout.
pub fn classify_standard_witness(
    hash: &UInt160,
    witness: &Witness,
) -> Result<StandardWitnessVerification, VerifyResult> {
    evaluate_standard_witness_slices(
        hash,
        witness.invocation_script(),
        witness.verification_script(),
        Some(witness),
        None,
        false,
    )
}

fn evaluate_standard_witness(
    hash: &UInt160,
    witness: &Witness,
    sign_data: Option<&[u8]>,
    use_witness_cache: bool,
) -> Result<StandardWitnessVerification, VerifyResult> {
    evaluate_standard_witness_slices(
        hash,
        witness.invocation_script(),
        witness.verification_script(),
        Some(witness),
        sign_data,
        use_witness_cache,
    )
}

/// Lock-free 4-slot thread-local cache mapping a canonical 33-byte compressed
/// single-signature public key to its `Hash160(PUSHDATA1 33 <pk> SYSCALL CheckSig)`
/// script hash. Because the script layout is completely fixed by `public_key`,
/// this mapping is mathematically pure and avoids recomputing `SHA-256 + RIPEMD-160`
/// on freshly deserialized transactions from repeated senders.
#[inline]
fn single_sig_script_hash_cached(
    public_key: &[u8],
    verification: &[u8],
    witness_for_hash: Option<&Witness>,
) -> UInt160 {
    use std::cell::RefCell;
    thread_local! {
        static LOCAL_SIG_HASH: RefCell<([Option<([u8; 33], UInt160)>; 4], usize)> =
            const { RefCell::new(([None, None, None, None], 0)) };
    }
    if let Ok(pk33) = <[u8; 33]>::try_from(public_key) {
        if let Some(hit) = LOCAL_SIG_HASH.with(|cell| {
            let borrow = cell.borrow();
            for (k, h) in borrow.0.iter().flatten() {
                if *k == pk33 {
                    return Some(*h);
                }
            }
            None
        }) {
            return hit;
        }
        let hash = witness_for_hash
            .map_or_else(|| UInt160::from_script(verification), Witness::script_hash);
        LOCAL_SIG_HASH.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let idx = borrow.1;
            borrow.1 = (idx + 1) & 3;
            borrow.0[idx] = Some((pk33, hash));
        });
        return hash;
    }
    witness_for_hash.map_or_else(|| UInt160::from_script(verification), Witness::script_hash)
}

fn evaluate_standard_witness_slices(
    hash: &UInt160,
    invocation: &[u8],
    verification: &[u8],
    witness_for_hash: Option<&Witness>,
    sign_data: Option<&[u8]>,
    use_witness_cache: bool,
) -> Result<StandardWitnessVerification, VerifyResult> {
    // C# v3.11.3 `Transaction.VerifyStateIndependent` checks the witness script hash
    // only for witnesses that match BOTH a standard verification template AND its
    // quick invocation layout. Every other witness, including one whose verification
    // script hashes to a different account, passes this stage and is rejected by the
    // state-dependent VM path (`verify_transaction_witness` -> hash mismatch -> false).
    // Rejecting such witnesses here would surface `Invalid` where C# reports an
    // earlier state-dependent result (`Expired`, `PolicyFail`, `InsufficientFunds`, ...).
    if let Some(public_key) = parse_single_signature_contract(verification) {
        let Some(signature) = parse_single_signature_invocation(invocation) else {
            // R04: a standard contract with a non-quick-format invocation must use the VM path.
            return Ok(StandardWitnessVerification::NonStandard);
        };
        let actual_hash = single_sig_script_hash_cached(public_key, verification, witness_for_hash);
        if actual_hash != *hash {
            return Err(VerifyResult::Invalid);
        }
        if let Some(sign_data) = sign_data {
            let cache_key = use_witness_cache.then(|| {
                neo_protocol::contract_scripts::standard_witness_cache_key(
                    sign_data,
                    hash,
                    invocation,
                    verification,
                )
            });
            if let Some(key) = cache_key.as_ref()
                && neo_protocol::contract_scripts::is_verified_witness_cached(key)
            {
                return Ok(StandardWitnessVerification::Signature);
            }
            let mut signature_bytes = [0u8; 64];
            signature_bytes.copy_from_slice(signature);
            let verified = match Secp256r1Crypto::verify(sign_data, &signature_bytes, public_key) {
                Ok(verified) => verified,
                // C# `ECDsa.VerifyData` returns false for out-of-range r/s (e.g. all-zero
                // signatures): that is a signature mismatch (`InvalidSignature`), not a
                // malformed witness. Key decoding failures still map to `Invalid`.
                Err(CryptoError::InvalidSignature { .. }) => false,
                Err(_) => return Err(VerifyResult::Invalid),
            };
            if !verified {
                return Err(VerifyResult::InvalidSignature);
            }
            if let Some(key) = cache_key {
                neo_protocol::contract_scripts::record_verified_witness(key);
            }
        }
        return Ok(StandardWitnessVerification::Signature);
    }
    let Some((parameters, cached_script_hash, uncompressed_keys)) =
        Helper::parse_multi_sig_contract_uncompressed_with_hash(verification, sign_data.is_some())
    else {
        return Ok(StandardWitnessVerification::NonStandard);
    };
    let m = parameters.m as usize;
    if !Helper::is_valid_multi_sig_invocation(invocation, m) {
        // R04: invocation formats outside the quick checker defer to full VM execution.
        return Ok(StandardWitnessVerification::NonStandard);
    }
    if cached_script_hash != *hash {
        return Err(VerifyResult::Invalid);
    }
    if let Some(sign_data) = sign_data {
        let cache_key = use_witness_cache.then(|| {
            neo_protocol::contract_scripts::standard_witness_cache_key(
                sign_data,
                hash,
                invocation,
                verification,
            )
        });
        if let Some(key) = cache_key.as_ref()
            && neo_protocol::contract_scripts::is_verified_witness_cached(key)
        {
            return Ok(StandardWitnessVerification::MultiSignature(parameters));
        }
        let total_keys = uncompressed_keys.len();
        if total_keys == 0 {
            return Err(VerifyResult::Invalid);
        }
        // Every ordered slot is checked against the same signing bytes using `ring`
        // (`verify_uncompressed`), which is ~3x faster than `p256` prehash even at 1 KiB.
        let mut sig_index = 0usize;
        let mut key_index = 0usize;
        while sig_index < m && key_index < total_keys {
            let sig_start = sig_index * 66 + 2;
            let mut signature_bytes = [0u8; 64];
            signature_bytes.copy_from_slice(&invocation[sig_start..sig_start + 64]);
            let verified = match Secp256r1Crypto::verify_uncompressed(
                sign_data,
                &signature_bytes,
                &uncompressed_keys[key_index],
            ) {
                Ok(verified) => verified,
                // Out-of-range r/s is a non-matching signature in C# (`VerifyData` -> false).
                Err(CryptoError::InvalidSignature { .. }) => false,
                Err(_) => return Err(VerifyResult::Invalid),
            };
            if verified {
                sig_index += 1;
            }
            key_index += 1;
            if m.saturating_sub(sig_index) > total_keys.saturating_sub(key_index) {
                return Err(VerifyResult::InvalidSignature);
            }
        }
        if sig_index != m {
            return Err(VerifyResult::InvalidSignature);
        }
        if let Some(key) = cache_key {
            neo_protocol::contract_scripts::record_verified_witness(key);
        }
    }
    Ok(StandardWitnessVerification::MultiSignature(parameters))
}

/// Default wall-clock budget for custom-contract witness verification on unconfirmed
/// mempool admission (never applied to committed block replay).
pub const DEFAULT_MEMPOOL_WITNESS_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(15);

/// Verifies a non-standard transaction witness using the VM and records consumed GAS in `fee`.
pub fn verify_transaction_witness(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
    witness: &Witness,
    gas: i64,
    fee: &mut i64,
) -> bool {
    verify_transaction_witness_with_deadline(
        transaction,
        settings,
        snapshot,
        hash,
        witness,
        gas,
        fee,
        None,
    )
}

/// Variant of [`verify_transaction_witness`] enforcing an optional wall-clock
/// `deadline` for unconfirmed admission paths (`None` for deterministic replay).
#[allow(clippy::too_many_arguments)]
pub fn verify_transaction_witness_with_deadline(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
    witness: &Witness,
    gas: i64,
    fee: &mut i64,
    deadline: Option<std::time::Instant>,
) -> bool {
    match check_transaction_witness(
        transaction,
        settings,
        snapshot,
        hash,
        witness,
        gas,
        deadline,
    ) {
        Ok(consumed) => {
            *fee = consumed;
            true
        }
        Err(_) => {
            *fee = 0;
            false
        }
    }
}

/// After a local admission timeout, watch only the caller's original job.
/// A nonzero strong count means its slot is still occupied. Never upgrade
/// this notification to a strong reference or use it to extend a job.
pub fn outstanding_witness_check(
    transaction: &Transaction,
    snapshot: &PersistenceDataCache,
) -> Option<std::sync::Weak<()>> {
    outstanding_witness_check_at(transaction, snapshot, None)
}

/// Restrict observation to the actual deadline assigned by this admission.
/// A duplicate submitted from the same thread must not adopt an old worker.
pub fn outstanding_witness_check_at(
    transaction: &Transaction,
    snapshot: &PersistenceDataCache,
    deadline: Option<std::time::Instant>,
) -> Option<std::sync::Weak<()>> {
    // Ordinary capacity and duplicate deferrals return before this attempt's
    // deadline. Avoid a second serialization and hash in that common case.
    if deadline.is_some_and(|until| std::time::Instant::now() < until) {
        return None;
    }
    let (store, _) = snapshot.immutable_backing_view()?;
    let bytes = transaction.try_to_bytes().ok()?;
    workers::watch_overdue((store, neo_cryptography::Crypto::sha256(&bytes)), deadline)
}

/// Preserve the local failure classification for admission and proposal policy.
/// The public boolean API above still rejects every unsuccessful verification.
pub(super) fn check_transaction_witness(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
    witness: &Witness,
    gas: i64,
    deadline: Option<std::time::Instant>,
) -> Result<i64, VerifyResult> {
    if gas < 0 {
        return Err(VerifyResult::Invalid);
    }
    // Only local, unconfirmed checks have a deadline. Never dispatch block
    // verification or move a live overlay or an observed view to another thread.
    if let Some(until) = deadline {
        if std::time::Instant::now() >= until {
            return Err(VerifyResult::LocalFailure);
        }
        if let Some(reader) = snapshot.detached_pinned_read()
            && let Some((store, _)) = reader.immutable_backing_view()
        {
            let bytes = transaction
                .try_to_bytes()
                .map_err(|_| VerifyResult::Invalid)?;
            let key = (store, neo_cryptography::Crypto::sha256(&bytes));
            let tx = transaction.clone();
            let settings = settings.clone();
            let hash = *hash;
            let witness = witness.clone();
            return workers::verify(key, until, move || {
                run_witness(&tx, &settings, &reader, &hash, &witness, gas, deadline)
            });
        }
    }
    run_witness(
        transaction,
        settings,
        snapshot,
        hash,
        witness,
        gas,
        deadline,
    )
}

fn run_witness(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    hash: &UInt160,
    witness: &Witness,
    gas: i64,
    deadline: Option<std::time::Instant>,
) -> Result<i64, VerifyResult> {
    let verification_gas = gas.min(Helper::MAX_VERIFICATION_GAS);
    if validate_strict_script(witness.invocation_script()).is_err() {
        return Err(VerifyResult::Invalid);
    }
    let container: Arc<dyn Verifiable> = Arc::new(transaction.clone());
    let snapshot_clone = Arc::new(snapshot.clone_cache());
    let Ok(mut engine) = ApplicationEngine::new(
        TriggerType::Verification,
        Some(container),
        snapshot_clone,
        None,
        settings.clone(),
        verification_gas,
        None,
        super::witness::ledger_native_services(),
    ) else {
        return Err(VerifyResult::Invalid);
    };
    engine.set_execution_deadline(deadline);
    let verification_script = witness.verification_script().to_vec();
    if verification_script.is_empty() {
        if load_contract_verification(&mut engine, snapshot, hash).is_err() {
            return Err(VerifyResult::Invalid);
        }
    } else {
        // Native verification is only valid with an empty verification script.
        if engine.is_native_contract_hash(hash) {
            return Err(VerifyResult::Invalid);
        }
        if witness.script_hash() != *hash {
            return Err(VerifyResult::Invalid);
        }
        if validate_strict_script(&verification_script).is_err() {
            return Err(VerifyResult::Invalid);
        }
        if engine
            .load_script(verification_script, CallFlags::READ_ONLY, Some(*hash))
            .is_err()
        {
            return Err(VerifyResult::Invalid);
        }
    }
    if engine
        .load_script(witness.invocation_script().to_vec(), CallFlags::NONE, None)
        .is_err()
    {
        return Err(VerifyResult::Invalid);
    }
    if engine.execute().is_err() {
        // Only a host deadline can produce this local verdict. Committed
        // blocks use no deadline and keep deterministic validation results.
        return Err(if deadline.is_some() && engine.execution_timed_out() {
            VerifyResult::LocalFailure
        } else {
            VerifyResult::Invalid
        });
    }
    if engine.result_stack().len() != 1 {
        return Err(VerifyResult::Invalid);
    }
    let Ok(result_item) = engine.result_stack().peek(0) else {
        return Err(VerifyResult::Invalid);
    };
    match result_item.as_boolean() {
        Ok(true) => Ok(engine.fee_consumed()),
        _ => Err(VerifyResult::Invalid),
    }
}

/// Extracts the 33-byte compressed public key from a standard single-signature verification script.
pub fn parse_single_signature_contract(script: &[u8]) -> Option<&[u8]> {
    if !Helper::is_signature_contract(script) {
        return None;
    }
    Some(&script[2..35])
}

/// Extracts the 64-byte signature from a single-signature invocation script.
///
/// The layout is owned by `neo-protocol`; this stays as the public ledger path.
pub fn parse_single_signature_invocation(invocation: &[u8]) -> Option<&[u8]> {
    neo_protocol::contract_scripts::parse_single_signature_invocation(invocation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::Helper;
    use neo_cryptography::{Crypto, Secp256r1Crypto};
    use neo_protocol::witness::Witness;
    use neo_vm::OpCode;

    /// Key pairs ordered the way a multi-sig redeem script lays its keys out:
    /// by X coordinate, then by the oddness tag (C# `ECPoint.CompareTo`), which
    /// is not the byte order of the compressed encodings (the tag comes first).
    fn ordered_key_pairs(count: usize) -> Vec<([u8; 32], Vec<u8>)> {
        let mut pairs: Vec<([u8; 32], Vec<u8>)> = (0..count)
            .map(|_| {
                let private_key = Secp256r1Crypto::generate_private_key();
                let public_key =
                    Secp256r1Crypto::derive_public_key(&private_key).expect("derive public key");
                (*private_key, public_key)
            })
            .collect();
        pairs.sort_by(|left, right| {
            left.1[1..]
                .cmp(&right.1[1..])
                .then_with(|| left.1[0].cmp(&right.1[0]))
        });
        pairs
    }

    /// Builds the quick-checker invocation layout: one `PUSHDATA1` push per signature.
    fn multi_sig_invocation(signatures: &[[u8; 64]]) -> Vec<u8> {
        let mut invocation = Vec::with_capacity(signatures.len() * 66);
        for signature in signatures {
            invocation.push(OpCode::PUSHDATA1.byte());
            invocation.push(64);
            invocation.extend_from_slice(signature);
        }
        invocation
    }

    fn sign_slots(
        pairs: &[([u8; 32], Vec<u8>)],
        slots: &[usize],
        digest: &[u8; 32],
    ) -> Vec<[u8; 64]> {
        slots
            .iter()
            .map(|slot| Secp256r1Crypto::sign_prehash(digest, &pairs[*slot].0).expect("sign"))
            .collect()
    }

    /// Returns the key pairs, redeem script, and account hash of a 2-of-3 contract.
    fn two_of_three() -> (Vec<([u8; 32], Vec<u8>)>, Vec<u8>, UInt160) {
        let pairs = ordered_key_pairs(3);
        let public_keys: Vec<Vec<u8>> = pairs.iter().map(|(_, key)| key.clone()).collect();
        let verification_script = Helper::multi_sig_redeem_script(2, &public_keys);
        let hash = UInt160::from_script(&verification_script);
        (pairs, verification_script, hash)
    }

    #[test]
    fn out_of_range_signature_scalars_are_invalid_signature_not_invalid_like_csharp() {
        let (_, verification_script, hash) = two_of_three();
        let sign_data = b"neo-ledger zero signature";
        let zero = Witness::new_with_scripts(
            multi_sig_invocation(&[[0u8; 64], [0u8; 64]]),
            verification_script,
        );
        assert_eq!(
            verify_standard_witness(&hash, &zero, sign_data),
            Err(VerifyResult::InvalidSignature)
        );

        let pairs = ordered_key_pairs(1);
        let single_script = Helper::signature_redeem_script(&pairs[0].1);
        let single_hash = UInt160::from_script(&single_script);
        let mut invocation = vec![OpCode::PUSHDATA1.byte(), 64];
        invocation.extend_from_slice(&[0u8; 64]);
        let single = Witness::new_with_scripts(invocation, single_script);
        assert_eq!(
            verify_standard_witness(&single_hash, &single, sign_data),
            Err(VerifyResult::InvalidSignature)
        );
    }

    #[test]
    fn mismatched_non_quick_witnesses_defer_to_state_dependent_path_like_csharp() {
        let (_, verification_script, _) = two_of_three();
        let other = UInt160::from_bytes(&[0x42; 20]).expect("account");
        let sign_data = b"neo-ledger mismatch sign data";

        // Non-standard verification script hashing to a different account.
        let custom = Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSHT.byte()]);
        assert_eq!(
            verify_standard_witness(&other, &custom, sign_data),
            Ok(StandardWitnessVerification::NonStandard)
        );

        // Standard multi-sig template with a non-quick invocation: C# skips it too.
        let non_quick =
            Witness::new_with_scripts(vec![OpCode::PUSHT.byte()], verification_script.clone());
        assert_eq!(
            verify_standard_witness(&other, &non_quick, sign_data),
            Ok(StandardWitnessVerification::NonStandard)
        );

        // Standard template + quick invocation with a mismatched hash is still rejected.
        let quick = Witness::new_with_scripts(
            multi_sig_invocation(&[[0u8; 64], [0u8; 64]]),
            verification_script,
        );
        assert_eq!(
            verify_standard_witness(&other, &quick, sign_data),
            Err(VerifyResult::Invalid)
        );
    }

    #[test]
    fn multisig_quick_path_keeps_ordered_matching_and_fee() {
        let (pairs, verification_script, hash) = two_of_three();
        let sign_data = b"neo-ledger multisig sign data";

        // Signers 0 and 2 leave the middle key unsigned: the ordered walk has to
        // consume key 1 without advancing the signature index.
        let signatures = sign_slots(&pairs, &[0, 2], &Crypto::sha256(sign_data));
        let witness = Witness::new_with_scripts(
            multi_sig_invocation(&signatures),
            verification_script.clone(),
        );

        match verify_standard_witness(&hash, &witness, sign_data) {
            Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
                assert_eq!(parameters.m, 2, "the quick path must capture m");
                assert_eq!(parameters.n, 3, "the quick path must capture n");
            }
            Ok(
                StandardWitnessVerification::NonStandard | StandardWitnessVerification::Signature,
            ) => {
                panic!("a canonical 2-of-3 witness must stay on the quick path")
            }
            Err(result) => panic!("valid 2-of-3 witness rejected: {result:?}"),
        }

        // Swapping the slots breaks the ordered walk: slot 0 is compared against
        // key 0 first and the matcher never backtracks.
        let mut reordered = signatures;
        reordered.reverse();
        let reordered_witness =
            Witness::new_with_scripts(multi_sig_invocation(&reordered), verification_script);
        assert!(matches!(
            verify_standard_witness(&hash, &reordered_witness, sign_data),
            Err(VerifyResult::InvalidSignature)
        ));
    }

    #[test]
    fn multisig_quick_path_verifies_exactly_sha256_of_the_signing_bytes() {
        let (pairs, verification_script, hash) = two_of_three();
        let sign_data = b"digest boundary";
        let witness_over = |digest: &[u8; 32]| {
            let signatures = sign_slots(&pairs, &[0, 1], digest);
            Witness::new_with_scripts(
                multi_sig_invocation(&signatures),
                verification_script.clone(),
            )
        };

        // The single SHA-256 prehash of the signing bytes is what reaches the
        // verifier, so signatures over it must succeed.
        assert!(matches!(
            verify_standard_witness(&hash, &witness_over(&Crypto::sha256(sign_data)), sign_data),
            Ok(StandardWitnessVerification::MultiSignature(_))
        ));

        // Re-hashing the digest would mean the verifier hashed twice.
        assert!(matches!(
            verify_standard_witness(
                &hash,
                &witness_over(&Crypto::sha256(&Crypto::sha256(sign_data))),
                sign_data
            ),
            Err(VerifyResult::InvalidSignature)
        ));

        // A digest of different bytes must not be accepted for this sign data.
        assert!(matches!(
            verify_standard_witness(
                &hash,
                &witness_over(&Crypto::sha256(b"different signing bytes")),
                sign_data
            ),
            Err(VerifyResult::InvalidSignature)
        ));
    }
}
