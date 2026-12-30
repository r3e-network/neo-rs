use super::*;
use crate::iterators::IteratorInterop;
use neo_primitives::constants::{MAX_STORAGE_KEY_SIZE, MAX_STORAGE_VALUE_SIZE};
use neo_vm::{BinarySerializer, InBurstSyscallOutcome};

struct BurstSyscallHashes {
    contract_call: u32,
    storage_get_context: u32,
    storage_get_read_only_context: u32,
    storage_as_read_only: u32,
    storage_get: u32,
    storage_put: u32,
    storage_delete: u32,
    storage_find: u32,
    storage_local_get: u32,
    storage_local_put: u32,
    storage_local_delete: u32,
    storage_local_find: u32,
    runtime_get_time: u32,
    runtime_get_trigger: u32,
    runtime_get_executing_script_hash: u32,
    runtime_get_calling_script_hash: u32,
    runtime_get_entry_script_hash: u32,
    runtime_gas_left: u32,
    iterator_next: u32,
    iterator_value: u32,
    stdlib_hash: UInt160,
    cryptolib_hash: UInt160,
}

#[inline(always)]
fn burst_syscall_hashes() -> &'static BurstSyscallHashes {
    static HASHES: OnceLock<BurstSyscallHashes> = OnceLock::new();
    HASHES.get_or_init(|| BurstSyscallHashes {
        contract_call: neo_vm::interop_hash("System.Contract.Call"),
        storage_get_context: neo_vm::interop_hash("System.Storage.GetContext"),
        storage_get_read_only_context: neo_vm::interop_hash("System.Storage.GetReadOnlyContext"),
        storage_as_read_only: neo_vm::interop_hash("System.Storage.AsReadOnly"),
        storage_get: neo_vm::interop_hash("System.Storage.Get"),
        storage_put: neo_vm::interop_hash("System.Storage.Put"),
        storage_delete: neo_vm::interop_hash("System.Storage.Delete"),
        storage_find: neo_vm::interop_hash("System.Storage.Find"),
        storage_local_get: neo_vm::interop_hash("System.Storage.Local.Get"),
        storage_local_put: neo_vm::interop_hash("System.Storage.Local.Put"),
        storage_local_delete: neo_vm::interop_hash("System.Storage.Local.Delete"),
        storage_local_find: neo_vm::interop_hash("System.Storage.Local.Find"),
        runtime_get_time: neo_vm::interop_hash("System.Runtime.GetTime"),
        runtime_get_trigger: neo_vm::interop_hash("System.Runtime.GetTrigger"),
        runtime_get_executing_script_hash: neo_vm::interop_hash(
            "System.Runtime.GetExecutingScriptHash",
        ),
        runtime_get_calling_script_hash: neo_vm::interop_hash(
            "System.Runtime.GetCallingScriptHash",
        ),
        runtime_get_entry_script_hash: neo_vm::interop_hash("System.Runtime.GetEntryScriptHash"),
        runtime_gas_left: neo_vm::interop_hash("System.Runtime.GasLeft"),
        iterator_next: neo_vm::interop_hash("System.Iterator.Next"),
        iterator_value: neo_vm::interop_hash("System.Iterator.Value"),
        stdlib_hash: crate::native::StdLib::new().hash(),
        cryptolib_hash: crate::native::CryptoLib::new().hash(),
    })
}

#[derive(Clone, Copy, Debug)]
pub(super) struct StatelessBurstCache {
    flags: u8,
    hardfork_bits: u8,
    cached_fee_factor: i64,
    cached_dynamic_pricing: bool,
    stdlib_serialize_femto: u64,
    stdlib_deserialize_femto: u64,
    stdlib_memcmp_femto: u64,
    stdlib_strlen_femto: u64,
    crypto_32768_femto: u64,
    stdlib_invocations: u32,
    cryptolib_invocations: u32,
}

impl StatelessBurstCache {
    const HF_HUYAO: u8 = 1 << 0;
    const HF_COCKATRICE: u8 = 1 << 1;
    const HF_GORGON: u8 = 1 << 2;

    pub(super) const fn new() -> Self {
        Self {
            flags: 0,
            hardfork_bits: 0,
            cached_fee_factor: -1,
            cached_dynamic_pricing: false,
            stdlib_serialize_femto: 0,
            stdlib_deserialize_femto: 0,
            stdlib_memcmp_femto: 0,
            stdlib_strlen_femto: 0,
            crypto_32768_femto: 0,
            stdlib_invocations: 0,
            cryptolib_invocations: 0,
        }
    }

    #[inline(always)]
    pub(super) fn invalidate_policy(&mut self) {
        self.flags = 0;
        self.cached_fee_factor = -1;
    }

    #[inline(always)]
    pub(super) fn reset_invocations(&mut self) {
        self.stdlib_invocations = 0;
        self.cryptolib_invocations = 0;
    }

    #[inline(always)]
    pub(super) fn reset_all(&mut self) {
        self.flags = 0;
        self.cached_fee_factor = -1;
        self.stdlib_invocations = 0;
        self.cryptolib_invocations = 0;
    }

    #[inline(always)]
    pub(super) fn extra_invocations(&self, script_hash: &UInt160) -> u32 {
        if self.stdlib_invocations == 0 && self.cryptolib_invocations == 0 {
            return 0;
        }
        let hashes = burst_syscall_hashes();
        if *script_hash == hashes.stdlib_hash {
            self.stdlib_invocations
        } else if *script_hash == hashes.cryptolib_hash {
            self.cryptolib_invocations
        } else {
            0
        }
    }
}

impl ApplicationEngine {
    #[inline]
    fn ensure_stateless_burst_fees(&mut self) -> Option<u8> {
        if self.stateless_burst.cached_fee_factor == self.exec_fee_factor
            && self.stateless_burst.cached_dynamic_pricing == self.use_dynamic_pricing
        {
            return Some(self.stateless_burst.hardfork_bits);
        }
        let huyao = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let cockatrice = self.is_hardfork_enabled(Hardfork::HfCockatrice);
        let gorgon = self.is_hardfork_enabled(Hardfork::HfGorgon);
        let hf_bits = (if huyao {
            StatelessBurstCache::HF_HUYAO
        } else {
            0
        }) | (if cockatrice {
            StatelessBurstCache::HF_COCKATRICE
        } else {
            0
        }) | (if gorgon {
            StatelessBurstCache::HF_GORGON
        } else {
            0
        });
        self.stateless_burst.stdlib_serialize_femto =
            self.compute_stateless_call_femto(1 << 12, huyao)?;
        self.stateless_burst.stdlib_deserialize_femto =
            self.compute_stateless_call_femto(1 << 14, huyao)?;
        self.stateless_burst.stdlib_memcmp_femto =
            self.compute_stateless_call_femto(1 << 5, huyao)?;
        self.stateless_burst.stdlib_strlen_femto =
            self.compute_stateless_call_femto(1 << 8, huyao)?;
        self.stateless_burst.crypto_32768_femto =
            self.compute_stateless_call_femto(1 << 15, huyao)?;
        self.stateless_burst.hardfork_bits = hf_bits;
        self.stateless_burst.cached_fee_factor = self.exec_fee_factor;
        self.stateless_burst.cached_dynamic_pricing = self.use_dynamic_pricing;
        Some(hf_bits)
    }

