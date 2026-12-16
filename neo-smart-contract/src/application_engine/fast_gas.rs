//! Cached per-opcode femtoGAS tables for `ExecutionEngine::run_fast_burst`.

use super::{ApplicationEngine, OPCODE_PRICE_MULTIPLIER};
use crate::application_engine::op_code_prices_v1::{
    DEFAULT_DYNAMIC_PRICE_TABLE, STATIC_COEFFICIENTS,
};
use neo_vm::{FAST_GAS_SLOW_OPCODE, OpCode};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Exact `HF_Huyao` dynamic price coefficients (in 1e-11 GAS) for opcodes that
/// `ExecutionEngine::run_fast_burst` ONLY executes on scalar/fixed-size paths
/// with constant `RunStats`:
///
/// - `STLOC0..=6`, `STLOC`, `STARG0..=6`, `STARG`: `fast_loop` breaks on any
///   compound source or slot value, so `refs_delta == 1` -> `98 * 1 + 1599 = 1697`.
/// - `DROP`, `NIP`: `fast_loop` breaks on any compound item, so `refs_delta == 1`
///   -> `99 * 1 + 1486 = 1585`.
/// - `ISNULL`: `fast_loop` breaks on any compound item, so `pop` (-1) + `push` (+1)
///   gives `refs_delta == 0` -> `97 * 0 + 1236 = 1236`.
/// - `ASSERT`: `fast_loop` only executes on truthy primitive scalars (never
///   compound and never false/fault), so `refs_delta == 1, length == 0`
///   -> `99 * 1 + 9 * 0 + 1847 = 1946`.
/// - `ROT`: fixed `length == 2` -> `5 * 2 + 1910 = 1920`.
/// - `REVERSE3`: fixed `length == 3` -> `19 * 3 + 1702 = 1759`.
/// - `REVERSE4`: fixed `length == 4` -> `19 * 4 + 1702 = 1778`.
#[inline]
const fn scalar_dynamic_coefficient(byte: u8) -> Option<i64> {
    match byte {
        b if b == OpCode::STLOC0.byte()
            || b == OpCode::STLOC1.byte()
            || b == OpCode::STLOC2.byte()
            || b == OpCode::STLOC3.byte()
            || b == OpCode::STLOC4.byte()
            || b == OpCode::STLOC5.byte()
            || b == OpCode::STLOC6.byte()
            || b == OpCode::STLOC.byte()
            || b == OpCode::STARG0.byte()
            || b == OpCode::STARG1.byte()
            || b == OpCode::STARG2.byte()
            || b == OpCode::STARG3.byte()
            || b == OpCode::STARG4.byte()
            || b == OpCode::STARG5.byte()
            || b == OpCode::STARG6.byte()
            || b == OpCode::STARG.byte() =>
        {
            Some(98 + 1599)
        }
        b if b == OpCode::DROP.byte() || b == OpCode::NIP.byte() => Some(99 + 1486),
        b if b == OpCode::ISNULL.byte() => Some(1236),
        b if b == OpCode::ASSERT.byte() => Some(99 + 1847),
        b if b == OpCode::ROT.byte() => Some(5 * 2 + 1910),
        b if b == OpCode::REVERSE3.byte() => Some(19 * 3 + 1702),
        b if b == OpCode::REVERSE4.byte() => Some(19 * 4 + 1702),
        _ => None,
    }
}

const MAX_CACHED_FAST_GAS_TABLES: usize = 64;

/// Whitelisted pre-Huyao table: all opcodes cost 0 femtoGAS in fast bursts.
static WHITELISTED_LEGACY_TABLE: [u64; 256] = [0; 256];

/// Whitelisted post-Huyao table: static opcodes and scalar-guarded fast_loop
/// dynamic opcodes cost 0 femtoGAS while remaining dynamic opcodes exit to
/// `post_execute_instruction` for exact `RunStats` parity.
static WHITELISTED_DYNAMIC_TABLE: OnceLock<[u64; 256]> = OnceLock::new();

static FAST_GAS_TABLE_CACHE: OnceLock<Mutex<HashMap<(u32, bool), &'static [u64; 256]>>> =
    OnceLock::new();

fn whitelisted_dynamic_table() -> &'static [u64; 256] {
    WHITELISTED_DYNAMIC_TABLE.get_or_init(|| {
        let mut table = [0u64; 256];
        for (byte, slot) in table.iter_mut().enumerate() {
            if DEFAULT_DYNAMIC_PRICE_TABLE.get(byte as u8).is_some()
                && scalar_dynamic_coefficient(byte as u8).is_none()
            {
                *slot = FAST_GAS_SLOW_OPCODE;
            }
        }
        table
    })
}

