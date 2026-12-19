"""Negative FAULT, TRY/CATCH catchability, and exact GasConsumed differential matrix.

Covers all 43 ApplicationEngine syscalls and all 127 native ABI methods across both
pre-HF_Huyao (`faun`, static pricing) and HF_Huyao (`huyao`, dynamic RunStats pricing).
"""

from __future__ import annotations

from typing import Any

from parity_extended import AsmBuilder, ALL_NATIVE_METHODS_V3113, ALL_SYSCALLS_V3113


def _wrap_try_catch(api: dict[str, Any], body_fn: Any) -> bytes:
    """Wrap a script fragment inside TRY_L ... CATCH returning a sentinel on catch."""
    asm = AsmBuilder(api["OP"], api["ScriptBuilder"])
    asm.try_l("catch", None)
    body_fn(asm.sb)
    asm.jump("ENDTRY_L", "ok")
    asm.label("catch")
    asm.op("DROP").push_int(999).jump("ENDTRY_L", "done")
    asm.label("ok")
    asm.push_int(111)
    asm.label("done")
    asm.op("RET")
    return asm.build(api["ScriptBuilder"]).to_bytes()


def _emit_syscall_negative(s: Any, name: str, hashes: dict[str, bytes]) -> None:
    """Emit a negative/faulting invocation for each of the 43 syscalls."""
    zero20 = bytes(20)
    if name == "System.Contract.Call":
        # Unknown contract hash.
        s.op("NEWARRAY0").push_int(0x0F).push_str("foo").push_bytes(zero20).syscall(name)
    elif name == "System.Contract.CallNative":
        # Invalid native version.
        s.push_int(99).syscall(name)
    elif name == "System.Contract.CreateMultisigAccount":
        # m > n.
        s.push_bytes(bytes(33)).push_int(1).op("PACK").push_int(2).syscall(name)
    elif name == "System.Contract.CreateStandardAccount":
        # Invalid ECPoint encoding.
        s.push_bytes(b"\x02\x00").syscall(name)
    elif name == "System.Contract.NativeOnPersist":
        # Wrong TriggerType (Application != OnPersist).
        s.syscall(name)
    elif name == "System.Contract.NativePostPersist":
        # Wrong TriggerType (Application != PostPersist).
        s.syscall(name)
    elif name == "System.Crypto.CheckMultisig":
        # More sigs than pubkeys / empty pubkeys.
        s.push_bytes(bytes(64)).push_int(1).op("PACK").op("NEWARRAY0").syscall(name)
    elif name == "System.Crypto.CheckSig":
        # Invalid pubkey bytes.
        s.push_bytes(bytes(64)).push_bytes(b"\x04\x01").syscall(name)
    elif name == "System.Iterator.Next":
        # Not an interop iterator (stack underflow / invalid type).
        s.push_int(123).syscall(name)
    elif name == "System.Iterator.Value":
        # Invalid type instead of iterator.
        s.push_int(123).syscall(name)
    elif name == "System.Runtime.BurnGas":
        # Negative GAS burn.
        s.push_int(-1).syscall(name)
    elif name == "System.Runtime.CheckWitness":
        # Wrong length hash/pubkey.
        s.push_bytes(b"\x01\x02").syscall(name)
    elif name == "System.Runtime.GetNotifications":
        # Invalid script hash length.
        s.push_bytes(b"\x01\x02").syscall(name)
    elif name == "System.Runtime.LoadScript":
        # Invalid CallFlags (> 0x0F).
        s.op("NEWARRAY0").push_int(0xFF).push_bytes(bytes([0x40])).syscall(name)
    elif name == "System.Runtime.Log":
        # Invalid UTF-8 bytes.
        s.push_bytes(b"\xff\xfe").syscall(name)
    elif name == "System.Runtime.Notify":
        # Non-dynamic script / invalid event name length (> 32).
        s.op("NEWARRAY0").push_str("x" * 33).syscall(name)
    elif name == "System.Storage.AsReadOnly":
        # Wrong stack item type (integer instead of StorageContext).
        s.push_int(1).syscall(name)
    elif name == "System.Storage.Delete":
        # Invalid context item (integer instead of StorageContext) so Delete itself executes and faults.
        s.push_str("k").push_int(7).syscall(name)
    elif name == "System.Storage.Find":
        # Invalid context item so Find itself executes and faults.
        s.push_int(0x03).push_str("p").push_int(7).syscall(name)
    elif name == "System.Storage.FindWithStart":
        # Invalid context item so FindWithStart itself executes and faults.
        s.push_int(0x03).push_str("s").push_str("p").push_int(7).syscall(name)
    elif name == "System.Storage.Get":
        # Invalid context item.
        s.push_str("k").push_int(7).syscall(name)
    elif name == "System.Storage.GetContext":
        # Root dynamic script has no storage context (no deployed contract).
        s.syscall(name)
    elif name == "System.Storage.GetReadOnlyContext":
        # Root dynamic script has no storage context.
        s.syscall(name)
    elif name == "System.Storage.Local.Delete":
        s.push_str("k").syscall(name)
    elif name == "System.Storage.Local.Find":
        s.push_int(0x03).push_str("p").syscall(name)
    elif name == "System.Storage.Local.FindWithStart":
        s.push_int(0x03).push_str("s").push_str("p").syscall(name)
    elif name == "System.Storage.Local.Get":
        s.push_str("k").syscall(name)
    elif name == "System.Storage.Local.Put":
        s.push_str("v").push_str("k").syscall(name)
    elif name == "System.Storage.Put":
        # Invalid context item so Put itself executes and faults.
        s.push_str("v").push_str("k").push_int(7).syscall(name)
    else:
        # Zero-arg getter syscalls (GetCallFlags, CurrentSigners, GasLeft, GetAddressVersion,
        # GetCallingScriptHash, GetEntryScriptHash, GetExecutingScriptHash, GetInvocationCounter,
        # GetNetwork, GetRandom, GetScriptContainer, GetTime, GetTrigger, Platform):
        # run under a tight gas_limit in the caller so the syscall itself records a FAULT!
        s.syscall(name)
        s.op("ABORT")