    #[inline]
    fn stateless_native_burst_eligible(
        &mut self,
        is_stdlib: bool,
        contract_hash: &UInt160,
    ) -> bool {
        let (checked_bit, ok_bit) = if is_stdlib { (1u8, 2u8) } else { (4u8, 8u8) };
        if (self.stateless_burst.flags & checked_bit) != 0 {
            return (self.stateless_burst.flags & ok_bit) != 0;
        }
        let eligible = (|| -> bool {
            if self.fetch_contract(contract_hash).is_err() {
                return false;
            }
            if !matches!(self.is_contract_blocked(contract_hash), Ok(false)) {
                return false;
            }
            let Some(native) = self.native_registry.get(contract_hash) else {
                return false;
            };
            let block_height = self.persisting_index();
            native.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height)
        })();
        self.stateless_burst.flags |= checked_bit | if eligible { ok_bit } else { 0 };
        eligible
    }

    #[inline]
    fn compute_stateless_call_femto(&self, cpu_fee: i64, huyao: bool) -> Option<u64> {
        let factor = i128::from(self.exec_fee_factor);
        let syscall_femto: i128 = if huyao {
            i128::from(op_code_prices_v1::CONTRACT_CALL_PRICE).checked_mul(factor)?
        } else {
            (1i128 << 15)
                .checked_mul(factor)?
                .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?
        };
        let stub_femto: i128 = if self.use_dynamic_pricing {
            let sc = &op_code_prices_v1::STATIC_COEFFICIENTS;
            let coeff = i128::from(sc[OpCode::PUSH0.byte() as usize])
                + i128::from(sc[OpCode::SYSCALL.byte() as usize])
                + if huyao {
                    i128::from(op_code_prices_v1::CALL_NATIVE_PRICE)
                } else {
                    0
                }
                + i128::from(sc[OpCode::RET.byte() as usize]);
            coeff.checked_mul(factor)?
        } else {
            let units = i128::from(Self::OPCODE_PRICE_TABLE[OpCode::PUSH0.byte() as usize])
                + i128::from(Self::OPCODE_PRICE_TABLE[OpCode::SYSCALL.byte() as usize])
                + i128::from(Self::OPCODE_PRICE_TABLE[OpCode::RET.byte() as usize]);
            let base = units
                .checked_mul(factor)?
                .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?;
            if huyao {
                base.checked_add(
                    i128::from(op_code_prices_v1::CALL_NATIVE_PRICE).checked_mul(factor)?,
                )?
            } else {
                base
            }
        };
        let native_femto: i128 = i128::from(cpu_fee)
            .checked_mul(factor)?
            .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?;
        let total = syscall_femto
            .checked_add(stub_femto)?
            .checked_add(native_femto)?;
        u64::try_from(total).ok()
    }

    #[inline]
    fn fixed_syscall_femto(&self, legacy_price: i64, huyao_price: Option<i64>) -> Option<u64> {
        let factor = i128::from(self.exec_fee_factor);
        let femto =
            if let Some(hp) = huyao_price.filter(|_| self.is_hardfork_enabled(Hardfork::HfHuyao)) {
                i128::from(hp).checked_mul(factor)?
            } else if legacy_price > 0 {
                i128::from(legacy_price)
                    .checked_mul(factor)?
                    .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?
            } else {
                0
            };
        u64::try_from(femto).ok()
    }

    #[allow(clippy::too_many_arguments)]
    fn try_in_burst_contract_call(
        &mut self,
        hashes: &BurstSyscallHashes,
        items: &mut Vec<StackItem>,
        limits: &neo_vm::ExecutionEngineLimits,
        invocation_depth: usize,
        ref_count: &mut isize,
        executed: u64,
        max_instructions: u64,
        spent_femto: &mut u64,
        budget_femto: u64,
    ) -> Option<InBurstSyscallOutcome> {
        if !self.has_call_flags(CallFlags::READ_STATES | CallFlags::ALLOW_CALL) {
            return None;
        }
        let len = items.len();
        if len < 4
            || invocation_depth >= limits.max_invocation_stack_size as usize
            || executed.saturating_add(4) > max_instructions
        {
            return None;
        }

        let (is_stdlib, contract_hash) = match &items[len - 1] {
            StackItem::ByteString(bytes) if bytes.len() == 20 => {
                let slice = bytes.as_slice();
                if slice == hashes.stdlib_hash.as_byte_slice() {
                    (true, hashes.stdlib_hash)
                } else if slice == hashes.cryptolib_hash.as_byte_slice() {
                    (false, hashes.cryptolib_hash)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        // Validate call_flags integer identically to `contract_call_handler`.
        match &items[len - 3] {
            StackItem::Integer(i) => {
                let v = i.to_i64()?;
                let bits = u8::try_from(v).ok()?;
                CallFlags::from_bits(bits)?;
            }
            _ => return None,
        }
        if !matches!(&items[len - 2], StackItem::ByteString(_))
            || !matches!(&items[len - 4], StackItem::Array(_))
        {
            return None;
        }

        if !self.stateless_native_burst_eligible(is_stdlib, &contract_hash) {
            return None;
        }

        let hf_bits = self.ensure_stateless_burst_fees()?;
        let huyao = (hf_bits & StatelessBurstCache::HF_HUYAO) != 0;
        let cockatrice = (hf_bits & StatelessBurstCache::HF_COCKATRICE) != 0;
        let gorgon = (hf_bits & StatelessBurstCache::HF_GORGON) != 0;
        let burst_fees = self.stateless_burst;

        let [args_slot, _flags_slot, method_slot, _hash_slot] = &mut items[len - 4..len] else {
            return None;
        };
        let StackItem::ByteString(method_bs) = method_slot else {
            return None;
        };
        let method_bytes = method_bs.as_slice();
        let StackItem::Array(args_arr) = args_slot else {
            return None;
        };

        let (total_femto, args_len, mut return_item): (u64, usize, StackItem) =
            if is_stdlib && method_bytes == b"serialize" {
                // Require unique ownership of `args_arr` (zero mutex held) so a cyclic
                // args array like `a = [a]` cannot self-deadlock when `BinarySerializer`
                // locks nested compounds. Shared args fall back to canonical `StdLib`.
                args_arr.with_items_if_unique(|args| -> Option<(u64, usize, StackItem)> {
                    if args.len() != 1 {
                        return None;
                    }
                    let bytes =
                        BinarySerializer::serialize_to_vm_bytes_mut(&mut args[0], limits).ok()?;
                    Some((
                        burst_fees.stdlib_serialize_femto,
                        1,
                        StackItem::ByteString(bytes),
                    ))
                })??
            } else {
                const STDLIB_MAX_INPUT_LENGTH: usize = 1024;
                args_arr.with_items_fast(|args| -> Option<(u64, usize, StackItem)> {
                let n = args.len();
                if is_stdlib {
                    match (method_bytes, n) {
                        (b"deserialize", 1) => {
                            let StackItem::ByteString(raw) = &args[0] else {
                                return None;
                            };
                            let item = BinarySerializer::deserialize(raw, limits, None).ok()?;
                            Some((burst_fees.stdlib_deserialize_femto, 1, item))
                        }
                        (b"memoryCompare", 2) => {
                            let (StackItem::ByteString(lhs), StackItem::ByteString(rhs)) =
                                (&args[0], &args[1])
                            else {
                                return None;
                            };
                            if lhs.len() > STDLIB_MAX_INPUT_LENGTH
                                || rhs.len() > STDLIB_MAX_INPUT_LENGTH
                            {
                                return None;
                            }
                            let ord = match lhs.cmp(rhs) {
                                std::cmp::Ordering::Less => -1i64,
                                std::cmp::Ordering::Equal => 0i64,
                                std::cmp::Ordering::Greater => 1i64,
                            };
                            Some((burst_fees.stdlib_memcmp_femto, 2, StackItem::from_i64(ord)))
                        }
                        (b"strLen", 1) if huyao => {
                            let StackItem::ByteString(data) = &args[0] else {
                                return None;
                            };
                            if data.len() > STDLIB_MAX_INPUT_LENGTH {
                                return None;
                            }
                            let s = std::str::from_utf8(data).ok()?;
                            Some((
                                burst_fees.stdlib_strlen_femto,
                                1,
                                StackItem::from_i64(s.chars().count() as i64),
                            ))
                        }
                        _ => None,
                    }
                } else {
                    match (method_bytes, n) {
                        (b"sha256", 1) => {
                            let StackItem::ByteString(data) = &args[0] else {
                                return None;
                            };
                            Some((
                                burst_fees.crypto_32768_femto,
                                1,
                                StackItem::from_byte_string(neo_cryptography::Crypto::sha256(data)),
                            ))
                        }
                        (b"ripemd160", 1) => {
                            let StackItem::ByteString(data) = &args[0] else {
                                return None;
                            };
                            Some((
                                burst_fees.crypto_32768_femto,
                                1,
                                StackItem::from_byte_string(neo_cryptography::Crypto::ripemd160(
                                    data,
                                )),
                            ))
                        }
                        (b"keccak256", 1) if cockatrice => {
                            let StackItem::ByteString(data) = &args[0] else {
                                return None;
                            };
                            Some((
                                burst_fees.crypto_32768_femto,
                                1,
                                StackItem::from_byte_string(neo_cryptography::Crypto::keccak256(
                                    data,
                                )),
                            ))
                        }
                        (b"verifyWithECDsa", 4) => {
                            let (
                                StackItem::ByteString(msg),
                                StackItem::ByteString(pk),
                                StackItem::ByteString(sig),
                                StackItem::Integer(curve_int),
                            ) = (&args[0], &args[1], &args[2], &args[3])
                            else {
                                return None;
                            };
                            let curve_u8 = u8::try_from(curve_int.to_i64()?).ok()?;
                            let curve_hash = neo_cryptography::NamedCurveHash::from_byte(curve_u8)?;
                            if curve_hash != neo_cryptography::NamedCurveHash::Secp256r1SHA256
                                || sig.len() != 64
                                || pk.is_empty()
                            {
                                return None;
                            }
                            let uncompressed =
                                match neo_cryptography::Secp256r1Crypto::decompress_uncompressed(pk)
                                {
                                    Ok(pt) => pt,
                                    Err(_) if gorgon => return None,
                                    Err(_) => {
                                        return Some((
                                            burst_fees.crypto_32768_femto,
                                            4,
                                            StackItem::Boolean(false),
                                        ));
                                    }
                                };
                            let mut sig_arr = [0u8; 64];
                            sig_arr.copy_from_slice(sig);
                            let valid = neo_cryptography::Secp256r1Crypto::verify_uncompressed(
                                msg,
                                &sig_arr,
                                &uncompressed,
                            )
                            .unwrap_or(false);
                            Some((burst_fees.crypto_32768_femto, 4, StackItem::Boolean(valid)))
                        }
                        _ => None,
                    }
                }
            })?
            };

        if total_femto > budget_femto.saturating_sub(*spent_femto) {
            return None;
        }

        let args_released = args_arr.preview_release_call_args_refs()?;
        let ret_added = match &mut return_item {
            StackItem::Array(a) => a.preview_activate_fresh_flat_refs()?,
            StackItem::Struct(s) => s.preview_activate_fresh_flat_refs()?,
            StackItem::Map(_) => return None,
            _ => 1isize,
        };
        let max_stack = limits.max_stack_size as isize;
        let post_rc = *ref_count - (3 + args_released) + ret_added;
        if post_rc > max_stack || (args_len > 3 && (*ref_count + args_len as isize + 2) > max_stack)
        {
            return None;
        }

        // All checks passed — commit atomically.
        args_arr.commit_release_call_args_refs();
        match &mut return_item {
            StackItem::Array(a) => a.commit_activate_fresh_flat_refs(),
            StackItem::Struct(s) => s.commit_activate_fresh_flat_refs(),
            _ => {}
        }
        items.truncate(len - 4);
        items.push(return_item);
        *ref_count = post_rc;
        *spent_femto += total_femto;
        if is_stdlib {
            self.stateless_burst.stdlib_invocations =
                self.stateless_burst.stdlib_invocations.saturating_add(1);
        } else {
            self.stateless_burst.cryptolib_invocations =
                self.stateless_burst.cryptolib_invocations.saturating_add(1);
        }
        Some(InBurstSyscallOutcome { instructions: 4 })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_in_burst_packed_contract_call_inner(
        &mut self,
        hashes: &BurstSyscallHashes,
        arg_count: usize,
        call_flags_raw: i64,
        method_bytes: &[u8],
        contract_hash_bytes: &[u8; 20],
        items: &mut Vec<StackItem>,
        limits: &neo_vm::ExecutionEngineLimits,
        invocation_depth: usize,
        ref_count: &mut isize,
        executed: u64,
        max_instructions: u64,
        prefix_femto: u64,
        spent_femto: &mut u64,
        budget_femto: u64,
    ) -> Option<InBurstSyscallOutcome> {
        if !self.has_call_flags(CallFlags::READ_STATES | CallFlags::ALLOW_CALL) {
            return None;
        }
        let len = items.len();
        if !(1..=4).contains(&arg_count)
            || len <= arg_count
            || invocation_depth >= limits.max_invocation_stack_size as usize
            || executed.saturating_add(8) > max_instructions
        {
            return None;
        }

        // Validate call_flags integer identically to `contract_call_handler`.
        let bits = u8::try_from(call_flags_raw).ok()?;
        CallFlags::from_bits(bits)?;

        let (is_stdlib, contract_hash) =
            if contract_hash_bytes.as_slice() == hashes.stdlib_hash.as_byte_slice() {
                (true, hashes.stdlib_hash)
            } else if contract_hash_bytes.as_slice() == hashes.cryptolib_hash.as_byte_slice() {
                (false, hashes.cryptolib_hash)
            } else {
                return None;
            };

        if !self.stateless_native_burst_eligible(is_stdlib, &contract_hash) {
            return None;
        }

        let hf_bits = self.ensure_stateless_burst_fees()?;
        let huyao = (hf_bits & StatelessBurstCache::HF_HUYAO) != 0;
        let cockatrice = (hf_bits & StatelessBurstCache::HF_COCKATRICE) != 0;
        let gorgon = (hf_bits & StatelessBurstCache::HF_GORGON) != 0;
        let burst_fees = self.stateless_burst;

        // Stack layout before `op::PACK`:
        // `[..., arg_{arg_count - 1}, ..., arg_1, arg_0, Integer(arg_count)]`.
        // Note: `PACK` pops in LIFO order, so `arg_k` lives at `items[len - 2 - k]`.
        const STDLIB_MAX_INPUT_LENGTH: usize = 1024;
        let (call_femto, arg_released, mut return_item): (u64, isize, StackItem) = if is_stdlib
            && method_bytes == b"serialize"
            && arg_count == 1
        {
            let arg0 = &mut items[len - 2];
            let released_one = match arg0 {
                StackItem::Array(a) => a.preview_release_direct_arg_refs()?,
                StackItem::Struct(s) => s.preview_release_direct_arg_refs()?,
                StackItem::Map(_) => return None,
                _ => 1isize,
            };
            let bytes = BinarySerializer::serialize_to_vm_bytes_mut(arg0, limits).ok()?;
            (
                burst_fees.stdlib_serialize_femto,
                released_one,
                StackItem::ByteString(bytes),
            )
        } else if is_stdlib {
            match (method_bytes, arg_count) {
                (b"deserialize", 1) => {
                    let StackItem::ByteString(raw) = &items[len - 2] else {
                        return None;
                    };
                    let item = BinarySerializer::deserialize(raw, limits, None).ok()?;
                    (burst_fees.stdlib_deserialize_femto, 1, item)
                }
                (b"memoryCompare", 2) => {
                    let (StackItem::ByteString(lhs), StackItem::ByteString(rhs)) =
                        (&items[len - 2], &items[len - 3])
                    else {
                        return None;
                    };
                    if lhs.len() > STDLIB_MAX_INPUT_LENGTH || rhs.len() > STDLIB_MAX_INPUT_LENGTH {
                        return None;
                    }
                    let ord = match lhs.cmp(rhs) {
                        std::cmp::Ordering::Less => -1i64,
                        std::cmp::Ordering::Equal => 0i64,
                        std::cmp::Ordering::Greater => 1i64,
                    };
                    (burst_fees.stdlib_memcmp_femto, 2, StackItem::from_i64(ord))
                }
                (b"strLen", 1) if huyao => {
                    let StackItem::ByteString(data) = &items[len - 2] else {
                        return None;
                    };
                    if data.len() > STDLIB_MAX_INPUT_LENGTH {
                        return None;
                    }
                    let s = std::str::from_utf8(data).ok()?;
                    (
                        burst_fees.stdlib_strlen_femto,
                        1,
                        StackItem::from_i64(s.chars().count() as i64),
                    )
                }
                _ => return None,
            }
        } else {
            match (method_bytes, arg_count) {
                (b"sha256", 1) => {
                    let StackItem::ByteString(data) = &items[len - 2] else {
                        return None;
                    };
                    (
                        burst_fees.crypto_32768_femto,
                        1,
                        StackItem::from_byte_string(neo_cryptography::Crypto::sha256(data)),
                    )
                }
                (b"ripemd160", 1) => {
                    let StackItem::ByteString(data) = &items[len - 2] else {
                        return None;
                    };
                    (
                        burst_fees.crypto_32768_femto,
                        1,
                        StackItem::from_byte_string(neo_cryptography::Crypto::ripemd160(data)),
                    )
                }
                (b"keccak256", 1) if cockatrice => {
                    let StackItem::ByteString(data) = &items[len - 2] else {
                        return None;
                    };
                    (
                        burst_fees.crypto_32768_femto,
                        1,
                        StackItem::from_byte_string(neo_cryptography::Crypto::keccak256(data)),
                    )
                }
                (b"verifyWithECDsa", 4) => {
                    let (
                        StackItem::ByteString(msg),
                        StackItem::ByteString(pk),
                        StackItem::ByteString(sig),
                        StackItem::Integer(curve_int),
                    ) = (
                        &items[len - 2],
                        &items[len - 3],
                        &items[len - 4],
                        &items[len - 5],
                    )
                    else {
                        return None;
                    };
                    let curve_u8 = u8::try_from(curve_int.to_i64()?).ok()?;
                    let curve_hash = neo_cryptography::NamedCurveHash::from_byte(curve_u8)?;
                    if curve_hash != neo_cryptography::NamedCurveHash::Secp256r1SHA256
                        || sig.len() != 64
                        || pk.is_empty()
                    {
                        return None;
                    }
                    let valid = match neo_cryptography::Secp256r1Crypto::decompress_uncompressed(pk)
                    {
                        Ok(uncompressed) => {
                            let mut sig_arr = [0u8; 64];
                            sig_arr.copy_from_slice(sig);
                            neo_cryptography::Secp256r1Crypto::verify_uncompressed(
                                msg,
                                &sig_arr,
                                &uncompressed,
                            )
                            .unwrap_or(false)
                        }
                        Err(_) if gorgon => return None,
                        Err(_) => false,
                    };
                    (burst_fees.crypto_32768_femto, 4, StackItem::Boolean(valid))
                }
                _ => return None,
            }
        };

        let total_femto = prefix_femto.checked_add(call_femto)?;
        if total_femto > budget_femto.saturating_sub(*spent_femto) {
            return None;
        }

        let ret_added = match &mut return_item {
            StackItem::Array(a) => a.preview_activate_fresh_flat_refs()?,
            StackItem::Struct(s) => s.preview_activate_fresh_flat_refs()?,
            StackItem::Map(_) => return None,
            _ => 1isize,
        };

        let max_stack = limits.max_stack_size as isize;
        // Peak stack depth across `PACK` (0 net) -> `PUSH_FLAGS` (+1) ->
        // `PUSHDATA1(method)` (+2) -> `PUSHDATA1(hash)` (+3) -> callee arg unpack.
        let rc_at_syscall = *ref_count + 3;
        if rc_at_syscall > max_stack
            || (arg_count > 3 && (rc_at_syscall + arg_count as isize + 2) > max_stack)
        {
            return None;
        }
        // Released items: `1` (the unpopped `Integer(arg_count)`) + `arg_released`.
        let post_rc = *ref_count - (1 + arg_released) + ret_added;
        if post_rc > max_stack {
            return None;
        }

        // All checks passed — commit atomically.
        if arg_count == 1 {
            match &mut items[len - 2] {
                StackItem::Array(a) => a.commit_release_direct_arg_refs(),
                StackItem::Struct(s) => s.commit_release_direct_arg_refs(),
                _ => {}
            }
        }
        match &mut return_item {
            StackItem::Array(a) => a.commit_activate_fresh_flat_refs(),
            StackItem::Struct(s) => s.commit_activate_fresh_flat_refs(),
            _ => {}
        }
        items.truncate(len - (arg_count + 1));
        items.push(return_item);
        *ref_count = post_rc;
        *spent_femto += total_femto;
        if is_stdlib {
            self.stateless_burst.stdlib_invocations =
                self.stateless_burst.stdlib_invocations.saturating_add(1);
        } else {
            self.stateless_burst.cryptolib_invocations =
                self.stateless_burst.cryptolib_invocations.saturating_add(1);
        }
        Some(InBurstSyscallOutcome { instructions: 8 })
    }

    #[inline]
    fn invoke_syscall_entry(
        &mut self,
        engine: &mut ExecutionEngine,
        hash: u32,
        entry: HostInteropHandler,
    ) -> VmResult<()> {
        if !self.has_call_flags(entry.required_call_flags) {
            return Err(VmError::invalid_operation_msg(format!(
                "Missing required call flags: {:?}",
                entry.required_call_flags
            )));
        }
        // Since `HF_Huyao` the syscall price is an `InteropPriceAttribute`
        // coefficient in 1e-11 GAS charged directly as femtoGAS (C#
        // `AddFemtoGas(GetSysCallPrice(descriptor), false)` with the default
        // `respectWhitelist: true`); pre-Huyao engines keep the datoshi path.
        if let Some(huyao_price) = entry
            .huyao_price
            .filter(|_| self.is_hardfork_enabled(Hardfork::HfHuyao))
        {
            let femto_gas = huyao_price
                .checked_mul(self.exec_fee_factor)
                .ok_or_else(|| VmError::invalid_operation_msg("Syscall price overflow"))?;
            self.add_femto_gas(femto_gas, true)
                .map_err(map_core_error_to_vm_error)?;
        } else if entry.price > 0 {
            self.add_cpu_fee(entry.price)
                .map_err(map_core_error_to_vm_error)?;
        }
        if let Some(profiler) = self.profiler.clone() {
            let started = std::time::Instant::now();
            let result = (entry.handler)(self, engine);
            profiler.record_syscall(hash, started.elapsed());
            result
        } else {
            (entry.handler)(self, engine)
        }
    }
}

impl InteropHost for ApplicationEngine {
    fn invoke_syscall(&mut self, engine: &mut ExecutionEngine, hash: u32) -> VmResult<()> {
        if let Some(entry) = self.interop_handlers.get(hash) {
            self.invoke_syscall_entry(engine, hash, entry)
        } else {
            Err(VmError::InteropService {
                service: format!("0x{hash:08x}"),
                error: "Interop handler not registered".to_string(),
            })
        }
    }

    #[inline]
    fn try_invoke_fast_syscall(
        &mut self,
        engine: &mut ExecutionEngine,
        hash: u32,
    ) -> Option<VmResult<()>> {
        let entry = self.interop_handlers.get(hash)?;
        Some(self.invoke_syscall_entry(engine, hash, entry))
    }

    #[inline]
    fn try_invoke_in_burst_syscall(
        &mut self,
        hash: u32,
        items: &mut Vec<StackItem>,
        limits: &neo_vm::ExecutionEngineLimits,
        invocation_depth: usize,
        ref_count: &mut isize,
        executed: u64,
        max_instructions: u64,
        spent_femto: &mut u64,
        budget_femto: &mut u64,
    ) -> Option<InBurstSyscallOutcome> {
        if self.diagnostic.is_some()
            || self.profiler.is_some()
            || Self::block_tracing_enabled()
            || !self.pending_native_calls.is_empty()
        {
            return None;
        }
        let hashes = burst_syscall_hashes();
        if hash == hashes.contract_call {
            return self.try_in_burst_contract_call(
                hashes,
                items,
                limits,
                invocation_depth,
                ref_count,
                executed,
                max_instructions,
                spent_femto,
                *budget_femto,
            );
        }
        if executed.saturating_add(1) > max_instructions {
            return None;
        }
        if hash == hashes.iterator_next {
            let top = items.last()?;
            let iterator_id = top.as_interface::<IteratorInterop>().ok()?.id();
            let sys_femto =
                self.fixed_syscall_femto(1 << 15, Some(op_code_prices_v1::ITERATOR_NEXT_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let has_next = self.iterator_next_internal(iterator_id).ok()?;
            *items.last_mut().expect("checked non-empty") = StackItem::Boolean(has_next);
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.iterator_value {
            let top = items.last()?;
            let iterator_id = top.as_interface::<IteratorInterop>().ok()?.id();
            let (mut value, bytes_deserialized) =
                self.iterator_value_with_bytes(iterator_id).ok()?;
            let ret_added = match &mut value {
                StackItem::Array(a) => a.preview_activate_fresh_flat_refs()?,
                StackItem::Struct(s) => s.preview_activate_fresh_flat_refs()?,
                StackItem::Map(_) => return None,
                _ => 1isize,
            };
            let post_rc = *ref_count - 1 + ret_added;
            if post_rc > limits.max_stack_size as isize {
                return None;
            }
            let base_femto = self
                .fixed_syscall_femto(1 << 4, Some(op_code_prices_v1::ITERATOR_VALUE_BASE_PRICE))?;
            let dyn_femto: u64 = if self.is_hardfork_enabled(Hardfork::HfHuyao) {
                let dyn_price = op_code_prices_v1::ITERATOR_VALUE_PRICE_PER_REF
                    .checked_mul(ret_added as i64)?
                    .checked_add(
                        op_code_prices_v1::ITERATOR_VALUE_PRICE_PER_BYTE
                            .checked_mul(bytes_deserialized)?,
                    )?
                    .checked_mul(self.exec_fee_factor)?;
                u64::try_from(dyn_price).ok()?
            } else {
                0
            };
            let total_femto = base_femto.checked_add(dyn_femto)?;
            if total_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            match &mut value {
                StackItem::Array(a) => a.commit_activate_fresh_flat_refs(),
                StackItem::Struct(s) => s.commit_activate_fresh_flat_refs(),
                _ => {}
            }
            *items.last_mut().expect("checked non-empty") = value;
            *ref_count = post_rc;
            *spent_femto += total_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_get_context {
            if !self.has_call_flags(CallFlags::READ_STATES)
                || *ref_count >= limits.max_stack_size as isize
            {
                return None;
            }
            let sys_femto = self
                .fixed_syscall_femto(1 << 4, Some(op_code_prices_v1::GET_STORAGE_CONTEXT_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let context = self.storage_get_context().ok()?;
            items.push(context.to_stack_item());
            *ref_count += 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_get_read_only_context {
            if !self.has_call_flags(CallFlags::READ_STATES)
                || *ref_count >= limits.max_stack_size as isize
            {
                return None;
            }
            let sys_femto = self.fixed_syscall_femto(
                1 << 4,
                Some(op_code_prices_v1::GET_READ_ONLY_CONTEXT_PRICE),
            )?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let context = self.storage_get_read_only_context().ok()?;
            items.push(context.to_stack_item());
            *ref_count += 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_as_read_only {
            if !self.has_call_flags(CallFlags::READ_STATES) || items.is_empty() {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 4, Some(op_code_prices_v1::AS_READ_ONLY_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let context = StorageContext::from_stack_item(items.last()?).ok()?;
            *items.last_mut().expect("checked non-empty") = context.as_read_only().to_stack_item();
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_get {
            if !self.has_call_flags(CallFlags::READ_STATES)
                || items.len() < 2
                || crate::env_flags::trace_storage_get_enabled()
            {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 15, Some(op_code_prices_v1::READ_FROM_DISK_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let len = items.len();
            let context = StorageContext::from_stack_item(&items[len - 1]).ok()?;
            let StackItem::ByteString(key_bs) = &items[len - 2] else {
                return None;
            };
            let value = self
                .storage_get_stack_item(&context, key_bs.as_slice())
                .ok()?;
            items.truncate(len - 2);
            items.push(value.unwrap_or(StackItem::Null));
            *ref_count -= 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_put {
            if !self.has_call_flags(CallFlags::WRITE_STATES)
                || items.len() < 3
                || crate::env_flags::trace_storage_put_enabled()
            {
                return None;
            }
            let len = items.len();
            let context = StorageContext::from_stack_item(&items[len - 1]).ok()?;
            if context.is_read_only {
                return None;
            }
            let (StackItem::ByteString(key_bs), StackItem::ByteString(val_bs)) =
                (&items[len - 2], &items[len - 3])
            else {
                return None;
            };
            if key_bs.len() > MAX_STORAGE_KEY_SIZE || val_bs.len() > MAX_STORAGE_VALUE_SIZE {
                return None;
            }
            let flushed = *spent_femto;
            if flushed != 0 {
                let delta = i128::from(flushed);
                self.fee_consumed += delta;
                self.gas_consumed += delta;
                *spent_femto = 0;
                *budget_femto = budget_femto.saturating_sub(flushed);
            }
            let saved_fee = self.fee_consumed;
            let saved_gas = self.gas_consumed;
            if self.add_cpu_fee(1 << 15).is_err()
                || self
                    .storage_put_slice(&context, key_bs.as_slice(), val_bs.as_slice())
                    .is_err()
            {
                self.fee_consumed = saved_fee;
                self.gas_consumed = saved_gas;
                return None;
            }
            let charged = u64::try_from((self.fee_consumed - saved_fee).max(0)).unwrap_or(u64::MAX);
            *budget_femto = budget_femto.saturating_sub(charged);
            items.truncate(len - 3);
            *ref_count -= 3;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_delete {
            if !self.has_call_flags(CallFlags::WRITE_STATES) || items.len() < 2 {
                return None;
            }
            let len = items.len();
            let context = StorageContext::from_stack_item(&items[len - 1]).ok()?;
            if context.is_read_only {
                return None;
            }
            let StackItem::ByteString(key_bs) = &items[len - 2] else {
                return None;
            };
            let flushed = *spent_femto;
            if flushed != 0 {
                let delta = i128::from(flushed);
                self.fee_consumed += delta;
                self.gas_consumed += delta;
                *spent_femto = 0;
                *budget_femto = budget_femto.saturating_sub(flushed);
            }
            let saved_fee = self.fee_consumed;
            let saved_gas = self.gas_consumed;
            if self.add_cpu_fee(1 << 15).is_err()
                || self
                    .storage_delete_slice(&context, key_bs.as_slice())
                    .is_err()
            {
                self.fee_consumed = saved_fee;
                self.gas_consumed = saved_gas;
                return None;
            }
            let charged = u64::try_from((self.fee_consumed - saved_fee).max(0)).unwrap_or(u64::MAX);
            *budget_femto = budget_femto.saturating_sub(charged);
            items.truncate(len - 2);
            *ref_count -= 2;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_find {
            if !self.has_call_flags(CallFlags::READ_STATES) || items.len() < 3 {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 15, Some(op_code_prices_v1::STORAGE_FIND_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let len = items.len();
            let context = StorageContext::from_stack_item(&items[len - 1]).ok()?;
            let StackItem::ByteString(prefix_bs) = &items[len - 2] else {
                return None;
            };
            let StackItem::Integer(opts_int) = &items[len - 3] else {
                return None;
            };
            let opts_u8 = u8::try_from(opts_int.to_i64()?).ok()?;
            let options = FindOptions::from_bits(opts_u8)?;
            options.validate().ok()?;
            let iterator = self
                .storage_find(context, prefix_bs.as_slice().to_vec(), options)
                .ok()?;
            let iterator_id = self.store_storage_iterator(iterator).ok()?;
            let interop = IteratorInterop::new(iterator_id);
            self.track_iterator_token(iterator_id, interop.weak_token());
            items.truncate(len - 3);
            items.push(StackItem::from_interface(interop));
            *ref_count -= 2;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.runtime_get_time {
            if *ref_count >= limits.max_stack_size as isize {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 3, Some(op_code_prices_v1::GET_TIME_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let time = self.get_current_block_time().ok()?;
            let item = match i64::try_from(time) {
                Ok(v) => StackItem::from_int(v),
                Err(_) => StackItem::from_int(num_bigint::BigInt::from(time)),
            };
            items.push(item);
            *ref_count += 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.runtime_get_trigger {
            if *ref_count >= limits.max_stack_size as isize {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 3, Some(op_code_prices_v1::GET_TRIGGER_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            items.push(StackItem::from_int(i64::from(self.trigger_type().bits())));
            *ref_count += 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.runtime_get_executing_script_hash
            || hash == hashes.runtime_get_calling_script_hash
            || hash == hashes.runtime_get_entry_script_hash
        {
            if *ref_count >= limits.max_stack_size as isize {
                return None;
            }
            let (huyao_price, script_hash) = if hash == hashes.runtime_get_executing_script_hash {
                (
                    op_code_prices_v1::CURRENT_SCRIPT_HASH_PRICE,
                    self.current_script_hash(),
                )
            } else if hash == hashes.runtime_get_calling_script_hash {
                (
                    op_code_prices_v1::CALLING_SCRIPT_HASH_PRICE,
                    self.get_calling_script_hash(),
                )
            } else {
                (
                    op_code_prices_v1::ENTRY_SCRIPT_HASH_PRICE,
                    self.entry_script_hash(),
                )
            };
            let sys_femto = self.fixed_syscall_femto(1 << 4, Some(huyao_price))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let item = match script_hash {
                Some(h) => StackItem::ByteString(neo_vm::stack_item::VmBytes::from_slice(
                    h.as_byte_slice().as_slice(),
                )),
                None => StackItem::Null,
            };
            items.push(item);
            *ref_count += 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.runtime_gas_left {
            if *ref_count >= limits.max_stack_size as isize
                || Self::should_trace_block(self.current_block_index())
            {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 4, Some(op_code_prices_v1::GAS_LEFT_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let flushed = (*spent_femto).saturating_add(sys_femto);
            let delta = i128::from(flushed);
            self.fee_consumed += delta;
            self.gas_consumed += delta;
            *spent_femto = 0;
            *budget_femto = budget_femto.saturating_sub(flushed);
            items.push(StackItem::from_int(self.gas_left()));
            *ref_count += 1;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if !self.is_hardfork_enabled(Hardfork::HfFaun)
            || crate::env_flags::trace_storage_get_enabled()
            || crate::env_flags::trace_storage_put_enabled()
        {
            return None;
        }
        if hash == hashes.storage_local_get {
            if !self.has_call_flags(CallFlags::READ_STATES) {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 15, Some(op_code_prices_v1::READ_FROM_DISK_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let StackItem::ByteString(key_bs) = items.last()? else {
                return None;
            };
            let value = self.storage_get_local_stack_item(key_bs.as_slice()).ok()?;
            *items.last_mut().expect("checked non-empty") = value.unwrap_or(StackItem::Null);
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_local_find {
            if !self.has_call_flags(CallFlags::READ_STATES) || items.len() < 2 {
                return None;
            }
            let sys_femto =
                self.fixed_syscall_femto(1 << 15, Some(op_code_prices_v1::STORAGE_FIND_PRICE))?;
            if sys_femto > budget_femto.saturating_sub(*spent_femto) {
                return None;
            }
            let len = items.len();
            let StackItem::ByteString(prefix_bs) = &items[len - 1] else {
                return None;
            };
            let StackItem::Integer(opts_int) = &items[len - 2] else {
                return None;
            };
            let opts_u8 = u8::try_from(opts_int.to_i64()?).ok()?;
            let options = FindOptions::from_bits(opts_u8)?;
            options.validate().ok()?;
            let iterator = self
                .storage_find_local(prefix_bs.as_slice().to_vec(), options)
                .ok()?;
            let iterator_id = self.store_storage_iterator(iterator).ok()?;
            let interop = IteratorInterop::new(iterator_id);
            self.track_iterator_token(iterator_id, interop.weak_token());
            items.truncate(len - 2);
            items.push(StackItem::from_interface(interop));
            *ref_count -= 1;
            *spent_femto += sys_femto;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_local_put {
            if !self.has_call_flags(CallFlags::WRITE_STATES) || items.len() < 2 {
                return None;
            }
            let len = items.len();
            let (StackItem::ByteString(key_bs), StackItem::ByteString(val_bs)) =
                (&items[len - 1], &items[len - 2])
            else {
                return None;
            };
            if key_bs.len() > MAX_STORAGE_KEY_SIZE || val_bs.len() > MAX_STORAGE_VALUE_SIZE {
                return None;
            }
            let flushed = *spent_femto;
            if flushed != 0 {
                let delta = i128::from(flushed);
                self.fee_consumed += delta;
                self.gas_consumed += delta;
                *spent_femto = 0;
                *budget_femto = budget_femto.saturating_sub(flushed);
            }
            let saved_fee = self.fee_consumed;
            let saved_gas = self.gas_consumed;
            if self.add_cpu_fee(1 << 15).is_err()
                || self
                    .storage_put_local_slice(key_bs.as_slice(), val_bs.as_slice())
                    .is_err()
            {
                self.fee_consumed = saved_fee;
                self.gas_consumed = saved_gas;
                return None;
            }
            let charged = u64::try_from((self.fee_consumed - saved_fee).max(0)).unwrap_or(u64::MAX);
            *budget_femto = budget_femto.saturating_sub(charged);
            items.truncate(len - 2);
            *ref_count -= 2;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        if hash == hashes.storage_local_delete {
            if !self.has_call_flags(CallFlags::WRITE_STATES) || items.is_empty() {
                return None;
            }
            let StackItem::ByteString(key_bs) = items.last()? else {
                return None;
            };
            let flushed = *spent_femto;
            if flushed != 0 {
                let delta = i128::from(flushed);
                self.fee_consumed += delta;
                self.gas_consumed += delta;
                *spent_femto = 0;
                *budget_femto = budget_femto.saturating_sub(flushed);
            }
            let saved_fee = self.fee_consumed;
            let saved_gas = self.gas_consumed;
            if self.add_cpu_fee(1 << 15).is_err()
                || self.storage_delete_local_slice(key_bs.as_slice()).is_err()
            {
                self.fee_consumed = saved_fee;
                self.gas_consumed = saved_gas;
                return None;
            }
            let charged = u64::try_from((self.fee_consumed - saved_fee).max(0)).unwrap_or(u64::MAX);
            *budget_femto = budget_femto.saturating_sub(charged);
            items.pop();
            *ref_count -= 1;
            return Some(InBurstSyscallOutcome { instructions: 1 });
        }
        None
    }

    #[inline]
    fn try_invoke_in_burst_packed_contract_call(
        &mut self,
        syscall_hash: u32,
        arg_count: usize,
        call_flags_raw: i64,
        method: &[u8],
        contract_hash: &[u8; 20],
        items: &mut Vec<StackItem>,
        limits: &neo_vm::ExecutionEngineLimits,
        invocation_depth: usize,
        ref_count: &mut isize,
        executed: u64,
        max_instructions: u64,
        prefix_femto: u64,
        spent_femto: &mut u64,
        budget_femto: u64,
    ) -> Option<InBurstSyscallOutcome> {
        if self.diagnostic.is_some()
            || self.profiler.is_some()
            || Self::block_tracing_enabled()
            || !self.pending_native_calls.is_empty()
        {
            return None;
        }
        let hashes = burst_syscall_hashes();
        if syscall_hash != hashes.contract_call {
            return None;
        }
        self.try_in_burst_packed_contract_call_inner(
            hashes,
            arg_count,
            call_flags_raw,
            method,
            contract_hash,
            items,
            limits,
            invocation_depth,
            ref_count,
            executed,
            max_instructions,
            prefix_femto,
            spent_femto,
            budget_femto,
        )
    }
    fn on_context_loaded(
        &mut self,
        engine: &mut ExecutionEngine,
        context: &ExecutionContext,
    ) -> VmResult<()> {
        let stack = engine.invocation_stack();
        let is_internal_call =
            stack.len() >= 2 && stack[stack.len() - 2].shares_evaluation_stack_with(context);
        if !is_internal_call {
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let call_flags = state_arc.lock().call_flags;
            engine.set_call_flags(call_flags);
        }
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.context_loaded(context);
        }
        self.sync_cached_vm_state(engine);
        Ok(())
    }

    #[inline]
    fn on_current_context_loaded(&mut self, engine: &mut ExecutionEngine) -> VmResult<()> {
        let new_call_flags = {
            let stack = engine.invocation_stack();
            let Some(context) = stack.last() else {
                self.sync_cached_vm_state(engine);
                return Ok(());
            };
            let is_internal_call =
                stack.len() >= 2 && stack[stack.len() - 2].shares_evaluation_stack_with(context);
            if is_internal_call {
                None
            } else {
                let state_arc = context
                    .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
                let call_flags = state_arc.lock().call_flags;
                Some(call_flags)
            }
        };
        if let Some(call_flags) = new_call_flags {
            engine.set_call_flags(call_flags);
        }
        if let Some(diagnostic) = self.diagnostic.as_mut()
            && let Some(context) = engine.current_context()
        {
            diagnostic.context_loaded(context);
        }
        self.sync_cached_vm_state(engine);
        Ok(())
    }

    #[inline]
    fn prepare_fast_gas(&mut self, _engine: &ExecutionEngine) -> Option<neo_vm::FastGasPlan> {
        if self.diagnostic.is_some()
            || self.profiler.is_some()
            || Self::block_tracing_enabled()
            || self.fee_consumed > self.fee_amount
        {
            return None;
        }
        let opcode_femto = self.fast_opcode_femto_table()?;
        let remaining = self.fee_amount - self.fee_consumed;
        let budget_femto = if remaining >= i128::from(u64::MAX) {
            u64::MAX
        } else if remaining <= 0 {
            0
        } else {
            remaining as u64
        };
        Some(neo_vm::FastGasPlan {
            opcode_femto,
            budget_femto,
            exec_fee_factor: self.exec_fee_factor.max(0) as u64,
            use_dynamic_pricing: self.use_dynamic_pricing,
            whitelisted: false,
        })
    }

    #[inline]
    fn commit_fast_gas(&mut self, spent_femto: u64) {
        let delta = i128::from(spent_femto);
        self.fee_consumed += delta;
        self.gas_consumed += delta;
    }
    fn on_context_unloaded(
        &mut self,
        engine: &mut ExecutionEngine,
        context: &ExecutionContext,
    ) -> VmResult<()> {
        // Internal CALL/CALL_L/CALLA/_initialize clones share their EvaluationStack
        // and ExecutionContextState with their caller. Their RET cannot change the
        // current contract, snapshot, call flags or fee-whitelist state, so avoid
        // repeating the cross-contract refresh on this hot path. Cross-contract
        // calls (including dynamic self-calls, which share `Arc<Script>`) allocate a
        // fresh EvaluationStack and must run the full unload path below.
        let popped_to_native_callback = self
            .native_callback_depths
            .last()
            .copied()
            .is_some_and(|depth| engine.invocation_stack().len() == depth);
        if popped_to_native_callback {
            self.native_callback_depths.pop();
        }
        let is_cross_contract_unload = engine
            .current_context()
            .is_none_or(|current_ctx| !current_ctx.shares_evaluation_stack_with(context));
        if !is_cross_contract_unload {
            if let Some(diagnostic) = self.diagnostic.as_mut() {
                diagnostic.context_unloaded(context);
            }
            self.finish_pending_native_completion(engine)?;
            if popped_to_native_callback
                && let Some(exception) = engine.uncaught_exception().cloned()
            {
                return Err(neo_vm::VmError::UnhandledException(exception));
            }
            return Ok(());
        }

        // DEADLOCK FIX: When CALL creates a callee context via clone_with_position,
        // caller and callee share the same `states: Arc<RwLock<HashMap>>`. Looking up
        // the same TypeId (ExecutionContextState) returns the same Arc<Mutex<T>>.
        // Holding the callee's lock while trying to lock the caller's state is a
        // same-thread reentrant lock on a non-reentrant parking_lot::Mutex → deadlock.
        //
        // Fix: extract all needed values from the callee state, drop the lock, THEN
        // acquire the caller state lock.
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        // Phase 1: Extract values under a short-lived lock. Do not reset the
        // shared state yet: same-script unloads (for example `_initialize`
        // frames cloned from the real contract method) reuse the same
        // ExecutionContextState, and clearing `is_dynamic_call` here would make
        // the later cross-contract unload lose the null sentinel it needs to
        // push for void dynamic calls.
        let (snapshot_cache, owns_snapshot_overlay, notification_count, is_dynamic_call) = {
            let mut state = state_arc.lock();
            let owns_overlay = state.owns_snapshot_overlay;
            let snapshot = if owns_overlay {
                state.owns_snapshot_overlay = false;
                state.snapshot_cache.take()
            } else {
                None
            };
            let notif_count = state.notification_count;
            let dynamic_call = state.is_dynamic_call;
            if is_cross_contract_unload {
                state.notification_count = 0;
                state.is_dynamic_call = false;
            }
            (snapshot, owns_overlay, notif_count, dynamic_call)
        };
        // Phase 2: Commit snapshot and propagate state to caller.
        if is_cross_contract_unload {
            if engine.uncaught_exception().is_none() {
                if owns_snapshot_overlay && let Some(mut snapshot) = snapshot_cache {
                    self.clear_overlay_read_tracking(Arc::as_ptr(&snapshot) as usize);
                    // Commit errors must not be swallowed: continuing as if
                    // the callee's state changes were persisted would make
                    // the engine's visible state diverge from storage. The
                    // failed call faults the engine like any other host
                    // failure (review §4.2).
                    snapshot.commit_and_drain().map_err(|error| {
                        VmError::invalid_operation_msg(format!(
                            "cross-contract snapshot commit failed: {error}"
                        ))
                    })?;
                    if self.recycled_overlays.len() < 8
                        && let Some(overlay) = Arc::get_mut(&mut snapshot)
                        && overlay.detach_child_for_reuse()
                    {
                        self.recycled_overlays.push(snapshot);
                    }
                }
                if let Some(current_ctx) = engine.current_context() {
                    let current_state_arc = current_ctx
                        .get_state_with_factory::<ExecutionContextState, _>(
                            ExecutionContextState::new,
                        );
                    let mut current_state = current_state_arc.lock();
                    current_state.notification_count = current_state
                        .notification_count
                        .saturating_add(notification_count);
                    if is_dynamic_call {
                        let return_count = context.evaluation_stack().len();
                        match return_count {
                            0 => {
                                engine.push(StackItem::null())?;
                            }
                            1 => {
                                // Single return value is already on the evaluation stack and will be
                                // propagated by the VM according to the configured return count.
                            }
                            _ => {
                                return Err(VmError::invalid_operation_msg(
                                    "Multiple return values are not allowed in cross-contract calls.",
                                ));
                            }
                        }
                    }
                }
            } else {
                if notification_count > 0 {
                    if notification_count >= self.notifications.len() {
                        self.notifications.clear();
                    } else {
                        let retain = self.notifications.len() - notification_count;
                        self.notifications.truncate(retain);
                    }
                }
                self.contracts
                    .retain(|hash| self.native_registry.is_native(hash));
                self.contract_query_results.clear();
                self.native_blocked_accounts.clear();
                self.current_contract_id_cache.set(None);
                self.stateless_burst.invalidate_policy();
                if owns_snapshot_overlay && let Some(mut snapshot) = snapshot_cache {
                    self.clear_overlay_read_tracking(Arc::as_ptr(&snapshot) as usize);
                    if self.recycled_overlays.len() < 8
                        && let Some(overlay) = Arc::get_mut(&mut snapshot)
                        && overlay.detach_child_for_reuse()
                    {
                        self.recycled_overlays.push(snapshot);
                    }
                }
            }
        }
        self.refresh_context_tracking_with_vm(engine)
            .map_err(|e| VmError::invalid_operation_msg(e.to_string()))?;
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.context_unloaded(context);
        }
        engine.set_call_flags(self.call_flags);
        self.finish_pending_native_completion(engine)?;
        if popped_to_native_callback && let Some(exception) = engine.uncaught_exception().cloned() {
            return Err(neo_vm::VmError::UnhandledException(exception));
        }
        Ok(())
    }

    #[inline]
    fn pre_execute_instruction(
        &mut self,
        engine: &mut ExecutionEngine,
        instruction: &Instruction,
    ) -> VmResult<()> {
        if !self.use_dynamic_pricing {
            let opcode_price = Self::get_opcode_price(instruction.opcode.byte());
            if opcode_price > 0 {
                // C# `AddFee(_execFeeFactor * OpCodePriceTable[op], false)`.
                self.add_cpu_fee(opcode_price)
                    .map_err(map_core_error_to_vm_error)?;
            }
        }
        if let Some(profiler) = self.profiler.as_ref() {
            profiler.record_opcode(instruction.opcode.byte());
        }
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.pre_execute_instruction_with_engine(engine, instruction);
        }
        Ok(())
    }
    #[inline]
    fn needs_post_execute(&self) -> bool {
        self.use_dynamic_pricing || self.diagnostic.is_some()
    }
    #[inline]
    fn post_execute_instruction(
        &mut self,
        engine: &mut ExecutionEngine,
        instruction: Option<&Instruction>,
        run_stats: &neo_vm::run_stats::RunStats,
    ) -> VmResult<()> {
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            // C# `ApplicationEngine.PostExecuteInstruction` reports the
            // implicit RET to the diagnostic when there is no current
            // instruction.
            diagnostic.post_execute_instruction_with_engine(
                engine,
                instruction.unwrap_or(&Instruction::ret()),
            );
        }
        if self.use_dynamic_pricing {
            // C# charges the instruction from the `RunStats` collected while it
            // executed; the implicit RET has no instruction and costs nothing.
            let price = instruction.map_or(0, |instruction| {
                self.opcode_v1(self.exec_fee_factor, instruction.opcode.byte(), run_stats)
            });
            self.add_femto_gas(price, true)
                .map_err(map_core_error_to_vm_error)?;
        }
        Ok(())
    }
    /// Handles CALLT opcode - calls a contract method via method token.
    ///
    /// Matches C# `ApplicationEngine.OnCallT` / `CallContractInternal(hash, …)`
    /// exception text so CATCH / fault bytes stay protocol-compatible.
    fn on_callt(&mut self, engine: &mut ExecutionEngine, token_id: u16) -> VmResult<()> {
        // C# ValidateCallFlags(ReadStates | AllowCall): message uses *current* flags.
        let required_flags = CallFlags::READ_STATES | CallFlags::ALLOW_CALL;
        let current_flags = self.get_current_call_flags()?;
        if !current_flags.contains(required_flags) {
            return Err(VmError::catchable_exception_msg(format!(
                "Cannot call this SYSCALL with the flag {current_flags:?}."
            )));
        }
        let context = engine
            .current_context()
            .ok_or_else(|| VmError::catchable_exception_msg(""))?;
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        let contract = {
            let state = state_arc.lock();
            state.contract.clone()
        };
        // C#: contract null OR tokenId >= Tokens.Length → empty InvalidOperationException.
        let Some(contract) = contract else {
            return Err(VmError::catchable_exception_msg(""));
        };
        let token_idx = token_id as usize;
        if token_idx >= contract.nef.tokens.len() {
            return Err(VmError::catchable_exception_msg(""));
        }
        let token = &contract.nef.tokens[token_idx];
        let stack_count = context.evaluation_stack().len();
        if (token.parameters_count as usize) > stack_count {
            return Err(VmError::catchable_exception_msg(""));
        }
        let token_hash = token.hash;
        let token_method = token.method.clone();
        let token_parameters_count = token.parameters_count;
        let token_call_flags = token.call_flags;
        let token_has_return_value = token.has_return_value;
        let mut args = Vec::with_capacity(token_parameters_count as usize);
        for _ in 0..token_parameters_count {
            args.push(engine.pop()?);
        }
        // C# CallContractInternal(UInt160, …): missing contract / method messages.
        let target_contract = match self.fetch_contract(&token_hash) {
            Ok(contract) => contract,
            Err(Error::NotFound { .. }) => {
                // C# v3.11.2: disk-read fee is charged before the existence error.
                self.add_contract_call_fee(None)
                    .map_err(map_core_error_to_vm_error)?;
                return Err(VmError::catchable_exception_msg(format!(
                    "Called Contract Does Not Exist: {token_hash}"
                )));
            }
            Err(err) => {
                return Err(VmError::catchable_exception_msg(err.to_string()));
            }
        };
        self.add_contract_call_fee(Some(&target_contract))
            .map_err(map_core_error_to_vm_error)?;
        let method = target_contract
            .manifest
            .abi
            .get_method_ref(&token_method, token_parameters_count as usize)
            .ok_or_else(|| {
                VmError::catchable_exception_msg(format!(
                    "Method \"{token_method}\" with {token_parameters_count} parameter(s) doesn't exist in the contract {token_hash}."
                ))
            })?;
        self.call_contract_internal_with_vm(
            engine,
            &target_contract,
            method,
            token_call_flags,
            token_has_return_value,
            args,
            None,
            false,
        )
        .map_err(|e| match e {
            Error::InvalidOperation { message } => VmError::catchable_exception_msg(message),
            other => VmError::catchable_exception_msg(other.to_string()),
        })?;
        Ok(())
    }
}

impl ApplicationEngine {
    /// Completes (pops native args and pushes return value) or discards a deferred
    /// native call once execution unwinds back to its `native_frame_depth`.
    fn finish_pending_native_completion(&mut self, engine: &mut ExecutionEngine) -> VmResult<()> {
        let depth = engine.invocation_stack().len();
        if engine.uncaught_exception().is_some() {
            while self
                .pending_native_completions
                .last()
                .is_some_and(|completion| completion.native_frame_depth >= depth)
            {
                self.pending_native_completions.pop();
            }
            return Ok(());
        }
        if let Some(completion) = self
            .pending_native_completions
            .pop_if(|completion| completion.native_frame_depth == depth)
        {
            for _ in 0..completion.arg_count {
                engine.pop()?;
            }
            if let Some(return_item) = completion.return_item {
                engine.push(return_item)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod burst_security_tests {
    use super::*;
    use crate::application_engine::TEST_MODE_GAS;
    use crate::native::StdLib;
    use crate::native::composition::default_native_services;
    use neo_primitives::{Hardfork, TriggerType};
    use neo_protocol::ProtocolSettings;
    use neo_storage::persistence::PersistenceDataCache;
    use neo_vm::{OpCode, ScriptBuilder, VmState};

    const HUYAO_HEIGHT: u32 = 2;

    fn run_script(script: Vec<u8>) -> ApplicationEngine {
        run_parity_engine(
            script,
            HUYAO_HEIGHT + 1,
            TEST_MODE_GAS,
            Default::default(),
            false,
        )
    }

    #[test]
    fn cyclic_args_array_stdlib_serialize_faults_without_deadlock() {
        // Build `a = [a]` and pass `a` itself as the `args` array to `StdLib.serialize`.
        let mut sb = ScriptBuilder::new();
        sb.emit_opcode(OpCode::NEWARRAY0);
        sb.emit_opcode(OpCode::DUP);
        sb.emit_opcode(OpCode::DUP);
        sb.emit_opcode(OpCode::APPEND);
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push(b"serialize");
        sb.emit_push(&StdLib::new().hash().as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::RET);

        let engine = run_script(sb.to_array());
        assert_eq!(engine.state(), VmState::FAULT);
    }

    #[test]
    fn stdlib_memory_compare_and_strlen_enforce_max_input_length_in_burst() {
        let stdlib_hash = StdLib::new().hash();

        // 1024-byte inputs succeed via in-burst StdLib.memoryCompare and StdLib.strLen.
        {
            let mut sb = ScriptBuilder::new();
            let buf = vec![b'a'; 1024];
            sb.emit_push(&buf);
            sb.emit_push(&buf);
            sb.emit_push_int(2);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
            sb.emit_push(b"memoryCompare");
            sb.emit_push(&stdlib_hash.as_bytes());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::RET);

            let engine = run_script(sb.to_array());
            assert_eq!(engine.state(), VmState::HALT);
            assert_eq!(
                engine.result_stack().peek(0).unwrap().as_int().unwrap(),
                num_bigint::BigInt::from(0)
            );
        }
        {
            let mut sb = ScriptBuilder::new();
            let buf = vec![b'a'; 1024];
            sb.emit_push(&buf);
            sb.emit_push_int(1);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
            sb.emit_push(b"strLen");
            sb.emit_push(&stdlib_hash.as_bytes());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::RET);

            let engine = run_script(sb.to_array());
            assert_eq!(engine.state(), VmState::HALT);
            assert_eq!(
                engine.result_stack().peek(0).unwrap().as_int().unwrap(),
                num_bigint::BigInt::from(1024)
            );
        }

        // 1025-byte inputs exceed StdLib.MaxInputLength (1024) and must FAULT,
        // matching Neo C# v3.11.6 (`StdLib.cs:30, 220, 266`).
        {
            let mut sb = ScriptBuilder::new();
            let buf = vec![b'a'; 1025];
            sb.emit_push(&buf);
            sb.emit_push(&buf);
            sb.emit_push_int(2);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
            sb.emit_push(b"memoryCompare");
            sb.emit_push(&stdlib_hash.as_bytes());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::RET);

            let engine = run_script(sb.to_array());
            assert_eq!(engine.state(), VmState::FAULT);
        }
        {
            let mut sb = ScriptBuilder::new();
            let buf = vec![b'a'; 1025];
            sb.emit_push(&buf);
            sb.emit_push_int(1);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
            sb.emit_push(b"strLen");
            sb.emit_push(&stdlib_hash.as_bytes());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::RET);

            let engine = run_script(sb.to_array());
            assert_eq!(engine.state(), VmState::FAULT);
        }
    }

    #[derive(Debug)]
    struct CanonicalForceDiagnostic;

    impl crate::diagnostic::Diagnostic for CanonicalForceDiagnostic {
        fn initialized(&mut self, _engine: &mut ApplicationEngine) {}
        fn disposed(&mut self) {}
        fn context_loaded(&mut self, _context: &neo_vm::ExecutionContext) {}
        fn context_unloaded(&mut self, _context: &neo_vm::ExecutionContext) {}
        fn pre_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
        fn post_execute_instruction(&mut self, _instruction: &neo_vm::Instruction) {}
    }

    fn run_parity_engine(
        script: Vec<u8>,
        height: u32,
        gas_limit: i64,
        limits: neo_vm::ExecutionEngineLimits,
        force_canonical: bool,
    ) -> ApplicationEngine {
        use crate::native::PolicyContract;
        use neo_protocol::payloads::{Block, Header};
        use neo_storage::{StorageItem, StorageKey};

        let mut settings = ProtocolSettings::default();
        settings.hardforks.clear();
        let snapshot = Arc::new(PersistenceDataCache::new(false));
        for hf in Hardfork::ALL
            .into_iter()
            .filter(Hardfork::is_config_managed)
        {
            let activation = if hf == Hardfork::HfHuyao {
                HUYAO_HEIGHT
            } else {
                0
            };
            settings.hardforks.insert(hf, activation);
            // After the activation block the engine resolves configuration
            // forks through the heights copied to Policy during OnPersist.
            if height > HUYAO_HEIGHT {
                snapshot.add(
                    StorageKey::from_prefix_and_suffix(
                        PolicyContract::ID,
                        PolicyContract::PREFIX_HARDFORK,
                        hf.raw_name().as_bytes(),
                    ),
                    StorageItem::from_bytes(
                        num_bigint::BigInt::from(activation).to_signed_bytes_le(),
                    ),
                );
            }
        }
        use crate::native::{ContractManagement, CryptoLib};
        let stdlib = StdLib::new();
        let cryptolib = CryptoLib::new();
        for (hash, state) in [
            (
                stdlib.hash(),
                stdlib.contract_state_with(&|hf, h| settings.is_hardfork_enabled(hf, h), height),
            ),
            (
                cryptolib.hash(),
                cryptolib.contract_state_with(&|hf, h| settings.is_hardfork_enabled(hf, h), height),
            ),
        ] {
            if let Some(state) = state {
                let bytes = neo_vm::BinarySerializer::serialize_stack_value(
                    &state.to_stack_value(),
                    &neo_vm::ExecutionEngineLimits::default(),
                )
                .expect("serialize native contract state");
                snapshot.add(
                    StorageKey::new(
                        ContractManagement::ID,
                        ContractManagement::contract_storage_key(&hash),
                    ),
                    StorageItem::from_bytes(bytes),
                );
            }
        }
        let mut header = Header::new();
        header.set_index(height);
        let block = Block::from_parts(header, Vec::new());
        let diagnostic: Option<Box<dyn crate::diagnostic::Diagnostic>> = if force_canonical {
            Some(Box::new(CanonicalForceDiagnostic))
        } else {
            None
        };
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            snapshot,
            Some(block),
            settings,
            gas_limit,
            diagnostic,
            default_native_services(),
        )
        .expect("engine");
        assert_eq!(
            engine.is_hardfork_enabled(Hardfork::HfHuyao),
            height >= HUYAO_HEIGHT
        );
        engine.set_execution_limits(limits);
        engine
            .load_script_with_state(script, -1, 0, |state| {
                state.call_flags = CallFlags::ALL;
            })
            .expect("load script");
        let _ = engine.execute();
        engine
    }

    fn assert_burst_parity(script: Vec<u8>, gas_limit: i64, limits: neo_vm::ExecutionEngineLimits) {
        for height in HUYAO_HEIGHT - 1..=HUYAO_HEIGHT + 1 {
            let fast = run_parity_engine(script.clone(), height, gas_limit, limits, false);
            let canon = run_parity_engine(script.clone(), height, gas_limit, limits, true);
            assert_eq!(
                fast.state(),
                canon.state(),
                "vm_state mismatch (height={height}, gas_limit={gas_limit}, limits={limits:?})"
            );
            assert_eq!(
                fast.instructions_executed(),
                canon.instructions_executed(),
                "instruction count (height={height}, gas={gas_limit}, limits={limits:?})"
            );
            assert_eq!(
                fast.fault_exception(),
                canon.fault_exception(),
                "fault (height={height}, gas={gas_limit}, limits={limits:?})"
            );
            assert_eq!(
                fast.fee_consumed_femto(),
                canon.fee_consumed_femto(),
                "fee_consumed_femto mismatch (height={height}, gas_limit={gas_limit}, limits={limits:?})"
            );
            assert_eq!(
                fast.gas_consumed(),
                canon.gas_consumed(),
                "gas_consumed mismatch (height={height})"
            );
            let fast_stack: Vec<_> = fast.result_stack().iter().cloned().collect();
            let canon_stack: Vec<_> = canon.result_stack().iter().cloned().collect();
            assert_eq!(
                fast_stack, canon_stack,
                "result_stack mismatch (height={height})"
            );
        }
    }

    #[test]
    fn integer_loop_matches_canonical_on_gas_and_execution_boundaries() {
        // Sum 0..41 using an integer loop with a forward guard and a back edge.
        let mut sb = ScriptBuilder::new();
        sb.emit_instruction(OpCode::INITSLOT, &[2, 0]);
        for op in [OpCode::PUSH0, OpCode::STLOC0, OpCode::PUSH0, OpCode::STLOC1] {
            sb.emit_opcode(op);
        }
        let start = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC0);
        sb.emit_push_int(41);
        let guard = sb.len();
        sb.emit_instruction(OpCode::JMPGE_L, &[0; 4]);
        for op in [
            OpCode::LDLOC1,
            OpCode::LDLOC0,
            OpCode::ADD,
            OpCode::STLOC1,
            OpCode::LDLOC0,
            OpCode::INC,
            OpCode::STLOC0,
        ] {
            sb.emit_opcode(op);
        }
        sb.emit_jump(OpCode::JMP_L, start - sb.len() as i32)
            .unwrap();
        let exit = sb.len() as i32;
        sb.emit_opcode(OpCode::LDLOC1);
        sb.emit_opcode(OpCode::RET);
        let mut script = sb.to_array();
        script[guard + 1..guard + 5].copy_from_slice(&(exit - guard as i32).to_le_bytes());

        let limits = neo_vm::ExecutionEngineLimits::default();
        for height in [HUYAO_HEIGHT - 1, HUYAO_HEIGHT] {
            let reference = run_parity_engine(script.clone(), height, TEST_MODE_GAS, limits, true);
            assert_eq!(reference.state(), VmState::HALT);
            assert_eq!(
                reference.result_stack().peek(0).unwrap().as_int().unwrap(),
                820.into()
            );
            let cost = reference.fee_consumed();
            for gas in [cost / 2, cost - 1, cost, cost + 1] {
                assert_burst_parity(script.clone(), gas, limits);
            }
        }
        // Five setup instructions, 41 iterations of 11 instructions and five to exit.
        for max_instructions in [5, 49, 50, 455, 456, 460, 461, 462] {
            assert_burst_parity(
                script.clone(),
                TEST_MODE_GAS,
                neo_vm::ExecutionEngineLimits {
                    max_instructions,
                    ..limits
                },
            );
        }
        for max_stack_size in [3, 4, 5] {
            assert_burst_parity(
                script.clone(),
                TEST_MODE_GAS,
                neo_vm::ExecutionEngineLimits {
                    max_stack_size,
                    ..limits
                },
            );
        }
    }

    #[test]
    fn strlen_switches_from_graphemes_to_codepoints_at_huyao() {
        let mut sb = ScriptBuilder::new();
        sb.emit_push("e\u{301}".as_bytes());
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(i64::from(CallFlags::ALL.bits()));
        sb.emit_push(b"strLen");
        sb.emit_push(&StdLib::new().hash().as_bytes());
        sb.emit_syscall("System.Contract.Call").unwrap();
        sb.emit_opcode(OpCode::RET);
        let script = sb.to_array();
        for height in HUYAO_HEIGHT - 1..=HUYAO_HEIGHT + 1 {
            let fast = run_parity_engine(
                script.clone(),
                height,
                TEST_MODE_GAS,
                Default::default(),
                false,
            );
            let canonical = run_parity_engine(
                script.clone(),
                height,
                TEST_MODE_GAS,
                Default::default(),
                true,
            );
            assert_eq!(fast.state(), VmState::HALT, "{:?}", fast.fault_exception());
            assert_eq!(canonical.state(), VmState::HALT);
            let expected = if height < HUYAO_HEIGHT { 1 } else { 2 };
            for engine in [&fast, &canonical] {
                assert_eq!(
                    engine.result_stack().peek(0).unwrap().as_int().unwrap(),
                    num_bigint::BigInt::from(expected)
                );
            }
            assert_eq!(fast.fee_consumed_femto(), canonical.fee_consumed_femto());
            assert_eq!(
                fast.stateless_burst.stdlib_invocations,
                u32::from(height >= HUYAO_HEIGHT)
            );
            assert_eq!(canonical.stateless_burst.stdlib_invocations, 0);
        }
    }

    #[test]
    fn fused_pack_contract_call_matches_canonical_exact_gas_stack_and_limits() {
        use crate::native::CryptoLib;

        let stdlib = StdLib::new().hash();
        let cryptolib = CryptoLib::new().hash();
        let all_flags = i64::from(CallFlags::ALL.bits());

        // 1. Serialize unique flat array + deserialize + SIZE, plus shared DUP array serialize,
        //    plus memoryCompare argument ordering (`"a" < "b"` -> -1, `"b" > "a"` -> 1),
        //    plus strLen, sha256, ripemd160, keccak256, and verifyWithECDsa (4 args).
        let mut sb = ScriptBuilder::new();
        sb.emit_push(b"\x01\x02\x03\x04\x05\x06\x07\x08");
        sb.emit_push_int(42);
        sb.emit_push(b"neo-rs-bench");
        sb.emit_push_int(7);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        // DUP so first serialize has stack_references == 2, then second has stack_references == 1.
        sb.emit_opcode(OpCode::DUP);
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"serialize");
        sb.emit_push(&stdlib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"deserialize");
        sb.emit_push(&stdlib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::SIZE);
        sb.emit_opcode(OpCode::SWAP);
        // Serialize remaining unique reference (`stack_references == 1`).
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"serialize");
        sb.emit_push(&stdlib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::SIZE);
        sb.emit_opcode(OpCode::ADD);
        // memoryCompare("aaa", "bbb") == -1 (note reverse push for PACK)
        sb.emit_push(b"bbb");
        sb.emit_push(b"aaa");
        sb.emit_push_int(2);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"memoryCompare");
        sb.emit_push(&stdlib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::ADD);
        // CryptoLib.sha256 + ripemd160 + keccak256
        sb.emit_push(b"hello-neo");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"sha256");
        sb.emit_push(&cryptolib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"ripemd160");
        sb.emit_push(&cryptolib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_push_int(1);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"keccak256");
        sb.emit_push(&cryptolib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::SIZE);
        sb.emit_opcode(OpCode::ADD);
        // CryptoLib.verifyWithECDsa with a valid P-256 signature (4 args).
        let privkey = [0x11u8; 32];
        let pubkey = neo_cryptography::Secp256r1Crypto::derive_public_key(&privkey).expect("pk");
        let msg = b"packed-call-parity-test";
        let sig = neo_cryptography::Secp256r1Crypto::sign(msg, &privkey).expect("sig");
        sb.emit_push_int(i64::from(
            neo_cryptography::NamedCurveHash::Secp256r1SHA256.to_byte(),
        ));
        sb.emit_push(&sig);
        sb.emit_push(&pubkey);
        sb.emit_push(msg);
        sb.emit_push_int(4);
        sb.emit_opcode(OpCode::PACK);
        sb.emit_push_int(all_flags);
        sb.emit_push(b"verifyWithECDsa");
        sb.emit_push(&cryptolib.as_bytes());
        sb.emit_syscall("System.Contract.Call").expect("syscall");
        sb.emit_opcode(OpCode::ASSERT);
        sb.emit_opcode(OpCode::RET);

        let script = sb.to_array();
        assert_eq!(
            run_parity_engine(
                script.clone(),
                HUYAO_HEIGHT,
                TEST_MODE_GAS,
                Default::default(),
                false,
            )
            .state(),
            VmState::HALT
        );
        assert_burst_parity(
            script.clone(),
            TEST_MODE_GAS,
            neo_vm::ExecutionEngineLimits::default(),
        );

        // 2. Verify tight `max_instructions`, `max_stack_size`, and `max_item_size` boundaries.
        for max_insns in [10, 11, 12, 13, 14, 15, 16, 17, 24, 25, 32] {
            assert_burst_parity(
                script.clone(),
                TEST_MODE_GAS,
                neo_vm::ExecutionEngineLimits {
                    max_instructions: max_insns,
                    ..Default::default()
                },
            );
        }
        for max_stack in [8, 10, 12, 16] {
            assert_burst_parity(
                script.clone(),
                TEST_MODE_GAS,
                neo_vm::ExecutionEngineLimits {
                    max_stack_size: max_stack,
                    ..Default::default()
                },
            );
        }
        assert_burst_parity(
            script.clone(),
            TEST_MODE_GAS,
            neo_vm::ExecutionEngineLimits {
                max_item_size: 16,
                ..Default::default()
            },
        );
        // Tight gas budget cutting mid-script must fault with exact same fee.
        assert_burst_parity(script, 100_000, neo_vm::ExecutionEngineLimits::default());
    }
}
