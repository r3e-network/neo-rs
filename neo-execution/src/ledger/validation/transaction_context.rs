use crate::{GasToken, NativeContract, Notary};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{OracleResponse, Transaction, TransactionAttribute};
use neo_storage::persistence::PersistenceDataCache;
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use rustc_hash::FxHashMap;
use std::sync::{Arc, LazyLock};

static NOTARY_HASH: LazyLock<UInt160> = LazyLock::new(|| Notary::new().hash());

type Payer = (UInt160, Option<UInt160>);
type BalanceProvider = Arc<dyn Fn(&PersistenceDataCache, &UInt160) -> BigInt + Send + Sync>;

/// Tracks per-sender pending fees and oracle responses across a set of transactions.
pub struct TransactionVerificationContext {
    sender_fee: FxHashMap<Payer, BigInt>,
    oracle_responses: FxHashMap<u64, UInt256>,
    balance_provider: BalanceProvider,
}

impl std::fmt::Debug for TransactionVerificationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionVerificationContext")
            .field("sender_fee", &self.sender_fee)
            .field("oracle_responses", &self.oracle_responses)
            .finish_non_exhaustive()
    }
}

impl TransactionVerificationContext {
    /// Creates an empty verification context backed by the native `GasToken` balance provider.
    pub fn new() -> Self {
        Self::with_balance_provider(default_balance_provider())
    }

    /// Creates an empty verification context using a custom `provider` for account balances.
    pub fn with_balance_provider<F>(provider: F) -> Self
    where
        F: Fn(&PersistenceDataCache, &UInt160) -> BigInt + Send + Sync + 'static,
    {
        let balance_provider: BalanceProvider = Arc::new(provider);
        Self {
            sender_fee: FxHashMap::default(),
            oracle_responses: FxHashMap::default(),
            balance_provider,
        }
    }

    /// Returns the accumulated pending fees for `sender`, if any non-notary transactions are tracked.
    pub fn total_fee_for_sender(&self, sender: &UInt160) -> Option<&BigInt> {
        self.sender_fee.get(&(*sender, None))
    }

    /// Copies just the pending fees and oracle reservation consulted when
    /// checking `tx`, so a read-only check can run outside the pool lock.
    #[must_use]
    pub fn snapshot_for_transaction(&self, tx: &Transaction) -> Self {
        let mut context = Self {
            sender_fee: FxHashMap::default(),
            oracle_responses: FxHashMap::default(),
            balance_provider: Arc::clone(&self.balance_provider),
        };
        if let Some(payer) = Self::payer(tx)
            && let Some(fee) = self.sender_fee.get(&payer)
        {
            context.sender_fee.insert(payer, fee.clone());
        }
        if let Some(oracle) = Self::oracle_response(tx)
            && let Some(hash) = self.oracle_responses.get(&oracle.id)
        {
            context.oracle_responses.insert(oracle.id, *hash);
        }
        context
    }

    /// Resolves the fee-paying account key `(primary, optional_notary_payer)` for `tx`.
    pub fn payer(tx: &Transaction) -> Option<(UInt160, Option<UInt160>)> {
        let primary = tx.sender()?;
        if primary == *NOTARY_HASH && tx.signers().len() >= 2 {
            Some((primary, Some(tx.signers()[1].account)))
        } else {
            Some((primary, None))
        }
    }

    /// Records `tx`'s fee and oracle response ID into this context.
    pub fn add_transaction(&mut self, tx: &Transaction) {
        let Some(payer) = Self::payer(tx) else {
            return;
        };
        let fee_i128 = i128::from(tx.system_fee()) + i128::from(tx.network_fee());
        if let Some(existing) = self.sender_fee.get_mut(&payer) {
            *existing += fee_i128;
        } else {
            self.sender_fee.insert(payer, BigInt::from(fee_i128));
        }
        if let Some(oracle) = Self::oracle_response(tx) {
            self.oracle_responses.insert(oracle.id, tx.hash());
        }
    }

    /// Removes `tx`'s fee and oracle response ID from this context.
    pub fn remove_transaction(&mut self, tx: &Transaction) {
        let Some(payer) = Self::payer(tx) else {
            return;
        };
        let fee_i128 = i128::from(tx.system_fee()) + i128::from(tx.network_fee());
        if let Some(existing) = self.sender_fee.get_mut(&payer) {
            *existing -= fee_i128;
            if existing.is_zero() {
                self.sender_fee.remove(&payer);
            }
        }
        if let Some(oracle) = Self::oracle_response(tx)
            && let Some(recorded_hash) = self.oracle_responses.get(&oracle.id)
            && *recorded_hash == tx.hash()
        {
            self.oracle_responses.remove(&oracle.id);
        }
    }

