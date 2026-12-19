//! Static conflict-graph DAG partitioning for Neo N3 blocks.
//!
//! Neo N3 transactions carry native script templates and signer scopes that
//! let the scheduler classify predictable storage footprints **before** running
//! a single VM instruction or waking worker threads:
//!
//! - [`TxFootprint::Pure`]: empty / `RET` / `NOP*` scripts (zero storage writes).
//! - [`TxFootprint::TokenTransfer`]: strict wallet `GasToken.transfer` /
//!   `NeoToken.transfer` templates with `PUSHNULL` data (writes touch only
//!   `{token_id:(from), token_id:(to)}`).
//! - [`TxFootprint::Dynamic`]: arbitrary smart-contract calls (kept isolated in
//!   singleton scheduling slots and verified strictly through [`super::mv_memory::MvMemory`]).
//!
//! This partitioner is purely a **scheduling hint**: [`super::block_stm::BlockStmTransactionLoop`]
//! validates exact runtime read/write sets and prefix scans in strict block
//! order before committing any state, so a dynamic contract touching a token
//! balance or mutating `PolicyContract` can never cause a missed conflict.

use neo_execution::application_engine::execution_strategy::{
    parse_fast_path_candidate, parse_trivial_ret_script,
};
use neo_execution::{GasToken, NeoToken};
use neo_primitives::UInt160;
use neo_protocol::payloads::Transaction;
use std::collections::HashMap;

/// Predicted storage footprint class derived purely from static script bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxFootprint {
    /// Trivial script (`[]` / `RET` / `NOP* [RET]`) with no predicted storage writes.
    Pure,
    /// Strict `GasToken.transfer` or `NeoToken.transfer` with `PUSHNULL` data.
    TokenTransfer {
        /// Native contract id (`GasToken::ID` or `NeoToken::ID`).
        token_id: i32,
        /// Sender script hash.
        from: UInt160,
        /// Receiver script hash.
        to: UInt160,
    },
    /// Arbitrary smart-contract execution requiring full runtime conflict validation.
    Dynamic,
}

/// Disjoint conflict-graph partition of one block's transactions.
#[derive(Debug, Clone)]
pub struct DagPartition {
    /// Per-transaction static footprint classification (indexed by block tx index).
    pub footprints: Vec<TxFootprint>,
    /// Disjoint transaction groups; each group is sorted strictly ascending by block tx index.
    pub components: Vec<Vec<usize>>,
    /// Component id owning each transaction index.
    pub tx_component: Vec<usize>,
    /// Immediate predecessor tx index sharing a predicted key (for dependency telemetry).
    pub predecessor: Vec<Option<usize>>,
    /// Indices of [`TxFootprint::Dynamic`] transactions in ascending block order.
    pub dynamic_indices: Vec<usize>,
    /// Length of the longest connected conflict chain.
    pub max_chain_len: usize,
    /// Whether the block contains any [`TxFootprint::Dynamic`] transaction.
    pub has_dynamic: bool,
    /// Whether every transaction is eligible for the zero-engine hybrid fast-op (`Pure` or `GAS`).
    pub all_fast_eligible: bool,
    /// Fraction of transactions sharing a predicted conflict edge (`0.0..=1.0`).
    pub contention_ratio: f64,
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
            rank: vec![0; len],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while self.parent[x] != root {
            let next = self.parent[x];
            self.parent[x] = root;
            x = next;
        }
        root
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            std::cmp::Ordering::Less => self.parent[ra] = rb,
            std::cmp::Ordering::Greater => self.parent[rb] = ra,
            std::cmp::Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] = self.rank[ra].saturating_add(1);
            }
        }
    }
}

impl DagPartition {
    /// Classifies `transactions` and groups conflicting token transfers into
    /// ordered connected components in linear amortized time.
    #[must_use]
    pub fn analyze(transactions: &[Transaction]) -> Self {
        let len = transactions.len();
        if len == 0 {
            return Self {
                footprints: Vec::new(),
                components: Vec::new(),
                tx_component: Vec::new(),
                predecessor: Vec::new(),
                dynamic_indices: Vec::new(),
                max_chain_len: 0,
                has_dynamic: false,
                all_fast_eligible: true,
                contention_ratio: 0.0,
            };
        }

        let gas_hash = GasToken::contract_hash();
        let neo_hash = NeoToken::contract_hash();
        let gas_id = GasToken::ID;
        let neo_id = NeoToken::ID;

        let mut footprints = Vec::with_capacity(len);
        let mut dynamic_indices = Vec::new();
        let mut uf = UnionFind::new(len);
        let mut last_touch: HashMap<(i32, UInt160), usize> = HashMap::with_capacity(len * 2);
        let mut predecessor = vec![None; len];
        let mut has_dynamic = false;
        let mut all_fast_eligible = true;

        for (idx, tx) in transactions.iter().enumerate() {
            let script = tx.script();
            if parse_trivial_ret_script(script).is_some() {
                footprints.push(TxFootprint::Pure);
                continue;
            }
            if let Some(params) = parse_fast_path_candidate(script)
                && let (Ok(contract_hash), Ok(from), Ok(to)) = (
                    UInt160::from_bytes(params.contract_hash_bytes()),
                    UInt160::from_bytes(params.from_bytes()),
                    UInt160::from_bytes(params.to_bytes()),
                )
                && (contract_hash == gas_hash || contract_hash == neo_hash)
            {
                let token_id = if contract_hash == gas_hash {
                    gas_id
                } else {
                    all_fast_eligible = false;
                    neo_id
                };
                footprints.push(TxFootprint::TokenTransfer { token_id, from, to });

                if let Some(prev) = last_touch.insert((token_id, from), idx) {
                    uf.union(prev, idx);
                    predecessor[idx] = Some(prev);
                }
                if to != from
                    && let Some(prev) = last_touch.insert((token_id, to), idx)
                {
                    uf.union(prev, idx);
                    predecessor[idx] =
                        predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                }
                continue;
            }

            has_dynamic = true;
            all_fast_eligible = false;
            dynamic_indices.push(idx);
            footprints.push(TxFootprint::Dynamic);
        }

        let mut root_to_comp: HashMap<usize, usize> = HashMap::with_capacity(len);
        let mut components: Vec<Vec<usize>> = Vec::with_capacity(len);
        let mut tx_component = Vec::with_capacity(len);
        for idx in 0..len {
            let root = uf.find(idx);
            let comp_id = *root_to_comp.entry(root).or_insert_with(|| {
                let id = components.len();
                components.push(Vec::new());
                id
            });
            components[comp_id].push(idx);
            tx_component.push(comp_id);
        }

        let max_chain_len = components.iter().map(Vec::len).max().unwrap_or(0);
        let distinct_components = components.len();
        let contention_ratio = (len.saturating_sub(distinct_components)) as f64 / len as f64;

        Self {
            footprints,
            components,
            tx_component,
            predecessor,
            dynamic_indices,
            max_chain_len,
            has_dynamic,
            all_fast_eligible,
            contention_ratio,
        }
    }

    /// Returns `true` when there are no dynamic scripts and no predicted write chains.
    #[inline]
    #[must_use]
    pub fn is_contention_free(&self) -> bool {
        !self.has_dynamic && self.max_chain_len <= 1
    }
}