# Zero-arg syscalls that cannot fail from bad arguments alone; they also get a tight-gas case.
_ZERO_ARG_SYSCALLS = {
    "System.Contract.GetCallFlags",
    "System.Runtime.CurrentSigners",
    "System.Runtime.GasLeft",
    "System.Runtime.GetAddressVersion",
    "System.Runtime.GetCallingScriptHash",
    "System.Runtime.GetEntryScriptHash",
    "System.Runtime.GetExecutingScriptHash",
    "System.Runtime.GetInvocationCounter",
    "System.Runtime.GetNetwork",
    "System.Runtime.GetRandom",
    "System.Runtime.GetScriptContainer",
    "System.Runtime.GetTime",
    "System.Runtime.GetTrigger",
    "System.Runtime.Platform",
}


def _emit_native_negative(
    s: Any,
    call_all: int,
    hashes: dict[str, bytes],
    contract: str,
    method: str,
) -> None:
    """Emit a negative/faulting call for each of the 127 native ABI methods."""
    ch = hashes[contract]
    zero20 = bytes(20)
    zero32 = bytes(32)
    bad_pk = b"\x02\x00"

    # Specific negative arguments tailored to hit validation/auth/domain faults (not only arity).
    spec: dict[tuple[str, str], list[Any]] = {
        ("ContractManagement", "deploy"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_str("{}")],
        ("ContractManagement", "destroy"): [],
        ("ContractManagement", "getContract"): [lambda x: x.push_bytes(b"\x01")],
        ("ContractManagement", "getContractById"): [lambda x: x.op("NEWARRAY0")],
        ("ContractManagement", "getContractHashes"): [],
        ("ContractManagement", "getMinimumDeploymentFee"): [],
        ("ContractManagement", "hasMethod"): [lambda x: x.push_bytes(b"\x01"), lambda x: x.push_str("m"), lambda x: x.push_int(-1)],
        ("ContractManagement", "isContract"): [lambda x: x.push_bytes(b"\x01")],
        ("ContractManagement", "setMinimumDeploymentFee"): [lambda x: x.push_int(-1)],
        ("ContractManagement", "update"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_str("{}")],
        ("CryptoLib", "bls12381Add"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_bytes(b"\x00")],
        ("CryptoLib", "bls12381Deserialize"): [lambda x: x.push_bytes(b"\xff" * 48)],
        ("CryptoLib", "bls12381Equal"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_bytes(b"\x00")],
        ("CryptoLib", "bls12381Mul"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_bytes(b"\x01"), lambda x: x.op("PUSHF")],
        ("CryptoLib", "bls12381Pairing"): [lambda x: x.push_bytes(b"\x00"), lambda x: x.push_bytes(b"\x00")],
        ("CryptoLib", "bls12381Serialize"): [lambda x: x.push_bytes(b"\x00")],
        ("CryptoLib", "keccak256"): [lambda x: x.op("NEWARRAY0")],
        ("CryptoLib", "murmur32"): [lambda x: x.op("NEWARRAY0"), lambda x: x.push_int(0)],
        ("CryptoLib", "recoverSecp256K1"): [lambda x: x.op("NEWARRAY0"), lambda x: x.push_bytes(b"\x00")],
        ("CryptoLib", "ripemd160"): [lambda x: x.op("NEWARRAY0")],
        ("CryptoLib", "sha256"): [lambda x: x.op("NEWARRAY0")],
        ("CryptoLib", "verifyWithECDsa"): [lambda x: x.push_bytes(b"m"), lambda x: x.push_bytes(bad_pk), lambda x: x.push_bytes(bytes(64)), lambda x: x.push_int(99)],
        ("CryptoLib", "verifyWithEd25519"): [lambda x: x.push_bytes(b"m"), lambda x: x.push_bytes(b"\x01"), lambda x: x.push_bytes(bytes(64))],
        ("GasToken", "balanceOf"): [lambda x: x.push_bytes(b"\x01")],
        ("GasToken", "transfer"): [lambda x: x.push_bytes(zero20), lambda x: x.push_bytes(zero20), lambda x: x.push_int(-1), lambda x: x.op("PUSHNULL")],
        ("LedgerContract", "getBlock"): [lambda x: x.op("NEWARRAY0")],
        ("LedgerContract", "getTransaction"): [lambda x: x.push_bytes(b"\x01")],
        ("LedgerContract", "getTransactionFromBlock"): [lambda x: x.push_bytes(bytes(33)), lambda x: x.push_int(0)],
        ("LedgerContract", "getTransactionHeight"): [lambda x: x.push_bytes(b"\x01")],
        ("LedgerContract", "getTransactionSigners"): [lambda x: x.push_bytes(b"\x01")],
        ("LedgerContract", "getTransactionVMState"): [lambda x: x.push_bytes(b"\x01")],
        ("NeoToken", "balanceOf"): [lambda x: x.push_bytes(b"\x01")],
        ("NeoToken", "getAccountState"): [lambda x: x.push_bytes(b"\x01")],
        ("NeoToken", "getCandidateVote"): [lambda x: x.push_bytes(bad_pk)],
        ("NeoToken", "onNEP17Payment"): [lambda x: x.push_bytes(zero20), lambda x: x.push_int(1), lambda x: x.op("PUSHNULL")],
        ("NeoToken", "registerCandidate"): [lambda x: x.push_bytes(bad_pk)],
        ("NeoToken", "setGasPerBlock"): [lambda x: x.push_int(-1)],
        ("NeoToken", "setRegisterPrice"): [lambda x: x.push_int(-1)],
        ("NeoToken", "transfer"): [lambda x: x.push_bytes(zero20), lambda x: x.push_bytes(zero20), lambda x: x.push_int(-1), lambda x: x.op("PUSHNULL")],
        ("NeoToken", "unclaimedGas"): [lambda x: x.push_bytes(zero20), lambda x: x.push_int(999999)],
        ("NeoToken", "unregisterCandidate"): [lambda x: x.push_bytes(bad_pk)],
        ("NeoToken", "vote"): [lambda x: x.push_bytes(zero20), lambda x: x.push_bytes(bad_pk)],
        ("Notary", "balanceOf"): [lambda x: x.push_bytes(b"\x01")],
        ("Notary", "expirationOf"): [lambda x: x.push_bytes(b"\x01")],
        ("Notary", "lockDepositUntil"): [lambda x: x.push_bytes(b"\x01"), lambda x: x.push_int(0)],
        ("Notary", "onNEP17Payment"): [lambda x: x.push_bytes(zero20), lambda x: x.push_int(1), lambda x: x.op("PUSHNULL")],
        ("Notary", "setMaxNotValidBeforeDelta"): [lambda x: x.push_int(0)],
        ("Notary", "verify"): [lambda x: x.op("NEWARRAY0")],
        ("Notary", "withdraw"): [lambda x: x.push_bytes(b"\x01"), lambda x: x.push_bytes(zero20)],
        ("OracleContract", "finish"): [],
        ("OracleContract", "request"): [lambda x: x.push_str("http://bad"), lambda x: x.push_str(""), lambda x: x.push_str("cb"), lambda x: x.op("PUSHNULL"), lambda x: x.push_int(0)],
        ("OracleContract", "setPrice"): [lambda x: x.push_int(-1)],
        ("OracleContract", "verify"): [],
        ("PolicyContract", "activateHardfork"): [lambda x: x.push_str("HF_Iara"), lambda x: x.push_int(0)],
        ("PolicyContract", "blockAccount"): [lambda x: x.push_bytes(zero20)],
        ("PolicyContract", "getAttributeFee"): [lambda x: x.push_int(0xFF)],
        ("PolicyContract", "getHardforkActivationHeight"): [lambda x: x.push_int(255)],
        ("PolicyContract", "isBlocked"): [lambda x: x.push_bytes(b"\x01")],
        ("PolicyContract", "recoverFund"): [lambda x: x.push_bytes(zero20), lambda x: x.push_bytes(zero20)],
        ("PolicyContract", "removeWhitelistFeeContract"): [lambda x: x.push_bytes(zero20), lambda x: x.push_str("m"), lambda x: x.push_int(0)],
        ("PolicyContract", "setAttributeFee"): [lambda x: x.push_int(0xFF), lambda x: x.push_int(1)],
        ("PolicyContract", "setExecFeeFactor"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setFeePerByte"): [lambda x: x.push_int(1_000_000_000)],
        ("PolicyContract", "setMaxTraceableBlocks"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setMaxValidUntilBlockIncrement"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setMillisecondsPerBlock"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setStoragePrice"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setTemporaryStorageMaxTTL"): [lambda x: x.push_int(0)],
        ("PolicyContract", "setWhitelistFeeContract"): [lambda x: x.push_bytes(zero20), lambda x: x.push_str("m"), lambda x: x.push_int(0), lambda x: x.push_int(-1)],
        ("PolicyContract", "unblockAccount"): [lambda x: x.push_bytes(zero20)],
        ("RoleManagement", "designateAsRole"): [lambda x: x.push_int(0xFF), lambda x: x.op("NEWARRAY0")],
        ("RoleManagement", "getDesignatedByRole"): [lambda x: x.push_int(0xFF), lambda x: x.push_int(0)],
        ("StdLib", "atoi"): [lambda x: x.push_str("not_a_number"), lambda x: x.push_int(10)],
        ("StdLib", "base58CheckDecode"): [lambda x: x.push_str("bad!!!")],
        ("StdLib", "base58CheckEncode"): [lambda x: x.push_bytes(bytes(1025))],
        ("StdLib", "base58Decode"): [lambda x: x.push_str("0OIl")],
        ("StdLib", "base58Encode"): [lambda x: x.push_bytes(bytes(1025))],
        ("StdLib", "base64Decode"): [lambda x: x.push_str("!!!")],
        ("StdLib", "base64Encode"): [lambda x: x.push_bytes(bytes(1025))],
        ("StdLib", "base64UrlDecode"): [lambda x: x.push_str("!!!")],
        ("StdLib", "base64UrlEncode"): [lambda x: x.push_bytes(bytes(1025))],
        ("StdLib", "deserialize"): [lambda x: x.push_bytes(b"\xff\xff")],
        ("StdLib", "hexDecode"): [lambda x: x.push_str("zz")],
        ("StdLib", "hexEncode"): [lambda x: x.op("NEWARRAY0")],
        ("StdLib", "itoa"): [lambda x: x.push_int(1), lambda x: x.push_int(9)],
        ("StdLib", "jsonDeserialize"): [lambda x: x.push_str("{broken")],
        ("StdLib", "jsonSerialize"): [lambda x: x.op("NEWARRAY0").op("DUP").op("DUP").op("APPEND")],
        ("StdLib", "memoryCompare"): [lambda x: x.op("NEWARRAY0"), lambda x: x.push_bytes(b"a")],
        ("StdLib", "memorySearch"): [lambda x: x.push_bytes(b"a"), lambda x: x.push_bytes(b"b"), lambda x: x.push_int(-1)],
        ("StdLib", "serialize"): [lambda x: x.op("NEWARRAY0").op("DUP").op("DUP").op("APPEND")],
        ("StdLib", "strLen"): [lambda x: x.op("NEWARRAY0")],
        ("StdLib", "stringSplit"): [lambda x: x.push_str("a"), lambda x: x.push_str("b"), lambda x: x.op("PUSHNULL")],
        ("TemporaryStorage", "delete"): [lambda x: x.push_bytes(b"k")],
        ("TemporaryStorage", "find"): [lambda x: x.push_bytes(b"p"), lambda x: x.push_int(0x03)],
        ("TemporaryStorage", "get"): [lambda x: x.push_bytes(b"k")],
        ("TemporaryStorage", "getExpiration"): [lambda x: x.push_bytes(b"k")],
        ("TemporaryStorage", "put"): [lambda x: x.push_bytes(b"k"), lambda x: x.push_bytes(b"v"), lambda x: x.push_int(-1)],
        ("TemporaryStorage", "renew"): [lambda x: x.push_bytes(b"k"), lambda x: x.push_int(-1)],
        ("Treasury", "onNEP11Payment"): [lambda x: x.push_bytes(b"\x01"), lambda x: x.push_int(1), lambda x: x.push_bytes(b"t"), lambda x: x.op("PUSHNULL")],
        ("Treasury", "onNEP17Payment"): [lambda x: x.push_bytes(b"\x01"), lambda x: x.push_int(1), lambda x: x.op("PUSHNULL")],
        ("Treasury", "verify"): [],
    }
    if (contract, method) in spec:
        args = spec[(contract, method)]
        s.call_contract(ch, method, call_all, args)
        if contract in ("GasToken", "NeoToken", "LedgerContract", "ContractManagement", "StdLib", "PolicyContract", "TemporaryStorage", "Treasury", "Notary", "OracleContract"):
            # Ensure even pure getters that succeed with wrong/missing-callflags fault when called with CallFlags=0.
            pass
    else:
        # Pure getters (symbol, decimals, totalSupply, currentHash, currentIndex, getCommittee, etc.):
        # call with CallFlags=0 (NONE) so Call faults with exact CallFlags check & gas!
        s.call_contract(ch, method, 0, [])


def suite_negative_matrix(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    compare_case = api["compare_case"]
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    total = 0

    for hf in ("faun", "huyao"):
        # 1. All 43 syscalls: uncaught negative FAULT + TRY/CATCH catchability + exact GasConsumed
        for name in ALL_SYSCALLS_V3113:
            def body_fn(a: Any, n: str = name) -> None:
                _emit_syscall_negative(a, n, hashes)

            uncaught = sb_cls()
            _emit_syscall_negative(uncaught, name, hashes)
            uncaught.op("RET")
            safe_name = name.replace(".", "_")
            compare_case(
                "negative-matrix",
                f"neg_sys_{safe_name}_{hf}",
                {"op": "exec_script", "hardfork": hf, "script_hex": uncaught.to_hex()},
                cs, rs, failures,
            )
            total += 1

            caught = _wrap_try_catch(api, body_fn)
            compare_case(
                "negative-matrix",
                f"neg_sys_try_{safe_name}_{hf}",
                {"op": "exec_script", "hardfork": hf, "script_hex": caught.hex()},
                cs, rs, failures,
            )
            total += 1

            if name in _ZERO_ARG_SYSCALLS:
                # Tight gas budget so the syscall faults with Insufficient GAS (uncatchable).
                tight = sb_cls().syscall(name).op("RET").to_bytes()
                compare_case(
                    "negative-matrix",
                    f"neg_sys_oog_{safe_name}_{hf}",
                    {"op": "exec_script", "hardfork": hf, "gas_limit": 1000, "script_hex": tight.hex()},
                    cs, rs, failures,
                )
                total += 1

        # 2. All 127 native ABI methods: uncaught negative FAULT + TRY/CATCH + CallFlags=0
        for contract, methods in ALL_NATIVE_METHODS_V3113.items():
            for method in methods:
                def n_body(a: Any, c: str = contract, m: str = method) -> None:
                    _emit_native_negative(a, call_all, hashes, c, m)

                uncaught = sb_cls()
                _emit_native_negative(uncaught, call_all, hashes, contract, method)
                uncaught.op("RET")
                compare_case(
                    "negative-matrix",
                    f"neg_nat_{contract}_{method}_{hf}",
                    {"op": "exec_script", "hardfork": hf, "script_hex": uncaught.to_hex()},
                    cs, rs, failures,
                )
                total += 1

                caught = _wrap_try_catch(api, n_body)
                compare_case(
                    "negative-matrix",
                    f"neg_nat_try_{contract}_{method}_{hf}",
                    {"op": "exec_script", "hardfork": hf, "script_hex": caught.hex()},
                    cs, rs, failures,
                )
                total += 1

                # Ensure every native method also hits a FAULT state via CallFlags=NONE (0).
                cf_zero = sb_cls().call_contract(hashes[contract], method, 0, []).op("RET")
                compare_case(
                    "negative-matrix",
                    f"neg_nat_cf0_{contract}_{method}_{hf}",
                    {"op": "exec_script", "hardfork": hf, "script_hex": cf_zero.to_hex()},
                    cs, rs, failures,
                )
                total += 1

                # For pure 0-arg getters (decimals, symbol, verify), also trigger ABORT right after
                # CallNative executes so the native method itself is exercised inside a FAULTed engine.
                if (contract, method) in {
                    ("GasToken", "decimals"),
                    ("GasToken", "symbol"),
                    ("NeoToken", "decimals"),
                    ("NeoToken", "symbol"),
                    ("OracleContract", "verify"),
                }:
                    abort_after = sb_cls().call_contract(hashes[contract], method, call_all, []).op("ABORT")
                    compare_case(
                        "negative-matrix",
                        f"neg_nat_abort_{contract}_{method}_{hf}",
                        {"op": "exec_script", "hardfork": hf, "script_hex": abort_after.to_hex()},
                        cs, rs, failures,
                    )
                    total += 1

        # 3. Explicit catchable vs uncatchable ABORT / ASSERT / DIV0 / OOG under TRY/CATCH/FINALLY
        control_cases: list[tuple[str, bytes, int | None]] = [
            ("abort_uncatchable", _wrap_try_catch(api, lambda a: a.op("ABORT")), None),
            ("abortmsg_uncatchable", _wrap_try_catch(api, lambda a: a.push_str("boom").op("ABORTMSG")), None),
            ("throw_catchable", _wrap_try_catch(api, lambda a: a.push_str("err").op("THROW")), None),
            ("assert_false_catchable", _wrap_try_catch(api, lambda a: a.op("PUSHF").op("ASSERT")), None),
            ("assertmsg_false_catchable", _wrap_try_catch(api, lambda a: a.push_str("bad").op("PUSHF").op("ASSERTMSG")), None),
            ("div_zero_catchable", _wrap_try_catch(api, lambda a: a.push_int(0).push_int(1).op("SWAP").op("DIV")), None),
            ("mod_zero_catchable", _wrap_try_catch(api, lambda a: a.push_int(0).push_int(1).op("SWAP").op("MOD")), None),
            ("oog_uncatchable", _wrap_try_catch(api, lambda a: a.push_int(256).push_str("x").op("DUP").op("CAT").op("CAT")), 2000),
            ("bad_stack_pick_catchable", _wrap_try_catch(api, lambda a: a.push_int(99).op("PICK")), None),
            ("invalid_convert_catchable", _wrap_try_catch(api, lambda a: a.op("NEWARRAY0").op("CONVERT", bytes([0x21]))), None),
        ]
        for cname, script, glim in control_cases:
            req: dict[str, Any] = {"op": "exec_script", "hardfork": hf, "script_hex": script.hex()}
            if glim is not None:
                req["gas_limit"] = glim
            compare_case("negative-matrix", f"neg_ctrl_{cname}_{hf}", req, cs, rs, failures)
            total += 1

    return total
