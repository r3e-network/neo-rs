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

use hashbrown::HashMap;
use neo_execution::application_engine::execution_strategy::{
    parse_relaxed_fast_path_candidate, parse_trivial_ret_script,
};
use neo_execution::{GasToken, NeoToken};
use neo_primitives::UInt160;
use neo_protocol::contract_scripts::{OP_PUSHDATA1, OP_SYSCALL, contract_call_hash};
use neo_protocol::payloads::Transaction;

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
    /// Number of transactions requiring full VM execution (dynamic calls plus
    /// non-fast `NeoToken.transfer`s).
    pub non_fast_count: usize,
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
                non_fast_count: 0,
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
        let mut last_user_token_touch: HashMap<(UInt160, UInt160), usize> = HashMap::new();
        let mut last_contract_touch: HashMap<UInt160, usize> = HashMap::new();
        let mut last_opaque_sender_touch: HashMap<UInt160, usize> = HashMap::new();
        let mut predecessor = vec![None; len];
        let mut has_dynamic = false;
        let mut all_fast_eligible = true;
        let mut non_fast_count = 0usize;

        for (idx, tx) in transactions.iter().enumerate() {
            let script = tx.script();
            if parse_trivial_ret_script(script).is_some() {
                footprints.push(TxFootprint::Pure);
                continue;
            }
            if let Some(params) = parse_relaxed_fast_path_candidate(script)
                && let (Ok(contract_hash), Ok(from), Ok(to)) = (
                    UInt160::from_bytes(params.contract_hash_bytes()),
                    UInt160::from_bytes(params.from_bytes()),
                    UInt160::from_bytes(params.to_bytes()),
                )
            {
                if contract_hash == gas_hash || contract_hash == neo_hash {
                    let token_id = if contract_hash == gas_hash {
                        gas_id
                    } else {
                        all_fast_eligible = false;
                        non_fast_count += 1;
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
                    // `NeoToken.transfer` also distributes unclaimed GAS rewards and
                    // updates candidate/committee vote records.
                    if token_id == neo_id {
                        if let Some(prev) = last_touch.insert((gas_id, from), idx) {
                            uf.union(prev, idx);
                            predecessor[idx] =
                                predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                        }
                        if to != from
                            && let Some(prev) = last_touch.insert((gas_id, to), idx)
                        {
                            uf.union(prev, idx);
                            predecessor[idx] =
                                predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                        }
                        if let Some(prev) = last_contract_touch.insert(neo_hash, idx) {
                            uf.union(prev, idx);
                            predecessor[idx] =
                                predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                        }
                    }
                    continue;
                }
                // User NEP-17/NEP-11 `"transfer"` calls may touch contract-global
                // storage (`totalSupply`, fee collectors, reward indices); group calls
                // targeting the same contract hash into one ordered component so hot
                // token contracts do not suffer speculative rollback storms.
                has_dynamic = true;
                all_fast_eligible = false;
                non_fast_count += 1;
                dynamic_indices.push(idx);
                footprints.push(TxFootprint::Dynamic);
                if let Some(prev) = last_contract_touch.insert(contract_hash, idx) {
                    uf.union(prev, idx);
                    predecessor[idx] =
                        predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                }
                if let Some(prev) = last_user_token_touch.insert((contract_hash, from), idx) {
                    uf.union(prev, idx);
                    predecessor[idx] =
                        predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                }
                if to != from
                    && let Some(prev) = last_user_token_touch.insert((contract_hash, to), idx)
                {
                    uf.union(prev, idx);
                    predecessor[idx] =
                        predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                }
                continue;
            }

            has_dynamic = true;
            all_fast_eligible = false;
            non_fast_count += 1;
            dynamic_indices.push(idx);
            footprints.push(TxFootprint::Dynamic);
            // Group dynamic transactions that statically target the same contract
            // (`PUSHDATA1(20B) + SYSCALL(System.Contract.Call)` or multi-call router /
            // slot-staged scripts) into one ordered component so hot DEX/dApp contracts
            // run without speculative rollbacks.
            let static_targets = scan_static_contract_calls_for_tx(tx);
            if static_targets.is_empty()
                && let Some(sender) = tx.signers().first().map(|s| s.account)
                && let Some(prev) = last_opaque_sender_touch.insert(sender, idx)
            {
                uf.union(prev, idx);
                predecessor[idx] = predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
            }
            for target in static_targets {
                if let Some(prev) = last_contract_touch.insert(target, idx) {
                    uf.union(prev, idx);
                    predecessor[idx] =
                        predecessor[idx].map_or(Some(prev), |cur| Some(cur.max(prev)));
                }
            }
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
            non_fast_count,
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

/// Scans a transaction's bytecode for literal contract targets invoked via
/// `System.Contract.Call`, handling both direct `PUSHDATA1(20B) + SYSCALL` pairs
/// and multi-call router / slot-staged scripts (`PUSHDATA1(20B) + STLOC* ...
/// LDLOC* + SYSCALL`). Non-signer 20-byte literals are only included when the
/// script contains more `System.Contract.Call` syscalls than direct pairs, capped
/// at 8 extra literals to avoid over-merging pathological data scripts.
pub(super) fn scan_static_contract_calls_for_tx(tx: &Transaction) -> Vec<UInt160> {
    const MAX_EXTRA_ROUTER_TARGETS: usize = 8;
    let script = tx.script();
    let call_hash = contract_call_hash();
    let mut direct_targets = Vec::new();
    let mut other_20b_literals = Vec::new();
    let mut syscall_call_count = 0usize;
    let mut ip = 0usize;
    while ip < script.len() {
        let op = script[ip];
        if op == OP_PUSHDATA1 {
            let Some(&data_len) = script.get(ip + 1) else {
                break;
            };
            let len = usize::from(data_len);
            let data_start = ip + 2;
            let Some(data_end) = data_start.checked_add(len) else {
                break;
            };
            if data_end > script.len() {
                break;
            }
            if len == UInt160::LENGTH
                && let Ok(hash) = UInt160::from_bytes(&script[data_start..data_end])
            {
                if script.get(data_end) == Some(&OP_SYSCALL)
                    && script.get(data_end + 1..data_end + 5) == Some(call_hash.as_slice())
                {
                    syscall_call_count += 1;
                    if !direct_targets.contains(&hash) {
                        direct_targets.push(hash);
                    }
                    ip = data_end + 5;
                    continue;
                }
                if !tx.signers().iter().any(|s| s.account == hash)
                    && !other_20b_literals.contains(&hash)
                {
                    other_20b_literals.push(hash);
                }
            }
            ip = data_end;
            continue;
        }
        if op == OP_SYSCALL && script.get(ip + 1..ip + 5) == Some(call_hash.as_slice()) {
            syscall_call_count += 1;
            ip += 5;
            continue;
        }
        let step = match op {
            0x00 | 0x22 | 0x24 | 0x26 | 0x28 | 0x2A | 0x2C | 0x2E | 0x30 | 0x32 | 0x34 | 0x3D
            | 0x56 | 0x5F | 0x67 | 0x6F | 0x77 | 0x7F | 0x87 | 0xDB | 0xDC => 2,
            0x01 | 0x37 | 0x3B | 0x57 => 3,
            0x02 | 0x0A | 0x23 | 0x25 | 0x27 | 0x29 | 0x2B | 0x2D | 0x2F | 0x31 | 0x33 | 0x35
            | 0x3E | 0x41 => 5,
            0x03 | 0x3C => 9,
            0x04 => 17,
            0x05 => 33,
            0x0D => {
                let Some(len_bytes) = script.get(ip + 1..ip + 3) else {
                    break;
                };
                let data_len = u16::from_le_bytes([len_bytes[0], len_bytes[1]]) as usize;
                match (ip + 3).checked_add(data_len) {
                    Some(next) if next <= script.len() => {
                        ip = next;
                        continue;
                    }
                    _ => break,
                }
            }
            0x0E => {
                let Some(len_bytes) = script.get(ip + 1..ip + 5) else {
                    break;
                };
                let data_len =
                    u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                        as usize;
                match (ip + 5).checked_add(data_len) {
                    Some(next) if next <= script.len() => {
                        ip = next;
                        continue;
                    }
                    _ => break,
                }
            }
            _ => 1,
        };
        ip = match ip.checked_add(step) {
            Some(next) if next <= script.len() => next,
            _ => break,
        };
    }
    if syscall_call_count > direct_targets.len() {
        let mut added = 0usize;
        for hash in other_20b_literals {
            if !direct_targets.contains(&hash) {
                direct_targets.push(hash);
                added += 1;
                if added >= MAX_EXTRA_ROUTER_TARGETS {
                    break;
                }
            }
        }
    }
    direct_targets
}

/// Scans NeoVM bytecode for literal `PUSHDATA1(20B) + SYSCALL(System.Contract.Call)`
/// sequences so dynamic calls targeting the same contract share a scheduling component.
///
/// Only acts as a conservative scheduling hint; `MvMemory` still verifies exact runtime
/// read/write sets before committing.
#[allow(dead_code)]
pub(crate) fn scan_static_contract_calls(script: &[u8]) -> Vec<UInt160> {
    let call_hash = contract_call_hash();
    let mut targets = Vec::new();
    let mut ip = 0usize;
    while ip < script.len() {
        let op = script[ip];
        if op == OP_PUSHDATA1 {
            let Some(&data_len) = script.get(ip + 1) else {
                break;
            };
            let len = usize::from(data_len);
            let data_start = ip + 2;
            let Some(data_end) = data_start.checked_add(len) else {
                break;
            };
            if data_end > script.len() {
                break;
            }
            if len == UInt160::LENGTH
                && script.get(data_end) == Some(&OP_SYSCALL)
                && script.get(data_end + 1..data_end + 5) == Some(call_hash.as_slice())
                && let Ok(hash) = UInt160::from_bytes(&script[data_start..data_end])
                && !targets.contains(&hash)
            {
                targets.push(hash);
                ip = data_end + 5;
                continue;
            }
            ip = data_end;
            continue;
        }
        let step = match op {
            0x00 | 0x22 | 0x24 | 0x26 | 0x28 | 0x2A | 0x2C | 0x2E | 0x30 | 0x32 | 0x34 | 0x3D
            | 0x56 | 0x5F | 0x67 | 0x6F | 0x77 | 0x7F | 0x87 | 0xDB | 0xDC => 2,
            0x01 | 0x37 | 0x3B | 0x57 => 3,
            0x02 | 0x0A | 0x23 | 0x25 | 0x27 | 0x29 | 0x2B | 0x2D | 0x2F | 0x31 | 0x33 | 0x35
            | 0x3E | 0x41 => 5,
            0x03 | 0x3C => 9,
            0x04 => 17,
            0x05 => 33,
            0x0D => {
                let Some(len_bytes) = script.get(ip + 1..ip + 3) else {
                    break;
                };
                let data_len = u16::from_le_bytes([len_bytes[0], len_bytes[1]]) as usize;
                match (ip + 3).checked_add(data_len) {
                    Some(next) if next <= script.len() => {
                        ip = next;
                        continue;
                    }
                    _ => break,
                }
            }
            0x0E => {
                let Some(len_bytes) = script.get(ip + 1..ip + 5) else {
                    break;
                };
                let data_len =
                    u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                        as usize;
                match (ip + 5).checked_add(data_len) {
                    Some(next) if next <= script.len() => {
                        ip = next;
                        continue;
                    }
                    _ => break,
                }
            }
            _ => 1,
        };
        ip = match ip.checked_add(step) {
            Some(next) if next <= script.len() => next,
            _ => break,
        };
    }
    targets
}