    /// Checks whether `tx` has sufficient remaining balance and does not duplicate an oracle response.
    pub fn check_transaction<'a, I>(
        &self,
        tx: &Transaction,
        conflicting_txs: I,
        snapshot: &PersistenceDataCache,
    ) -> bool
    where
        I: IntoIterator<Item = &'a Transaction>,
    {
        self.check_transaction_inner(tx, conflicting_txs, snapshot, None)
    }

    /// Variant of [`Self::check_transaction`] reusing an immutable-snapshot payer balance cache.
    pub(crate) fn check_transaction_with_balance_cache<'a, I>(
        &self,
        tx: &Transaction,
        conflicting_txs: I,
        snapshot: &PersistenceDataCache,
        balance_cache: &mut FxHashMap<Payer, BigInt>,
    ) -> bool
    where
        I: IntoIterator<Item = &'a Transaction>,
    {
        self.check_transaction_inner(tx, conflicting_txs, snapshot, Some(balance_cache))
    }

    fn check_transaction_inner<'a, I>(
        &self,
        tx: &Transaction,
        conflicting_txs: I,
        snapshot: &PersistenceDataCache,
        balance_cache: Option<&mut FxHashMap<Payer, BigInt>>,
    ) -> bool
    where
        I: IntoIterator<Item = &'a Transaction>,
    {
        let Some(payer) = Self::payer(tx) else {
            return true;
        };
        let tx_fee_i128 = i128::from(tx.system_fee()) + i128::from(tx.network_fee());
        let mut expected_i128 = Some(tx_fee_i128);
        if let Some(existing) = self.sender_fee.get(&payer) {
            expected_i128 = expected_i128
                .and_then(|acc| existing.to_i128().and_then(|val| acc.checked_add(val)));
        }
        let mut conflicts_fallback: Option<BigInt> = None;
        for conflict in conflicting_txs {
            if Self::payer(conflict) == Some(payer) {
                let conflict_fee =
                    i128::from(conflict.system_fee()) + i128::from(conflict.network_fee());
                if let Some(acc) = expected_i128.and_then(|v| v.checked_sub(conflict_fee)) {
                    expected_i128 = Some(acc);
                } else {
                    let mut big = conflicts_fallback.take().unwrap_or_else(|| {
                        if let Some(prev) = expected_i128 {
                            BigInt::from(prev)
                        } else {
                            let mut base = Self::fee_amount(tx);
                            if let Some(existing) = self.sender_fee.get(&payer) {
                                base += existing;
                            }
                            base
                        }
                    });
                    big -= BigInt::from(conflict_fee);
                    expected_i128 = None;
                    conflicts_fallback = Some(big);
                }
            }
        }
        let compare_balance = |balance: &BigInt| -> bool {
            if let (Some(expected), Some(bal_i128)) = (expected_i128, balance.to_i128()) {
                return bal_i128 >= expected;
            }
            if let Some(expected_big) = &conflicts_fallback {
                return balance >= expected_big;
            }
            if let Some(expected) = expected_i128 {
                return *balance >= BigInt::from(expected);
            }
            let mut expected_big = Self::fee_amount(tx);
            if let Some(existing) = self.sender_fee.get(&payer) {
                expected_big += existing;
            }
            *balance >= expected_big
        };
        let sufficient = match balance_cache {
            Some(cache) => {
                if let Some(balance) = cache.get(&payer) {
                    compare_balance(balance)
                } else {
                    let balance = match payer.1 {
                        Some(secondary) => Notary::new().balance_of(snapshot, &secondary),
                        None => self.balance(snapshot, &payer.0),
                    };
                    let ok = compare_balance(&balance);
                    if cache.len() < super::transaction::MAX_SNAPSHOT_VALIDATION_CACHE_ENTRIES {
                        cache.insert(payer, balance);
                    }
                    ok
                }
            }
            None => {
                let balance = match payer.1 {
                    Some(secondary) => Notary::new().balance_of(snapshot, &secondary),
                    None => self.balance(snapshot, &payer.0),
                };
                compare_balance(&balance)
            }
        };
        if !sufficient {
            return false;
        }
        if !self.oracle_responses.is_empty()
            && let Some(oracle) = Self::oracle_response(tx)
            && self.oracle_responses.contains_key(&oracle.id)
        {
            return false;
        }
        true
    }

    fn balance(&self, snapshot: &PersistenceDataCache, account: &UInt160) -> BigInt {
        (self.balance_provider)(snapshot, account)
    }

    fn fee_amount(tx: &Transaction) -> BigInt {
        BigInt::from(i128::from(tx.system_fee()) + i128::from(tx.network_fee()))
    }

    fn oracle_response(tx: &Transaction) -> Option<&OracleResponse> {
        tx.attributes().iter().find_map(|attr| match attr {
            TransactionAttribute::OracleResponse(response) => Some(response),
            _ => None,
        })
    }
}

impl Default for TransactionVerificationContext {
    fn default() -> Self {
        Self::new()
    }
}

fn default_balance_provider()
-> impl Fn(&PersistenceDataCache, &UInt160) -> BigInt + Send + Sync + 'static {
    let gas = GasToken::new();
    move |snapshot: &PersistenceDataCache, account: &UInt160| {
        // Corrupt present GAS account storage fails closed as zero for fee checks.
        gas.balance_of_snapshot(snapshot, account)
            .unwrap_or_else(|_| BigInt::zero())
    }
}
