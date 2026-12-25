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
/// - `STLOC0..=6`, `STLOC`, `STARG0..=6`, `STARG`, `STSFLD0..=6`, `STSFLD`:
///   `fast_loop` breaks on any compound source or slot value, so `refs_delta == 1`
///   -> `98 * 1 + 1599 = 1697`.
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
            || b == OpCode::STARG.byte()
            || b == OpCode::STSFLD0.byte()
            || b == OpCode::STSFLD1.byte()
            || b == OpCode::STSFLD2.byte()
            || b == OpCode::STSFLD3.byte()
            || b == OpCode::STSFLD4.byte()
            || b == OpCode::STSFLD5.byte()
            || b == OpCode::STSFLD6.byte()
            || b == OpCode::STSFLD.byte() =>
        {
            Some(98 + 1599)
        }
        b if b == OpCode::DROP.byte() || b == OpCode::NIP.byte() => Some(99 + 1486),
        b if b == OpCode::ISNULL.byte() => Some(1236),
        b if b == OpCode::ISTYPE.byte() => Some(1154),
        b if b == OpCode::SIZE.byte() => Some(2693),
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

    /// Returns exact raw femtoGAS consumed so far (`1e-11` GAS units).
    #[inline]
    #[must_use]
    pub const fn fee_consumed_femto(&self) -> i128 {
        self.fee_consumed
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
            OpCode::STSFLD0,
            OpCode::STSFLD1,
            OpCode::STSFLD2,
            OpCode::STSFLD3,
            OpCode::STSFLD4,
            OpCode::STSFLD5,
            OpCode::STSFLD6,
            OpCode::STSFLD,
            OpCode::DROP,
            OpCode::NIP,
            OpCode::ASSERT,
        ] {
            check(op, &s_ref1);
        }
        check(OpCode::ISNULL, &s_ref0);
        check(OpCode::ISTYPE, &s_ref0);
        check(OpCode::SIZE, &s_ref0);
        check(OpCode::ROT, &s_len2);
        check(OpCode::REVERSE3, &s_len3);
        check(OpCode::REVERSE4, &s_len4);
    }

    #[derive(Debug)]
    struct NoopDiagnostic;

    impl crate::diagnostic::Diagnostic for NoopDiagnostic {
        fn initialized(&mut self, _engine: &mut ApplicationEngine) {}
        fn disposed(&mut self) {}
        fn context_loaded(&mut self, _context: &neo_vm::ExecutionContext) {}
        fn context_unloaded(&mut self, _context: &neo_vm::ExecutionContext) {}
        fn pre_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
        fn post_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
    }

    fn run_app(
        script: Vec<u8>,
        settings: neo_protocol::ProtocolSettings,
        gas_limit: i64,
        use_canonical: bool,
    ) -> ApplicationEngine {
        use neo_primitives::{CallFlags, TriggerType};
        use neo_storage::persistence::providers::MemoryStore;
        use neo_storage::persistence::store::Store;
        use neo_storage::persistence::store_cache::StoreCache;

        let store = std::sync::Arc::new(MemoryStore::new());
        let cache = StoreCache::new_from_snapshot(store.snapshot()).data_cache_arc();
        let diag: Option<Box<dyn crate::diagnostic::Diagnostic>> = if use_canonical {
            Some(Box::new(NoopDiagnostic))
        } else {
            None
        };
        let mut engine = ApplicationEngine::new(
            TriggerType::APPLICATION,
            None,
            cache,
            None,
            std::sync::Arc::new(settings),
            gas_limit,
            diag,
            crate::native::composition::default_native_services(),
        )
        .expect("app engine");
        engine
            .load_script(script, CallFlags::ALL, None)
            .expect("load script");
        let _ = engine.execute_allow_fault();
        engine
    }

    #[test]
    fn register_ir_and_jit_match_canonical_application_engine_gas_and_stack() {
        let mut pre_huyao = neo_protocol::ProtocolSettings::testnet();
        pre_huyao
            .hardforks
            .insert(neo_protocol::Hardfork::HfHuyao, u32::MAX);
        let mut post_huyao = neo_protocol::ProtocolSettings::testnet();
        post_huyao
            .hardforks
            .insert(neo_protocol::Hardfork::HfHuyao, 0);

        let scripts: Vec<(&str, Vec<u8>, i64)> = vec![
            (
                "arithmetic_with_drop_nip_rot_ret",
                vec![
                    OpCode::PUSH10.byte(),
                    OpCode::PUSH7.byte(),
                    OpCode::PUSH3.byte(),
                    OpCode::ROT.byte(),
                    OpCode::ADD.byte(),
                    OpCode::MUL.byte(),
                    OpCode::PUSH5.byte(),
                    OpCode::SWAP.byte(),
                    OpCode::DUP.byte(),
                    OpCode::DROP.byte(),
                    OpCode::NIP.byte(),
                    OpCode::RET.byte(),
                ],
                100_000_000,
            ),
            (
                "implicit_eof_zero_ret_charge",
                vec![
                    OpCode::PUSH6.byte(),
                    OpCode::PUSH7.byte(),
                    OpCode::MUL.byte(),
                ],
                100_000_000,
            ),
            (
                "countdown_loop_sum_1_to_10",
                vec![
                    OpCode::PUSH0.byte(),
                    OpCode::PUSH10.byte(),
                    OpCode::DUP.byte(),
                    OpCode::JMPIFNOT.byte(),
                    9,
                    OpCode::SWAP.byte(),
                    OpCode::OVER.byte(),
                    OpCode::ADD.byte(),
                    OpCode::SWAP.byte(),
                    OpCode::DEC.byte(),
                    OpCode::JMP.byte(),
                    (-8i8) as u8,
                    OpCode::DROP.byte(),
                    OpCode::RET.byte(),
                ],
                100_000_000,
            ),
            (
                "div_zero_fallback_parity",
                vec![
                    OpCode::PUSH5.byte(),
                    OpCode::PUSH0.byte(),
                    OpCode::DIV.byte(),
                    OpCode::RET.byte(),
                ],
                100_000_000,
            ),
            (
                "i64_overflow_fallback_parity",
                vec![
                    OpCode::PUSHINT64.byte(),
                    0xFF,
                    0xFF,
                    0xFF,
                    0xFF,
                    0xFF,
                    0xFF,
                    0xFF,
                    0x7F,
                    OpCode::INC.byte(),
                    OpCode::RET.byte(),
                ],
                100_000_000,
            ),
            (
                "out_of_gas_fallback_parity",
                vec![
                    OpCode::PUSH10.byte(),
                    OpCode::PUSH7.byte(),
                    OpCode::ADD.byte(),
                    OpCode::RET.byte(),
                ],
                10,
            ),
            (
                "huyao_initslot_istype_size_cat_pack_parity",
                {
                    let mut sb = neo_vm::ScriptBuilder::new();
                    sb.emit_push_int(42);
                    sb.emit_push_bytes(&[0xAAu8; 20]);
                    sb.emit_instruction(OpCode::INITSLOT, &[2, 2]);
                    sb.emit_opcode(OpCode::LDARG0);
                    sb.emit_instruction(
                        OpCode::ISTYPE,
                        &[neo_vm::StackItemType::ByteString.to_byte()],
                    );
                    sb.emit_opcode(OpCode::ASSERT);
                    sb.emit_opcode(OpCode::LDARG0);
                    sb.emit_opcode(OpCode::SIZE);
                    sb.emit_push_bytes(&[0x11u8; 6]);
                    sb.emit_push_bytes(&[0x22u8; 9]);
                    sb.emit_opcode(OpCode::CAT);
                    sb.emit_opcode(OpCode::SIZE);
                    sb.emit_opcode(OpCode::ADD);
                    sb.emit_opcode(OpCode::LDARG1);
                    sb.emit_opcode(OpCode::ADD);
                    sb.emit_opcode(OpCode::STLOC0);
                    sb.emit_opcode(OpCode::LDLOC0);
                    sb.emit_opcode(OpCode::PUSH5);
                    sb.emit_opcode(OpCode::PUSH2);
                    sb.emit_opcode(OpCode::PACK);
                    sb.emit_opcode(OpCode::DROP);
                    sb.emit_opcode(OpCode::PUSHT);
                    sb.emit_opcode(OpCode::SIZE);
                    sb.emit_opcode(OpCode::LDLOC0);
                    sb.emit_opcode(OpCode::ADD);
                    sb.emit_opcode(OpCode::RET);
                    sb.to_array()
                },
                100_000_000,
            ),
            (
                "huyao_dynamic_out_of_gas_parity",
                {
                    let mut sb = neo_vm::ScriptBuilder::new();
                    sb.emit_push_int(1);
                    sb.emit_instruction(OpCode::INITSLOT, &[2, 1]);
                    sb.emit_push_bytes(&[0x11u8; 16]);
                    sb.emit_push_bytes(&[0x22u8; 16]);
                    sb.emit_opcode(OpCode::CAT);
                    sb.emit_opcode(OpCode::RET);
                    sb.to_array()
                },
                300,
            ),
        ];

        for (label, script, gas_limit) in scripts {
            for (hf_name, settings) in [("pre_huyao", &pre_huyao), ("post_huyao", &post_huyao)] {
                let fast = run_app(script.clone(), settings.clone(), gas_limit, false);
                let canon = run_app(script.clone(), settings.clone(), gas_limit, true);
                assert_eq!(
                    fast.state(),
                    canon.state(),
                    "state mismatch on {label}/{hf_name}"
                );
                assert_eq!(
                    fast.fee_consumed_femto(),
                    canon.fee_consumed_femto(),
                    "femto gas mismatch on {label}/{hf_name}"
                );
                assert_eq!(
                    fast.gas_consumed(),
                    canon.gas_consumed(),
                    "gas mismatch on {label}/{hf_name}"
                );
                assert_eq!(
                    fast.fee_consumed(),
                    canon.fee_consumed(),
                    "fee mismatch on {label}/{hf_name}"
                );
                assert_eq!(
                    fast.fault_exception(),
                    canon.fault_exception(),
                    "fault mismatch on {label}/{hf_name}"
                );
                assert_eq!(
                    fast.result_stack().len(),
                    canon.result_stack().len(),
                    "stack len mismatch on {label}/{hf_name}"
                );
                for i in 0..fast.result_stack().len() {
                    assert_eq!(
                        fast.result_stack().peek(i).unwrap().as_int().ok(),
                        canon.result_stack().peek(i).unwrap().as_int().ok(),
                        "stack[{i}] mismatch on {label}/{hf_name}"
                    );
                }
            }
        }
    }
}