fn build_fast_opcode_table(exec_fee_factor: u32, use_dynamic_pricing: bool) -> [u64; 256] {
    let mut table = [FAST_GAS_SLOW_OPCODE; 256];
    let factor = u128::from(exec_fee_factor);

    if use_dynamic_pricing {
        for (byte, slot) in table.iter_mut().enumerate() {
            let coeff = if let Some(scalar_coeff) = scalar_dynamic_coefficient(byte as u8) {
                scalar_coeff
            } else if DEFAULT_DYNAMIC_PRICE_TABLE.get(byte as u8).is_some() {
                *slot = FAST_GAS_SLOW_OPCODE;
                continue;
            } else {
                STATIC_COEFFICIENTS[byte]
            };
            if coeff < 0 {
                *slot = FAST_GAS_SLOW_OPCODE;
                continue;
            }
            let femto = factor * (coeff as u128);
            if let Ok(femto_u64) = u64::try_from(femto)
                && femto_u64 < FAST_GAS_SLOW_OPCODE
            {
                *slot = femto_u64;
            }
        }
    } else {
        let scale = factor * (OPCODE_PRICE_MULTIPLIER as u128);
        for (byte, slot) in table.iter_mut().enumerate() {
            let units = ApplicationEngine::OPCODE_PRICE_TABLE[byte];
            if units < 0 {
                *slot = FAST_GAS_SLOW_OPCODE;
                continue;
            }
            let femto = scale * (units as u128);
            if let Ok(femto_u64) = u64::try_from(femto)
                && femto_u64 < FAST_GAS_SLOW_OPCODE
            {
                *slot = femto_u64;
            }
        }
    }

    table
}

impl ApplicationEngine {
    /// Returns the static `[u64; 256]` femtoGAS lookup table for the current
    /// `(whitelisted, exec_fee_factor, use_dynamic_pricing)` tuple.
    #[inline]
    pub(super) fn fast_opcode_femto_table(&mut self) -> Option<&'static [u64; 256]> {
        if self.whitelisted {
            return Some(if self.use_dynamic_pricing {
                whitelisted_dynamic_table()
            } else {
                &WHITELISTED_LEGACY_TABLE
            });
        }

        let key = (self.exec_fee_factor, self.use_dynamic_pricing);
        if let Some((cached_key, table)) = self.fast_gas_cache
            && cached_key == key
        {
            return Some(table);
        }

        let cache = FAST_GAS_TABLE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = cache.lock();
        if let Some(&table) = guard.get(&key) {
            self.fast_gas_cache = Some((key, table));
            return Some(table);
        }

        if guard.len() >= MAX_CACHED_FAST_GAS_TABLES {
            return None;
        }

        let leaked: &'static [u64; 256] =
            Box::leak(Box::new(build_fast_opcode_table(key.0, key.1)));
        guard.insert(key, leaked);
        self.fast_gas_cache = Some((key, leaked));
        Some(leaked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::run_stats::RunStats;

    #[test]
    fn scalar_dynamic_coefficients_match_v1_calculators() {
        let mut s_ref1 = RunStats::new();
        s_ref1.collect_ref_delta(1);

        let mut s_ref0 = RunStats::new();
        s_ref0.collect_ref_delta(0);

        let mut s_len2 = RunStats::new();
        s_len2.collect_op_length(2);

        let mut s_len3 = RunStats::new();
        s_len3.collect_op_length(3);

        let mut s_len4 = RunStats::new();
        s_len4.collect_op_length(4);

        let check = |op: OpCode, stats: &RunStats| {
            let calc = DEFAULT_DYNAMIC_PRICE_TABLE
                .get(op.byte())
                .expect("dynamic calculator registered");
            assert_eq!(
                scalar_dynamic_coefficient(op.byte()),
                Some(calc(stats)),
                "coefficient mismatch for {op:?}"
            );
        };

        for op in [
            OpCode::STLOC0,
            OpCode::STLOC1,
            OpCode::STLOC2,
            OpCode::STLOC3,
            OpCode::STLOC4,
            OpCode::STLOC5,
            OpCode::STLOC6,
            OpCode::STLOC,
            OpCode::STARG0,
            OpCode::STARG1,
            OpCode::STARG2,
            OpCode::STARG3,
            OpCode::STARG4,
            OpCode::STARG5,
            OpCode::STARG6,
            OpCode::STARG,
            OpCode::DROP,
            OpCode::NIP,
            OpCode::ASSERT,
        ] {
            check(op, &s_ref1);
        }
        check(OpCode::ISNULL, &s_ref0);
        check(OpCode::ROT, &s_len2);
        check(OpCode::REVERSE3, &s_len3);
        check(OpCode::REVERSE4, &s_len4);
    }
}
