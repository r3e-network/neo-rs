#!/usr/bin/env python3
"""
Extended parity test builders for the Neo v3.11.6 reference:
  - 196/196 Neo.VM opcodes (including short/long jumps, slots 0..6/indexed, altstack, CALLT)
  - 43/43 ApplicationEngine syscalls + full WitnessCondition boolean algebra
  - Native contract ABI method names across all 12 native contracts
  - system-blocks: NeoSystem production ExecutionMode::Auto, persist_block_batch, StateService MPT
  - header-tx-attrs: verify_header & transaction attributes (OracleResponse, NotaryAssisted, NotValidBefore, HighPriority, Conflicts)
  - verify_protocol_coverage: automated static check asserting 100% opcode/syscall/native-method coverage
"""

from __future__ import annotations

import hashlib
import json
import struct
from collections.abc import Iterator
from typing import Any


COMMITTEE_HEX = [
    "03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
    "02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
    "03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
    "02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
    "024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
    "02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
    "02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
]

# Official C# Neo v3.11.3 opcode operand table: (name, byte, fixed_size, prefix_bytes)
NEO_VM_OPCODES_V3113: list[tuple[str, int, int, int]] = [
    ("PUSHINT8", 0x00, 1, 0), ("PUSHINT16", 0x01, 2, 0), ("PUSHINT32", 0x02, 4, 0),
    ("PUSHINT64", 0x03, 8, 0), ("PUSHINT128", 0x04, 16, 0), ("PUSHINT256", 0x05, 32, 0),
    ("PUSHT", 0x08, 0, 0), ("PUSHF", 0x09, 0, 0), ("PUSHA", 0x0A, 4, 0), ("PUSHNULL", 0x0B, 0, 0),
    ("PUSHDATA1", 0x0C, 0, 1), ("PUSHDATA2", 0x0D, 0, 2), ("PUSHDATA4", 0x0E, 0, 4),
    ("PUSHM1", 0x0F, 0, 0), ("PUSH0", 0x10, 0, 0), ("PUSH1", 0x11, 0, 0), ("PUSH2", 0x12, 0, 0),
    ("PUSH3", 0x13, 0, 0), ("PUSH4", 0x14, 0, 0), ("PUSH5", 0x15, 0, 0), ("PUSH6", 0x16, 0, 0),
    ("PUSH7", 0x17, 0, 0), ("PUSH8", 0x18, 0, 0), ("PUSH9", 0x19, 0, 0), ("PUSH10", 0x1A, 0, 0),
    ("PUSH11", 0x1B, 0, 0), ("PUSH12", 0x1C, 0, 0), ("PUSH13", 0x1D, 0, 0), ("PUSH14", 0x1E, 0, 0),
    ("PUSH15", 0x1F, 0, 0), ("PUSH16", 0x20, 0, 0), ("NOP", 0x21, 0, 0),
    ("JMP", 0x22, 1, 0), ("JMP_L", 0x23, 4, 0), ("JMPIF", 0x24, 1, 0), ("JMPIF_L", 0x25, 4, 0),
    ("JMPIFNOT", 0x26, 1, 0), ("JMPIFNOT_L", 0x27, 4, 0), ("JMPEQ", 0x28, 1, 0), ("JMPEQ_L", 0x29, 4, 0),
    ("JMPNE", 0x2A, 1, 0), ("JMPNE_L", 0x2B, 4, 0), ("JMPGT", 0x2C, 1, 0), ("JMPGT_L", 0x2D, 4, 0),
    ("JMPGE", 0x2E, 1, 0), ("JMPGE_L", 0x2F, 4, 0), ("JMPLT", 0x30, 1, 0), ("JMPLT_L", 0x31, 4, 0),
    ("JMPLE", 0x32, 1, 0), ("JMPLE_L", 0x33, 4, 0), ("CALL", 0x34, 1, 0), ("CALL_L", 0x35, 4, 0),
    ("CALLA", 0x36, 0, 0), ("CALLT", 0x37, 2, 0), ("ABORT", 0x38, 0, 0), ("ASSERT", 0x39, 0, 0),
    ("THROW", 0x3A, 0, 0), ("TRY", 0x3B, 2, 0), ("TRY_L", 0x3C, 8, 0), ("ENDTRY", 0x3D, 1, 0),
    ("ENDTRY_L", 0x3E, 4, 0), ("ENDFINALLY", 0x3F, 0, 0), ("RET", 0x40, 0, 0), ("SYSCALL", 0x41, 4, 0),
    ("DEPTH", 0x43, 0, 0), ("DROP", 0x45, 0, 0), ("NIP", 0x46, 0, 0), ("XDROP", 0x48, 0, 0),
    ("CLEAR", 0x49, 0, 0), ("DUP", 0x4A, 0, 0), ("OVER", 0x4B, 0, 0), ("PICK", 0x4D, 0, 0),
    ("TUCK", 0x4E, 0, 0), ("SWAP", 0x50, 0, 0), ("ROT", 0x51, 0, 0), ("ROLL", 0x52, 0, 0),
    ("REVERSE3", 0x53, 0, 0), ("REVERSE4", 0x54, 0, 0), ("REVERSEN", 0x55, 0, 0),
    ("INITSSLOT", 0x56, 1, 0), ("INITSLOT", 0x57, 2, 0),
    ("LDSFLD0", 0x58, 0, 0), ("LDSFLD1", 0x59, 0, 0), ("LDSFLD2", 0x5A, 0, 0), ("LDSFLD3", 0x5B, 0, 0),
    ("LDSFLD4", 0x5C, 0, 0), ("LDSFLD5", 0x5D, 0, 0), ("LDSFLD6", 0x5E, 0, 0), ("LDSFLD", 0x5F, 1, 0),
    ("STSFLD0", 0x60, 0, 0), ("STSFLD1", 0x61, 0, 0), ("STSFLD2", 0x62, 0, 0), ("STSFLD3", 0x63, 0, 0),
    ("STSFLD4", 0x64, 0, 0), ("STSFLD5", 0x65, 0, 0), ("STSFLD6", 0x66, 0, 0), ("STSFLD", 0x67, 1, 0),
    ("LDLOC0", 0x68, 0, 0), ("LDLOC1", 0x69, 0, 0), ("LDLOC2", 0x6A, 0, 0), ("LDLOC3", 0x6B, 0, 0),
    ("LDLOC4", 0x6C, 0, 0), ("LDLOC5", 0x6D, 0, 0), ("LDLOC6", 0x6E, 0, 0), ("LDLOC", 0x6F, 1, 0),
    ("STLOC0", 0x70, 0, 0), ("STLOC1", 0x71, 0, 0), ("STLOC2", 0x72, 0, 0), ("STLOC3", 0x73, 0, 0),
    ("STLOC4", 0x74, 0, 0), ("STLOC5", 0x75, 0, 0), ("STLOC6", 0x76, 0, 0), ("STLOC", 0x77, 1, 0),
    ("LDARG0", 0x78, 0, 0), ("LDARG1", 0x79, 0, 0), ("LDARG2", 0x7A, 0, 0), ("LDARG3", 0x7B, 0, 0),
    ("LDARG4", 0x7C, 0, 0), ("LDARG5", 0x7D, 0, 0), ("LDARG6", 0x7E, 0, 0), ("LDARG", 0x7F, 1, 0),
    ("STARG0", 0x80, 0, 0), ("STARG1", 0x81, 0, 0), ("STARG2", 0x82, 0, 0), ("STARG3", 0x83, 0, 0),
    ("STARG4", 0x84, 0, 0), ("STARG5", 0x85, 0, 0), ("STARG6", 0x86, 0, 0), ("STARG", 0x87, 1, 0),
    ("NEWBUFFER", 0x88, 0, 0), ("MEMCPY", 0x89, 0, 0), ("CAT", 0x8B, 0, 0),
    ("SUBSTR", 0x8C, 0, 0), ("LEFT", 0x8D, 0, 0), ("RIGHT", 0x8E, 0, 0),
    ("INVERT", 0x90, 0, 0), ("AND", 0x91, 0, 0), ("OR", 0x92, 0, 0), ("XOR", 0x93, 0, 0),
    ("EQUAL", 0x97, 0, 0), ("NOTEQUAL", 0x98, 0, 0), ("SIGN", 0x99, 0, 0), ("ABS", 0x9A, 0, 0),
    ("NEGATE", 0x9B, 0, 0), ("INC", 0x9C, 0, 0), ("DEC", 0x9D, 0, 0),
    ("ADD", 0x9E, 0, 0), ("SUB", 0x9F, 0, 0), ("MUL", 0xA0, 0, 0), ("DIV", 0xA1, 0, 0),
    ("MOD", 0xA2, 0, 0), ("POW", 0xA3, 0, 0), ("SQRT", 0xA4, 0, 0), ("MODMUL", 0xA5, 0, 0),
    ("MODPOW", 0xA6, 0, 0), ("SHL", 0xA8, 0, 0), ("SHR", 0xA9, 0, 0),
    ("NOT", 0xAA, 0, 0), ("BOOLAND", 0xAB, 0, 0), ("BOOLOR", 0xAC, 0, 0), ("NZ", 0xB1, 0, 0),
    ("NUMEQUAL", 0xB3, 0, 0), ("NUMNOTEQUAL", 0xB4, 0, 0), ("LT", 0xB5, 0, 0), ("LE", 0xB6, 0, 0),
    ("GT", 0xB7, 0, 0), ("GE", 0xB8, 0, 0), ("MIN", 0xB9, 0, 0), ("MAX", 0xBA, 0, 0),
    ("WITHIN", 0xBB, 0, 0), ("PACKMAP", 0xBE, 0, 0), ("PACKSTRUCT", 0xBF, 0, 0),
    ("PACK", 0xC0, 0, 0), ("UNPACK", 0xC1, 0, 0), ("NEWARRAY0", 0xC2, 0, 0),
    ("NEWARRAY", 0xC3, 0, 0), ("NEWARRAY_T", 0xC4, 1, 0), ("NEWSTRUCT0", 0xC5, 0, 0),
    ("NEWSTRUCT", 0xC6, 0, 0), ("NEWMAP", 0xC8, 0, 0), ("SIZE", 0xCA, 0, 0),
    ("HASKEY", 0xCB, 0, 0), ("KEYS", 0xCC, 0, 0), ("VALUES", 0xCD, 0, 0),
    ("PICKITEM", 0xCE, 0, 0), ("APPEND", 0xCF, 0, 0), ("SETITEM", 0xD0, 0, 0),
    ("REVERSEITEMS", 0xD1, 0, 0), ("REMOVE", 0xD2, 0, 0), ("CLEARITEMS", 0xD3, 0, 0),
    ("POPITEM", 0xD4, 0, 0), ("ISNULL", 0xD8, 0, 0), ("ISTYPE", 0xD9, 1, 0),
    ("CONVERT", 0xDB, 1, 0), ("ABORTMSG", 0xE0, 0, 0), ("ASSERTMSG", 0xE1, 0, 0),
]

ALL_SYSCALLS_V3113: list[str] = [
    "System.Contract.Call",
    "System.Contract.CallNative",
    "System.Contract.CreateMultisigAccount",
    "System.Contract.CreateStandardAccount",
    "System.Contract.GetCallFlags",
    "System.Contract.NativeOnPersist",
    "System.Contract.NativePostPersist",
    "System.Crypto.CheckMultisig",
    "System.Crypto.CheckSig",
    "System.Iterator.Next",
    "System.Iterator.Value",
    "System.Runtime.BurnGas",
    "System.Runtime.CheckWitness",
    "System.Runtime.CurrentSigners",
    "System.Runtime.GasLeft",
    "System.Runtime.GetAddressVersion",
    "System.Runtime.GetCallingScriptHash",
    "System.Runtime.GetEntryScriptHash",
    "System.Runtime.GetExecutingScriptHash",
    "System.Runtime.GetInvocationCounter",
    "System.Runtime.GetNetwork",
    "System.Runtime.GetNotifications",
    "System.Runtime.GetRandom",
    "System.Runtime.GetScriptContainer",
    "System.Runtime.GetTime",
    "System.Runtime.GetTrigger",
    "System.Runtime.LoadScript",
    "System.Runtime.Log",
    "System.Runtime.Notify",
    "System.Runtime.Platform",
    "System.Storage.AsReadOnly",
    "System.Storage.Delete",
    "System.Storage.Find",
    "System.Storage.FindWithStart",
    "System.Storage.Get",
    "System.Storage.GetContext",
    "System.Storage.GetReadOnlyContext",
    "System.Storage.Local.Delete",
    "System.Storage.Local.Find",
    "System.Storage.Local.FindWithStart",
    "System.Storage.Local.Get",
    "System.Storage.Local.Put",
    "System.Storage.Put",
]

ALL_NATIVE_METHODS_V3113: dict[str, list[str]] = {
    "ContractManagement": [
        "deploy", "destroy", "getContract", "getContractById", "getContractHashes",
        "getMinimumDeploymentFee", "hasMethod", "isContract", "setMinimumDeploymentFee", "update",
    ],
    "CryptoLib": [
        "bls12381Add", "bls12381Deserialize", "bls12381Equal", "bls12381Mul",
        "bls12381Pairing", "bls12381Serialize", "keccak256", "murmur32",
        "recoverSecp256K1", "ripemd160", "sha256", "verifyWithECDsa", "verifyWithEd25519",
        "verifyWithFalconPadded1024", "verifyWithSQIsignI", "verifyWithUovIsPkc",
    ],
    "GasToken": ["balanceOf", "decimals", "symbol", "totalSupply", "transfer"],
    "LedgerContract": [
        "currentHash", "currentIndex", "getBlock", "getTransaction",
        "getTransactionFromBlock", "getTransactionHeight", "getTransactionSigners",
        "getTransactionVMState",
    ],
    "NeoToken": [
        "balanceOf", "decimals", "getAccountState", "getAllCandidates", "getCandidateVote",
        "getCommittee", "getCommitteeAddress", "getGasPerBlock", "getNextBlockValidators",
        "getRegisterPrice", "onNEP17Payment", "registerCandidate", "setGasPerBlock",
        "setRegisterPrice", "symbol", "totalSupply", "transfer", "unclaimedGas",
        "unregisterCandidate", "vote",
    ],
    "Notary": [
        "balanceOf", "expirationOf", "getMaxNotValidBeforeDelta", "lockDepositUntil",
        "onNEP17Payment", "setMaxNotValidBeforeDelta", "verify", "withdraw",
    ],
    "OracleContract": ["finish", "getPrice", "request", "setPrice", "verify"],
    "PolicyContract": [
        "activateHardfork", "blockAccount", "getAttributeFee", "getBlockedAccounts",
        "getExecFeeFactor", "getExecPicoFeeFactor", "getFeePerByte",
        "getHardforkActivationHeight", "getMaxTraceableBlocks", "getMaxValidUntilBlockIncrement",
        "getMillisecondsPerBlock", "getStoragePrice", "getTemporaryStorageMaxTTL",
        "getWhitelistFeeContracts", "isBlocked", "recoverFund", "removeWhitelistFeeContract",
        "setAttributeFee", "setExecFeeFactor", "setFeePerByte", "setMaxTraceableBlocks",
        "setMaxValidUntilBlockIncrement", "setMillisecondsPerBlock", "setStoragePrice",
        "setTemporaryStorageMaxTTL", "setWhitelistFeeContract", "unblockAccount",
    ],
    "RoleManagement": ["designateAsRole", "getDesignatedByRole"],
    "StdLib": [
        "atoi", "base58CheckDecode", "base58CheckEncode", "base58Decode", "base58Encode",
        "base64Decode", "base64Encode", "base64UrlDecode", "base64UrlEncode",
        "deserialize", "hexDecode", "hexEncode", "itoa", "jsonDeserialize",
        "jsonSerialize", "memoryCompare", "memorySearch", "serialize", "strLen", "stringSplit",
    ],
    "TemporaryStorage": ["delete", "find", "get", "getExpiration", "put", "renew"],
    "Treasury": ["onNEP11Payment", "onNEP17Payment", "verify"],
}


class AsmBuilder:
    """Label-resolving ScriptBuilder wrapper for clean branch/jump testing."""

    def __init__(self, op_map: dict[str, int], sb_cls: Any) -> None:
        self.op_map = op_map
        self.sb = sb_cls()
        self.labels: dict[str, int] = {}
        self.fixups: list[tuple[int, int, str, int]] = []  # (patch_pos, instr_start, label, width)

    def op(self, name: str, operand: bytes = b"") -> "AsmBuilder":
        self.sb.op(name, operand)
        return self

    def push_int(self, val: int) -> "AsmBuilder":
        self.sb.push_int(val)
        return self

    def push_str(self, text: str) -> "AsmBuilder":
        self.sb.push_str(text)
        return self

    def label(self, name: str) -> "AsmBuilder":
        self.labels[name] = len(self.sb.buf)
        return self

    def jump(self, op_name: str, target: str) -> "AsmBuilder":
        start = len(self.sb.buf)
        width = 4 if op_name.endswith("_L") else 1
        self.sb.op(op_name, b"\x00" * width)
        self.fixups.append((start + 1, start, target, width))
        return self

    def try_l(self, catch_label: str | None, finally_label: str | None) -> "AsmBuilder":
        start = len(self.sb.buf)
        self.sb.op("TRY_L", b"\x00" * 8)
        if catch_label is not None:
            self.fixups.append((start + 1, start, catch_label, 4))
        if finally_label is not None:
            self.fixups.append((start + 5, start, finally_label, 4))
        return self

    def build(self, sb_cls: Any) -> Any:
        out = bytearray(self.sb.buf)
        for patch_pos, start, target, width in self.fixups:
            delta = self.labels[target] - start
            out[patch_pos : patch_pos + width] = delta.to_bytes(width, "little", signed=True)
        res = sb_cls()
        res.buf = out
        return res


def bft_and_committee_accounts(sb_cls: Any, hash160_fn: Any) -> tuple[bytes, bytes]:
    pubs = sorted([bytes.fromhex(h) for h in COMMITTEE_HEX], key=lambda pk: (pk[1:], pk[0]))
    # Committee: M = N - (N - 1) // 2 = 4 for N = 7
    comm_sb = sb_cls().push_int(4)
    for pk in pubs:
        comm_sb.push_bytes(pk)
    comm_sb.push_int(7).syscall("System.Crypto.CheckMultisig")
    comm_acct = hash160_fn(comm_sb.to_bytes())

    # StandbyValidators BFT address: M = N - (N - 1) // 3 = 5 for N = 7
    bft_sb = sb_cls().push_int(5)
    for pk in pubs:
        bft_sb.push_bytes(pk)
    bft_sb.push_int(7).syscall("System.Crypto.CheckMultisig")
    bft_acct = hash160_fn(bft_sb.to_bytes())
    return bft_acct, comm_acct


def build_full_opcode_cases(api: dict[str, Any]) -> list[tuple[str, str, Any]]:
    """Build deterministic parity cases covering every missing NeoVM opcode out of 196."""
    op_map = api["OP"]
    sb_cls = api["ScriptBuilder"]
    cases: list[tuple[str, str, Any]] = []

    # 1. All PUSH9, PUSH11..PUSH15, PUSHINT64/128/256, PUSHDATA2, PUSHDATA4
    sb_push = sb_cls()
    for n in (9, 11, 12, 13, 14, 15):
        sb_push.op(f"PUSH{n}")
    sb_push.push_int((1 << 62) + 7)
    sb_push.push_int((1 << 120) - 5)
    sb_push.push_int((1 << 240) + 123456789)
    sb_push.op("PUSHDATA2", struct.pack("<H", 300) + (b"\xAA" * 300))
    sb_push.op("PUSHDATA4", struct.pack("<I", 4) + b"\x01\x02\x03\x04")
    sb_push.push_int(11).op("PACK").op("RET")
    cases.append(("opcodes_all_push_variants", "huyao", sb_push))

    # 2. All short & long conditional/unconditional jumps (taken & fallthrough)
    asm = AsmBuilder(op_map, sb_cls)
    asm.push_int(0)  # accumulator
    # Short jumps
    asm.jump("JMP", "after_jmp").push_int(999).op("ADD").label("after_jmp")
    asm.op("PUSHT").jump("JMPIF", "t1").push_int(999).op("ADD").label("t1").push_int(1).op("ADD")
    asm.op("PUSHF").jump("JMPIFNOT", "t2").push_int(999).op("ADD").label("t2").push_int(2).op("ADD")
    asm.push_int(5).push_int(5).jump("JMPEQ", "t3").push_int(999).op("ADD").label("t3").push_int(4).op("ADD")
    asm.push_int(5).push_int(6).jump("JMPNE", "t4").push_int(999).op("ADD").label("t4").push_int(8).op("ADD")
    asm.push_int(7).push_int(6).jump("JMPGT", "t5").push_int(999).op("ADD").label("t5").push_int(16).op("ADD")
    asm.push_int(6).push_int(6).jump("JMPGE", "t6").push_int(999).op("ADD").label("t6").push_int(32).op("ADD")
    asm.push_int(5).push_int(6).jump("JMPLT", "t7").push_int(999).op("ADD").label("t7").push_int(64).op("ADD")
    asm.push_int(6).push_int(6).jump("JMPLE", "t8").push_int(999).op("ADD").label("t8").push_int(128).op("ADD")
    # Long jumps + not-taken checks
    asm.jump("JMP_L", "after_jmpl").push_int(999).op("ADD").label("after_jmpl")
    asm.op("PUSHF").jump("JMPIF_L", "bad_end").op("PUSHT").jump("JMPIF_L", "tl1").label("tl1")
    asm.op("PUSHT").jump("JMPIFNOT_L", "bad_end").op("PUSHF").jump("JMPIFNOT_L", "tl2").label("tl2")
    asm.push_int(1).push_int(2).jump("JMPEQ_L", "bad_end").push_int(1).push_int(1).jump("JMPEQ_L", "tl3").label("tl3")
    asm.push_int(1).push_int(1).jump("JMPNE_L", "bad_end").push_int(1).push_int(2).jump("JMPNE_L", "tl4").label("tl4")
    asm.push_int(1).push_int(2).jump("JMPGT_L", "bad_end").push_int(3).push_int(2).jump("JMPGT_L", "tl5").label("tl5")
    asm.push_int(1).push_int(2).jump("JMPGE_L", "bad_end").push_int(2).push_int(2).jump("JMPGE_L", "tl6").label("tl6")
    asm.push_int(3).push_int(2).jump("JMPLT_L", "bad_end").push_int(1).push_int(2).jump("JMPLT_L", "tl7").label("tl7")
    asm.push_int(3).push_int(2).jump("JMPLE_L", "bad_end").push_int(2).push_int(2).jump("JMPLE_L", "tl8").label("tl8")
    asm.op("RET").label("bad_end").op("ABORT")
    cases.append(("opcodes_all_jumps_short_and_long", "huyao", asm.build(sb_cls)))

    # 3. All stack ops & logic/cmp ops
    sb_stk = (
        sb_cls()
        .push_int(10).push_int(20).push_int(30).push_int(40)
        .op("ROT").op("REVERSE3").op("REVERSE4")
        .push_int(2).op("REVERSEN")
        .op("TUCK").op("NIP")
        .push_int(1).op("PICK")
        .push_int(2).op("ROLL")
        .push_int(1).op("XDROP")
        .op("DEPTH").op("SWAP").op("DROP")
        .op("CLEAR")
        .op("PUSHT").op("PUSHF").op("BOOLAND")
        .op("PUSHF").op("PUSHT").op("BOOLOR")
        .push_int(3).push_int(4).op("NUMNOTEQUAL")
        .push_int(4).push_int(4).op("LE")
        .push_int(4).push_int(4).op("GE")
        .push_str("a").push_str("b").op("NOTEQUAL")
        .op("PUSHNULL").op("ISNULL")
        .push_int(7).op("PACK").op("RET")
    )
    cases.append(("opcodes_stack_and_cmp", "huyao", sb_stk))

    # 3b. Deterministic bitwise, sign, logical NOT, and MIN/MAX opcodes (196/196 HALT gate)
    sb_math = (
        sb_cls()
        .push_int(0b1100).push_int(0b1010).op("AND")
        .push_int(0b1100).push_int(0b1010).op("OR")
        .push_int(0b1100).push_int(0b1010).op("XOR")
        .push_int(5).op("INVERT")
        .push_int(-7).op("SIGN")
        .push_int(-7).op("ABS")
        .push_int(7).op("NEGATE")
        .op("PUSHF").op("NOT")
        .push_int(3).op("NZ")
        .push_int(3).push_int(9).op("MIN")
        .push_int(3).push_int(9).op("MAX")
        .push_int(11).op("PACK").op("RET")
    )
    cases.append(("opcodes_bitwise_and_math", "huyao", sb_math))

    # 4. All static/local/arg slot opcodes (0..6 & indexed)
    asm_slots = AsmBuilder(op_map, sb_cls)
    asm_slots.sb.op("INITSSLOT", bytes([8]))
    for idx in range(7):
        asm_slots.sb.push_int(100 + idx).op(f"STSFLD{idx}")
    asm_slots.sb.push_int(107).op("STSFLD", bytes([7]))
    # Push 8 args and call subroutine
    for a in range(8):
        asm_slots.sb.push_int(a + 1)
    asm_slots.jump("CALL", "slot_fn")
    asm_slots.sb.op("RET")
    asm_slots.label("slot_fn")
    asm_slots.sb.op("INITSLOT", bytes([8, 8]))
    for idx in range(7):
        asm_slots.sb.op(f"LDSFLD{idx}").op(f"STLOC{idx}")
    asm_slots.sb.op("LDSFLD", bytes([7])).op("STLOC", bytes([7]))
    for idx in range(7):
        asm_slots.sb.op(f"LDARG{idx}").op(f"LDLOC{idx}").op("ADD").op(f"STARG{idx}")
    asm_slots.sb.op("LDARG", bytes([7])).op("LDLOC", bytes([7])).op("ADD").op("STARG", bytes([7]))
    for idx in range(7):
        asm_slots.sb.op(f"LDARG{idx}")
    asm_slots.sb.op("LDARG", bytes([7])).push_int(8).op("PACK").op("RET")
    cases.append(("opcodes_all_static_local_arg_slots", "huyao", asm_slots.build(sb_cls)))

    # 5. NEWARRAY, NEWARRAY_T, NEWSTRUCT0, NEWSTRUCT, PACKMAP, UNPACK, CALLT (raw fault)
    sb_comp = (
        sb_cls()
        .push_int(2).op("NEWARRAY")
        .push_int(2).op("NEWARRAY_T", bytes([0x21]))  # Integer[]
        .op("NEWSTRUCT0")
        .push_int(2).op("NEWSTRUCT")
        .push_int(9).push_str("k").push_int(1).op("PACKMAP")
        .push_int(11).push_int(22).push_int(2).op("PACK").op("UNPACK")
        .push_int(8).op("PACK").op("RET")
    )
    cases.append(("opcodes_compound_new_pack_unpack", "huyao", sb_comp))
    cases.append(("opcodes_callt_no_token_fault", "huyao", sb_cls().op("CALLT", struct.pack("<H", 0)).op("RET")))

    # 6. HALT-path coverage for opcodes previously exercised only in faulting scripts.
    def raw(hexstr: str) -> Any:
        return sb_cls().raw(bytes.fromhex(hexstr))

    cases.append(("opcodes_nop_halt", "huyao", raw("211140")))  # NOP PUSH1 RET
    # TRY(no catch, finally=+6) PUSH1 ENDTRY(+4) | F: PUSH2 ENDFINALLY | PUSH3 RET -> [1,2,3]
    cases.append(("opcodes_try_finally_no_throw_halt", "huyao", raw("3b0006113d04123f1340")))
    # TRY(catch=+7, finally=+11) PUSH5 THROW ENDTRY(+8) | C: DROP PUSH7 ENDTRY(+4) | F: PUSH8 ENDFINALLY | RET -> [7,8]
    cases.append(("opcodes_try_catch_finally_caught_halt", "huyao", raw("3b070b153a3d084517" "3d04183f40")))
    # TRY_L(no catch, finally=+15) PUSH1 ENDTRY_L(+7) | F: PUSH2 ENDFINALLY | PUSH3 RET -> [1,2,3]
    cases.append(("opcodes_try_l_endtry_l_finally_halt", "huyao", raw("3c000000000f000000" "11" "3e07000000" "123f1340")))
    # [1,2,3] -> REVERSEITEMS -> [3,2,1] -> POPITEM -> 1, [3,2]
    cases.append((
        "opcodes_reverseitems_popitem_halt",
        "huyao",
        sb_cls().push_int(3).push_int(2).push_int(1).push_int(3).op("PACK")
        .op("DUP").op("REVERSEITEMS").op("DUP").op("POPITEM").op("SWAP").op("RET"),
    ))
    return cases


def build_full_syscall_cases(api: dict[str, Any], hashes: dict[str, bytes]) -> list[tuple[str, dict[str, Any]]]:
    """Build parity cases covering every missing syscall & WitnessCondition tree."""
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    p256_pub = api["p256_pubkey_compressed"]
    cases: list[tuple[str, dict[str, Any]]] = []

    # 1. GetNotifications (null + filter hash) & Storage.Get / Delete / GetReadOnlyContext
    self_acct = b"\x55" * 20
    sb_stor_notifs = (
        sb_cls()
        .push_str("v1").push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("k1").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.Delete")
        .push_str("k1").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .push_int(7).push_int(1).op("PACK").push_str("EvtA").syscall("System.Runtime.Notify")
        .op("PUSHNULL").syscall("System.Runtime.GetNotifications")
        .syscall("System.Runtime.GetExecutingScriptHash").syscall("System.Runtime.GetNotifications")
        .op("PUSH4").op("PACK").op("RET")
    )
    cases.append(("syscalls_storage_and_getnotifications", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_stor_notifs.to_hex()}))

    # 2. System.Storage.FindWithStart on Faun (fault: requires HF_Huyao) vs Huyao (HALT)
    sb_fws = (
        sb_cls()
        .push_str("v1").push_str("p_a").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("v2").push_str("p_b").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_int(0x04).push_str("p_a").push_str("p_").syscall("System.Storage.GetContext")
        .syscall("System.Storage.FindWithStart")
        .op("DUP").syscall("System.Iterator.Next").op("DROP")
        .syscall("System.Iterator.Value").op("RET")
    )
    for hf in ("faun", "huyao"):
        cases.append((f"syscalls_storage_find_with_start_{hf}", {"op": "exec_script", "hardfork": hf, "script_hex": sb_fws.to_hex()}))

    # 3. Direct NativeOnPersist / NativePostPersist rejection under Application trigger
    cases.append(("syscalls_native_on_persist_reject", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_cls().syscall("System.Contract.NativeOnPersist").op("RET").to_hex()}))
    cases.append(("syscalls_native_post_persist_reject", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_cls().syscall("System.Contract.NativePostPersist").op("RET").to_hex()}))

    # 4. WitnessCondition boolean algebra in CheckWitness: Not(Boolean(false)), And([CalledByEntry, Boolean(true)]), Or([ScriptHash(wrong), Group(pub)]), CalledByContract, CalledByGroup
    grp_pub = p256_pub(777)
    rule_not = bytes([0x01, 0x01, 0x00, 0x00])  # Allow, Not(Boolean(false))
    rule_and = bytes([0x01, 0x02, 0x02, 0x20, 0x00, 0x01])  # Allow, And([CalledByEntry, Boolean(true)])
    rule_or = bytes([0x01, 0x03, 0x02, 0x18]) + (b"\x99" * 20) + bytes([0x19]) + grp_pub  # Allow, Or([ScriptHash(miss), Group(pub)])
    rule_cbc = bytes([0x01, 0x28]) + (b"\x99" * 20)  # Allow, CalledByContract(wrong)
    rule_cbg = bytes([0x01, 0x29]) + grp_pub  # Allow, CalledByGroup(pub)
    for rname, rbytes in [
        ("not_false", rule_not),
        ("and_entry_true", rule_and),
        ("or_hash_group", rule_or),
        ("called_by_contract", rule_cbc),
        ("called_by_group", rule_cbg),
    ]:
        sb_cw = sb_cls().push_bytes(self_acct).syscall("System.Runtime.CheckWitness").op("RET")
        cases.append((
            f"syscalls_witness_cond_{rname}",
            {
                "op": "exec_script",
                "hardfork": "huyao",
                "script_hex": sb_cw.to_hex(),
                "signers": [{"account": self_acct.hex(), "scopes": 0x40, "rules_hex": [rbytes.hex()]}],
            },
        ))

    return cases


def build_full_native_cases(api: dict[str, Any], hashes: dict[str, bytes]) -> list[tuple[str, dict[str, Any]]]:
    """Cover remaining standalone-callable native contract methods across all 12 contracts."""
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    cases: list[tuple[str, dict[str, Any]]] = []

    std_le = hashes["StdLib"]
    cm_le = hashes["ContractManagement"]
    gas_le = hashes["GasToken"]
    neo_le = hashes["NeoToken"]
    notary_le = hashes["Notary"]
    oracle_le = hashes["OracleContract"]
    policy_le = hashes["PolicyContract"]
    temp_le = hashes["TemporaryStorage"]
    treasury_le = hashes["Treasury"]
    acct1 = b"\x11" * 20
    pub1 = api["p256_pubkey_compressed"](9001)

    def call_nat(hf: str, c_le: bytes, method: str, args: list) -> dict[str, Any]:
        return {"op": "exec_script", "hardfork": hf, "script_hex": sb_cls().call_contract(c_le, method, call_all, args).op("RET").to_hex()}

    # StdLib remaining decode/encode
    sb_std = (
        sb_cls()
        .call_contract(std_le, "base58Encode", call_all, [lambda s: s.push_bytes(b"neo-n3")])
        .call_contract(std_le, "base58Decode", call_all, [lambda s: s.push_str("3oF6mP5w")])
        .call_contract(std_le, "base58CheckDecode", call_all, [lambda s: s.push_str("3Vv98W1e")])
        .call_contract(std_le, "base64Encode", call_all, [lambda s: s.push_bytes(b"\xfb\xff\xfe")])
        .call_contract(std_le, "base64Decode", call_all, [lambda s: s.push_str("+/+9")])
        .call_contract(std_le, "base64UrlDecode", call_all, [lambda s: s.push_str("-__-")])
        .op("PUSH6").op("PACK").op("RET")
    )
    cases.append(("natives_stdlib_remaining_codecs", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_std.to_hex()}))

    # ContractManagement reads: getContractById, getContractHashes, hasMethod, isContract
    sb_cm = (
        sb_cls()
        .call_contract(cm_le, "getContractById", call_all, [lambda s: s.push_int(-1)])
        .call_contract(cm_le, "hasMethod", call_all, [lambda s: s.push_bytes(std_le), lambda s: s.push_str("sha256"), lambda s: s.push_int(1)]).op("DROP")
        .call_contract(cm_le, "hasMethod", call_all, [lambda s: s.push_bytes(gas_le), lambda s: s.push_str("transfer"), lambda s: s.push_int(4)])
        .call_contract(cm_le, "isContract", call_all, [lambda s: s.push_bytes(gas_le)])
        .call_contract(cm_le, "isContract", call_all, [lambda s: s.push_bytes(acct1)])
        .call_contract(cm_le, "getContractHashes", call_all, [])
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .op("PUSH5").op("PACK").op("RET")
    )
    cases.append(("natives_cm_queries", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_cm.to_hex()}))

    # NeoToken / GasToken queries + NeoToken.onNEP17Payment rejection
    for method, c_le, args in [
        ("balanceOf", gas_le, [lambda s: s.push_bytes(acct1)]),
        ("balanceOf", neo_le, [lambda s: s.push_bytes(acct1)]),
        ("decimals", gas_le, []),
        ("decimals", neo_le, []),
        ("symbol", gas_le, []),
        ("symbol", neo_le, []),
        ("getAccountState", neo_le, [lambda s: s.push_bytes(acct1)]),
        ("getAllCandidates", neo_le, []),
        ("getCandidateVote", neo_le, [lambda s: s.push_bytes(pub1)]),
        ("getCommitteeAddress", neo_le, []),
        ("getGasPerBlock", neo_le, []),
        ("getRegisterPrice", neo_le, []),
        ("onNEP17Payment", neo_le, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(1), lambda s: s.op("PUSHNULL")]),
        ("balanceOf", notary_le, [lambda s: s.push_bytes(acct1)]),
        ("expirationOf", notary_le, [lambda s: s.push_bytes(acct1)]),
        ("onNEP17Payment", notary_le, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(1), lambda s: s.op("PUSHNULL")]),
        ("verify", notary_le, []),
        ("verify", oracle_le, []),
        ("onNEP17Payment", treasury_le, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(1), lambda s: s.op("PUSHNULL")]),
        ("onNEP11Payment", treasury_le, [lambda s: s.push_bytes(acct1), lambda s: s.push_int(1), lambda s: s.push_bytes(b"tok"), lambda s: s.op("PUSHNULL")]),
    ]:
        cases.append((f"natives_q_{c_le[:4].hex()}_{method}", call_nat("huyao", c_le, method, args)))

    # TemporaryStorage.find
    sb_temp_find = (
        sb_cls()
        .call_contract(temp_le, "put", call_all, [lambda s: s.push_bytes(b"tp_a"), lambda s: s.push_bytes(b"v1"), lambda s: s.push_int(1_700_000_060_000)]).op("DROP")
        .call_contract(temp_le, "put", call_all, [lambda s: s.push_bytes(b"tp_b"), lambda s: s.push_bytes(b"v2"), lambda s: s.push_int(1_700_000_060_000)]).op("DROP")
        .call_contract(temp_le, "find", call_all, [lambda s: s.push_bytes(b"tp_"), lambda s: s.push_int(0x04)])
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .op("RET")
    )
    cases.append(("natives_temp_storage_find", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb_temp_find.to_hex()}))

    # PolicyContract all remaining getters
    for pm, args in [
        ("getAttributeFee", [lambda s: s.push_int(0x20)]),
        ("getBlockedAccounts", []),
        ("isBlocked", [lambda s: s.push_bytes(acct1)]),
        ("getExecPicoFeeFactor", []),
        ("getMaxTraceableBlocks", []),
        ("getMaxValidUntilBlockIncrement", []),
        ("getMillisecondsPerBlock", []),
        ("getStoragePrice", []),
        ("getTemporaryStorageMaxTTL", []),
        ("getWhitelistFeeContracts", []),
    ]:
        cases.append((f"natives_policy_{pm}", call_nat("huyao", policy_le, pm, args)))

    # HALT-path splits: one native call per script so a single invalid input can no
    # longer turn the whole script into a FAULT and hide the success path of the rest.
    crypto_le = hashes["CryptoLib"]
    for name, sb in [
        ("std_base58Encode", sb_cls().call_contract(std_le, "base58Encode", call_all, [lambda s: s.push_bytes(b"neo-n3")])),
        ("std_base58Decode", sb_cls().call_contract(std_le, "base58Decode", call_all, [lambda s: s.push_str("3oF6mP5w")])),
        ("std_base58Check_roundtrip", sb_cls().op("INITSLOT", bytes([1, 0]))
            .call_contract(std_le, "base58CheckEncode", call_all, [lambda s: s.push_bytes(b"\x17neo")]).op("STLOC0")
            .call_contract(std_le, "base58CheckDecode", call_all, [lambda s: s.op("LDLOC0")])),
        ("std_base64Encode", sb_cls().call_contract(std_le, "base64Encode", call_all, [lambda s: s.push_bytes(b"\xfb\xff\xfe")])),
        ("std_base64Decode", sb_cls().call_contract(std_le, "base64Decode", call_all, [lambda s: s.push_str("+/+9")])),
        ("std_base64UrlEncode", sb_cls().call_contract(std_le, "base64UrlEncode", call_all, [lambda s: s.push_str("\u00fb\u00ff?>")])),
        ("std_base64UrlDecode", sb_cls().call_contract(std_le, "base64UrlDecode", call_all, [lambda s: s.push_str("-__-")])),
        ("cm_getContractById_native", sb_cls().call_contract(cm_le, "getContractById", call_all, [lambda s: s.push_int(-6)])),
        ("cm_getContractById_missing", sb_cls().call_contract(cm_le, "getContractById", call_all, [lambda s: s.push_int(12345)])),
        ("cm_hasMethod", sb_cls().call_contract(cm_le, "hasMethod", call_all, [lambda s: s.push_bytes(gas_le), lambda s: s.push_str("transfer"), lambda s: s.push_int(4)])),
        ("cm_isContract", sb_cls().call_contract(cm_le, "isContract", call_all, [lambda s: s.push_bytes(gas_le)])),
        ("cm_getContractHashes_next", sb_cls().call_contract(cm_le, "getContractHashes", call_all, []).syscall("System.Iterator.Next")),
    ]:
        cases.append((f"natives_halt_{name}", {"op": "exec_script", "hardfork": "huyao", "script_hex": sb.op("RET").to_hex()}))

    g1_inf = bytes([0xC0]) + bytes(47)
    g2_inf = bytes([0xC0]) + bytes(95)
    scalar5 = bytes([5]) + bytes(31)

    def bls(*ops: tuple[str, list]) -> Any:
        sb = sb_cls().op("INITSLOT", bytes([2, 0]))
        sb.call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g1_inf)]).op("STLOC0")
        sb.call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g2_inf)]).op("STLOC1")
        for method, args in ops:
            sb.call_contract(crypto_le, method, call_all, args)
        return sb.op("RET")

    for hf in ("huyao", "iara"):
        for name, sb in [
            ("bls_serialize", bls(("bls12381Serialize", [lambda s: s.op("LDLOC0")]))),
            ("bls_add", sb_cls().op("INITSLOT", bytes([2, 0]))
                .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g1_inf)]).op("STLOC0")
                .call_contract(crypto_le, "bls12381Add", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC0")]).op("STLOC1")
                .call_contract(crypto_le, "bls12381Serialize", call_all, [lambda s: s.op("LDLOC1")]).op("RET")),
            ("bls_equal", bls(("bls12381Equal", [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC0")]))),
            ("bls_mul", sb_cls().op("INITSLOT", bytes([2, 0]))
                .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g1_inf)]).op("STLOC0")
                .call_contract(crypto_le, "bls12381Mul", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.push_bytes(scalar5), lambda s: s.op("PUSHF")]).op("STLOC1")
                .call_contract(crypto_le, "bls12381Serialize", call_all, [lambda s: s.op("LDLOC1")]).op("RET")),
            ("bls_pairing", sb_cls().op("INITSLOT", bytes([2, 0]))
                .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g1_inf)]).op("STLOC0")
                .call_contract(crypto_le, "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g2_inf)]).op("STLOC1")
                .call_contract(crypto_le, "bls12381Pairing", call_all, [lambda s: s.op("LDLOC0"), lambda s: s.op("LDLOC1")]).op("STLOC0")
                .call_contract(crypto_le, "bls12381Serialize", call_all, [lambda s: s.op("LDLOC0")]).op("RET")),
        ]:
            cases.append((f"natives_halt_{name}_{hf}", {"op": "exec_script", "hardfork": hf, "script_hex": sb.to_hex()}))

    return cases


def build_nef3_with_tokens(
    api: dict[str, Any],
    script: bytes,
    tokens: list[tuple[bytes, str, int, bool, int]] | None = None,
) -> bytes:
    write_var_int = api["write_var_int"]
    write_var_bytes = api["write_var_bytes"]
    toks = tokens or []
    buf = bytearray()
    buf.extend(b"NEF3")
    buf.extend(b"parity-oracle".ljust(64, b"\x00"))
    buf.extend(write_var_bytes(b""))
    buf.append(0)
    buf.extend(write_var_int(len(toks)))
    for h_le, method, pcount, has_ret, flags in toks:
        buf.extend(h_le)
        buf.extend(write_var_bytes(method.encode("utf-8")))
        buf.extend(struct.pack("<H", pcount))
        buf.append(1 if has_ret else 0)
        buf.append(flags)
    buf.extend(b"\x00\x00")
    buf.extend(write_var_bytes(script))
    checksum = hashlib.sha256(hashlib.sha256(bytes(buf)).digest()).digest()[:4]
    buf.extend(checksum)
    return bytes(buf)


def build_custom_tx(
    api: dict[str, Any],
    signers: list[tuple[bytes, int]],
    script: bytes,
    sys_fee: int = 100_000_000,
    net_fee: int = 100_000,
    valid_until: int = 100,
    nonce: int = 1,
    attributes: list[tuple[int, bytes]] | None = None,
) -> bytes:
    write_var_int = api["write_var_int"]
    write_var_bytes = api["write_var_bytes"]
    op_map = api["OP"]
    attrs = attributes or []
    buf = bytearray()
    buf.append(0)
    buf.extend(struct.pack("<I", nonce))
    buf.extend(struct.pack("<q", sys_fee))
    buf.extend(struct.pack("<q", net_fee))
    buf.extend(struct.pack("<I", valid_until))
    buf.extend(write_var_int(len(signers)))
    for acct, scope in signers:
        buf.extend(acct)
        buf.append(scope)
    buf.extend(write_var_int(len(attrs)))
    for atype, apayload in attrs:
        buf.append(atype)
        buf.extend(apayload)
    buf.extend(write_var_bytes(script))
    buf.extend(write_var_int(len(signers)))
    for _ in signers:
        buf.extend(write_var_bytes(b""))
        buf.extend(write_var_bytes(bytes([op_map["PUSHT"]])))
    return bytes(buf)


def expected_fee_rejection(client: str, response: dict[str, Any]) -> bool:
    """Recognize each oracle's rejection of the underfunded Notary fee fixture."""
    message = response.get("harness_error")
    if not isinstance(message, str):
        return False
    if client == "cs":
        return "OnPersist faulted: cannot be negative (Parameter 'amount')" in message
    if client == "rs":
        return message.startswith(("persist_block 2:", "persist_block_batch:")) and (
            "Total network fee cannot be negative" in message
        )
    return client == "go" and message.startswith("onPersist failed:") and "insufficient funds" in message


def suite_system_blocks(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
    *,
    expected_rejections: list[dict[str, Any]] | None = None,
) -> int:
    """Multi-block NeoSystem execution (ExecutionMode::Auto, persist_block_batch, StateService MPT)."""
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    compare_case = api["compare_case"]
    hash160_fn = api["hash160"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    gas_le = hashes["GasToken"]
    neo_le = hashes["NeoToken"]
    cm_le = hashes["ContractManagement"]
    ledger_le = hashes["LedgerContract"]
    notary_le = hashes["Notary"]
    oracle_le = hashes["OracleContract"]
    policy_le = hashes["PolicyContract"]
    role_le = hashes["RoleManagement"]
    temp_le = hashes["TemporaryStorage"]
    std_le = hashes["StdLib"]

    cases: list[tuple[str, dict[str, Any], list[list[str]] | None]] = []

    # 1. 25 empty blocks crossing committee refresh (height 21) in BOTH single and batch modes!
    empty_blocks = [{"timestamp": 1_700_000_000_000 + i * 15_000, "txs": []} for i in range(1, 26)]
    for mode in ("single", "batch"):
        cases.append((
            f"sys_25_empty_blocks_{mode}",
            {"op": "exec_blocks", "hardfork": "huyao", "mode": mode, "blocks": empty_blocks},
            None,
        ))

    # 2. Funding from genesis BFT validator multisig -> 16 independent GAS transfers + 8 conflicting same-sender GAS transfers (Auto/FastPath + Block-STM)!
    fresh_accts = [bytes([0x80 + i]) + bytes(19) for i in range(20)]
    fund_sb = sb_cls()
    for a in fresh_accts:
        fund_sb.call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s, t=a: s.push_bytes(t), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
    fund_sb.call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(500_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
    fund_sb.op("RET")
    tx_fund = build_custom_tx(api, [(bft_acct, 0x01)], fund_sb.to_bytes(), sys_fee=50_000_000_000, net_fee=1_000_000, nonce=1)

    batch_txs = []
    # 16 independent single-tx GAS transfers
    for i in range(16):
        s_acct = fresh_accts[i]
        r_acct = fresh_accts[(i + 1) % 16]
        t_sb = sb_cls().call_contract(gas_le, "transfer", call_all, [lambda s, sa=s_acct: s.push_bytes(sa), lambda s, ra=r_acct: s.push_bytes(ra), lambda s, k=i: s.push_int(1_000_000 + k), lambda s: s.op("PUSHNULL")]).op("ASSERT").op("RET")
        batch_txs.append(build_custom_tx(api, [(s_acct, 0x01)], t_sb.to_bytes(), sys_fee=20_000_000, net_fee=500_000, nonce=100 + i).hex())
    # 8 conflicting transfers all from fresh_accts[16] -> triggers Block-STM conflict & re-execution!
    conflict_sender = fresh_accts[16]
    for i in range(8):
        r_acct = fresh_accts[17 + (i % 3)]
        t_sb = sb_cls().call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(conflict_sender), lambda s, ra=r_acct: s.push_bytes(ra), lambda s, k=i: s.push_int(500_000 + k), lambda s: s.op("PUSHNULL")]).op("ASSERT").op("RET")
        batch_txs.append(build_custom_tx(api, [(conflict_sender, 0x01)], t_sb.to_bytes(), sys_fee=20_000_000, net_fee=500_000, nonce=200 + i).hex())

    cases.append((
        "sys_parallel_16_indep_8_conflict_gas_transfers",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_fund.hex()]},
                {"txs": batch_txs},
            ],
        },
        [["HALT"], ["HALT"] * 24],
    ))

    # 3. Oracle Contract + LedgerContract queries + NEF3 CALLT + _deploy callback across 2 blocks!
    p_dep = sb_cls().op("INITSLOT", bytes([0, 2])).op("LDARG0").push_str("dep").syscall("System.Storage.GetContext").syscall("System.Storage.Put").op("RET")
    off_callt = len(p_dep.buf)
    p_callt = sb_cls().push_bytes(b"ok").op("CALLT", struct.pack("<H", 0)).op("RET")
    off_ocb = off_callt + len(p_callt.buf)
    p_ocb = sb_cls().op("INITSLOT", bytes([0, 4])).op("LDARG3").push_str("cb").syscall("System.Storage.GetContext").syscall("System.Storage.Put").op("RET")
    off_req = off_ocb + len(p_ocb.buf)
    p_req = sb_cls().call_contract(
        oracle_le,
        "request",
        call_all,
        [lambda s: s.push_str("https://example.org/data"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("oracleCb"), lambda s: s.push_str("ud"), lambda s: s.push_int(100_000_000)],
    ).op("DROP").op("RET")
    c_bytes = p_dep.to_bytes() + p_callt.to_bytes() + p_ocb.to_bytes() + p_req.to_bytes()
    api.get("record_script", lambda _h: None)(c_bytes.hex())
    nef_cb = build_nef3_with_tokens(api, c_bytes, tokens=[(hashes["CryptoLib"], "sha256", 1, True, 0x00)])
    manifest_cb = json.dumps({
        "name": "OracleAndCallTContract",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "_deploy", "parameters": [{"name": "data", "type": "Any"}, {"name": "update", "type": "Boolean"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "callTok", "parameters": [], "returntype": "ByteArray", "offset": off_callt, "safe": True},
                {"name": "oracleCb", "parameters": [{"name": "url", "type": "String"}, {"name": "userData", "type": "Any"}, {"name": "code", "type": "Integer"}, {"name": "result", "type": "ByteArray"}], "returntype": "Void", "offset": off_ocb, "safe": False},
                {"name": "reqOracle", "parameters": [], "returntype": "Void", "offset": off_req, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))

    cand_pub = api["p256_pubkey_compressed"](9001)
    # Oracle BFT address for 1 oracle node = 1-of-1 multisig (m = 1 - (1-1)//3 = 1)
    oracle_node_sb = sb_cls().push_int(1).push_bytes(cand_pub).push_int(1).syscall("System.Crypto.CheckMultisig")
    oracle_acct = hash160_fn(oracle_node_sb.to_bytes())

    b1_oracle_fixed_sb = (
        sb_cls()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(oracle_acct), lambda s: s.push_int(100_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(role_le, "designateAsRole", call_all, [lambda s: s.push_int(8), lambda s: s.push_bytes(cand_pub).op("PUSH1").op("PACK")]).op("DROP")
        .call_contract(oracle_le, "setPrice", call_all, [lambda s: s.push_int(50_000_000)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_cb), lambda s: s.push_str(manifest_cb), lambda s: s.push_str("init-v1")])
        .push_int(2).op("PICKITEM").op("STLOC0")
        .op("NEWARRAY0").push_int(call_all).push_str("callTok").op("LDLOC0").syscall("System.Contract.Call").op("DROP")
        .op("NEWARRAY0").push_int(call_all).push_str("reqOracle").op("LDLOC0").syscall("System.Contract.Call").op("DROP")
        .op("RET")
    )
    tx_b1_oracle = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], b1_oracle_fixed_sb.to_bytes(), sys_fee=5_000_000_000, net_fee=500_000, nonce=301)

    # Exact unsigned tx hash: 2 witnesses => 1 (count) + 2 * (1 (0 inv) + 2 (1-byte ver PUSHT)) = 7 bytes at tail
    tx_b1_oracle_hash = hashlib.sha256(hashlib.sha256(tx_b1_oracle[:-7]).digest()).digest()
    # Exact C# OracleResponse.FixedScript: CreateArray([]), CallFlags.All, "finish", OracleHash, System.Contract.Call
    oracle_fixed_script = (
        sb_cls().op("NEWARRAY0").push_int(call_all).push_str("finish").push_bytes(oracle_le).syscall("System.Contract.Call").to_bytes()
    )
    oracle_resp_payload = struct.pack("<QB", 0, 0x00) + api["write_var_bytes"](b'{"v":42}')
    tx_b2_oracle_resp = build_custom_tx(
        api,
        [(oracle_acct, 0x00)],
        oracle_fixed_script,
        sys_fee=90_000_000,
        net_fee=10_000_000,
        nonce=302,
        attributes=[(0x11, oracle_resp_payload)],
    )
    api.get("record_native", lambda _c, _m: None)(oracle_le, "finish")
    # LedgerContract full query suite executed in Block 2 querying Block 1 & tx_b1_oracle
    sb_ledger_q = (
        sb_cls()
        .call_contract(ledger_le, "getBlock", call_all, [lambda s: s.push_int(1)]).op("DROP")
        .call_contract(ledger_le, "getTransaction", call_all, [lambda s: s.push_bytes(tx_b1_oracle_hash)]).op("DROP")
        .call_contract(ledger_le, "getTransactionFromBlock", call_all, [lambda s: s.push_int(1), lambda s: s.push_int(0)]).op("DROP")
        .call_contract(ledger_le, "getTransactionHeight", call_all, [lambda s: s.push_bytes(tx_b1_oracle_hash)]).op("DROP")
        .call_contract(ledger_le, "getTransactionSigners", call_all, [lambda s: s.push_bytes(tx_b1_oracle_hash)]).op("DROP")
        .call_contract(ledger_le, "getTransactionVMState", call_all, [lambda s: s.push_bytes(tx_b1_oracle_hash)]).op("DROP")
        .op("RET")
    )
    tx_b2_ledger_q = build_custom_tx(api, [(bft_acct, 0x01)], sb_ledger_q.to_bytes(), sys_fee=50_000_000, net_fee=500_000, nonce=303)
    cases.append((
        "sys_oracle_callt_deploy_and_ledger_queries",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"timestamp": 1_700_000_015_000, "txs": [tx_b1_oracle.hex()]},
                {"timestamp": 1_700_000_030_000, "txs": [tx_b2_oracle_resp.hex(), tx_b2_ledger_q.hex()]},
            ],
        },
        [["HALT"], ["HALT", "HALT"]],
    ))

    # 4. Full Governance + 1-year RecoverFund + TemporaryStorage TTL + Organic Iara activation + Set/Unregister
    acct_blocked = b"\x77" * 20
    t_block1 = 1_700_000_015_000
    t_block2 = t_block1 + 31_536_000_000 + 1000  # > 365 days later -> RecoverFund eligible & TempStorage expired!
    # Deploy a tiny helper contract because TemporaryStorage requires CallingScriptHash to be a deployed contract.
    th_put = (
        sb_cls()
        .op("INITSLOT", bytes([0, 1]))
        .call_contract(temp_le, "put", call_all, [lambda s: s.push_bytes(b"expk"), lambda s: s.push_bytes(b"val"), lambda s: s.op("LDARG0")]).op("DROP")
        .op("RET")
        .to_bytes()
    )
    th_get_off = len(th_put)
    th_get = (
        sb_cls()
        .call_contract(temp_le, "get", call_all, [lambda s: s.push_bytes(b"expk")])
        .op("RET")
        .to_bytes()
    )
    th_code = th_put + th_get
    api.get("record_script", lambda _h: None)(th_code.hex())
    th_nef = build_nef3_with_tokens(api, th_code, [])
    th_checksum = int.from_bytes(th_nef[-4:], "little")
    th_hash_le = hash160_fn(sb_cls().op("ABORT").push_bytes(bft_acct).push_int(th_checksum).push_str("TempHelper").to_bytes())
    th_manifest = json.dumps({
        "name": "TempHelper",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "putExp", "parameters": [{"name": "ttl", "type": "Integer"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "getExp", "parameters": [], "returntype": "ByteArray", "offset": th_get_off, "safe": True},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    sb_b1_gov = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(acct_blocked), lambda s: s.push_int(1_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(policy_le, "blockAccount", call_all, [lambda s: s.push_bytes(acct_blocked)]).op("ASSERT")
        .call_contract(policy_le, "setAttributeFee", call_all, [lambda s: s.push_int(0x20), lambda s: s.push_int(500_000)]).op("DROP")
        .call_contract(policy_le, "setMaxTraceableBlocks", call_all, [lambda s: s.push_int(100_000)]).op("DROP")
        .call_contract(policy_le, "setMaxValidUntilBlockIncrement", call_all, [lambda s: s.push_int(10_000)]).op("DROP")
        .call_contract(policy_le, "setMillisecondsPerBlock", call_all, [lambda s: s.push_int(10_000)]).op("DROP")
        .call_contract(policy_le, "setStoragePrice", call_all, [lambda s: s.push_int(120_000)]).op("DROP")
        .call_contract(policy_le, "setTemporaryStorageMaxTTL", call_all, [lambda s: s.push_int(10_000_000)]).op("DROP")
        .call_contract(policy_le, "activateHardfork", call_all, [lambda s: s.push_str("Iara"), lambda s: s.push_int(1)]).op("DROP")
        .call_contract(cm_le, "setMinimumDeploymentFee", call_all, [lambda s: s.push_int(2_000_000_000)]).op("DROP")
        .call_contract(neo_le, "setGasPerBlock", call_all, [lambda s: s.push_int(600_000_000)]).op("DROP")
        .call_contract(neo_le, "setRegisterPrice", call_all, [lambda s: s.push_int(90_000_000_000)]).op("DROP")
        .call_contract(notary_le, "setMaxNotValidBeforeDelta", call_all, [lambda s: s.push_int(200)]).op("DROP")
        # Deploy TempHelper & store TemporaryStorage entry with short TTL (expires before t_block2)
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(th_nef), lambda s: s.push_str(th_manifest)]).op("DROP")
        .push_int(t_block1 + 5000).op("PUSH1").op("PACK").push_int(call_all).push_str("putExp").push_bytes(th_hash_le).syscall("System.Contract.Call").op("DROP")
        # Register & unregister candidate
        .call_contract(neo_le, "registerCandidate", call_all, [lambda s: s.push_bytes(cand_pub)]).op("ASSERT")
        .call_contract(neo_le, "unregisterCandidate", call_all, [lambda s: s.push_bytes(cand_pub)]).op("ASSERT")
        .op("RET")
    )
    cand_acct = hash160_fn(sb_cls().push_bytes(cand_pub).syscall("System.Crypto.CheckSig").to_bytes())
    tx_b1_gov = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80), (cand_acct, 0x80)], sb_b1_gov.to_bytes(), sys_fee=300_000_000_000, net_fee=1_000_000, nonce=401)
    # Block 2 (t_block2, Iara is NOW active!): Policy.recoverFund + check TempStorage expired + CryptoLib Iara G2 infinity
    g2_inf = bytes([0xC0]) + bytes(95)
    sb_b2_gov = (
        sb_cls()
        .call_contract(policy_le, "recoverFund", call_all, [lambda s: s.push_bytes(acct_blocked), lambda s: s.push_bytes(gas_le)]).op("ASSERT")
        .op("NEWARRAY0").push_int(call_all).push_str("getExp").push_bytes(th_hash_le).syscall("System.Contract.Call").op("ISNULL").op("ASSERT")
        .call_contract(hashes["CryptoLib"], "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g2_inf)]).op("DROP")
        .op("RET")
    )
    tx_b2_gov = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_b2_gov.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=402)
    cases.append((
        "sys_governance_recover_fund_temp_expiry_iara",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"timestamp": t_block1, "txs": [tx_b1_gov.hex()]},
                {"timestamp": t_block2, "txs": [tx_b2_gov.hex()]},
            ],
        },
        [["HALT"], ["HALT"]],
    ))

    # 5. NotaryAssisted + NotValidBefore + HighPriority + Treasury payment in exec_blocks
    user_acct = fresh_accts[0]
    sb_b1_notary_dep = (
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(user_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(notary_le), lambda s: s.push_int(5_000_000_000), lambda s: s.push_int(20).push_bytes(bft_acct).push_int(2).op("PACK")]).op("ASSERT")
        .call_contract(role_le, "designateAsRole", call_all, [lambda s: s.push_int(32), lambda s: s.push_bytes(cand_pub).op("PUSH1").op("PACK")]).op("DROP")
        # Also test direct GAS transfer to Treasury (Treasury.onNEP17Payment)
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(hashes["Treasury"]), lambda s: s.push_int(1_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .op("RET")
    )
    tx_b1_dep = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], sb_b1_notary_dep.to_bytes(), sys_fee=5_000_000_000, net_fee=500_000, nonce=501)
    # Block 2: tx paid by Notary using NotaryAssisted(NKeys=1) + NotValidBefore(Height=1) + HighPriority()
    # Recall: When Notary is tx.Sender (signers[0]), main signer/payer is signers[1]
    def mk_b2_attrs(net_fee: int, nonce: int) -> bytes:
        return build_custom_tx(
            api,
            [(notary_le, 0x00), (bft_acct, 0x01)],
            sb_cls().op("RET").to_bytes(),
            sys_fee=10_000_000,
            net_fee=net_fee,
            nonce=nonce,
            attributes=[
                (0x01, b""),                        # HighPriority
                (0x20, struct.pack("<I", 1)),       # NotValidBefore(height=1)
                (0x22, bytes([1])),                 # NotaryAssisted(NKeys=1)
            ],
        )

    tx_b2_attrs_ok = mk_b2_attrs(25_000_000, 502)
    tx_b2_attrs_neg_fee = mk_b2_attrs(500_000, 503)
    cases.append((
        "sys_notary_assisted_not_valid_before_treasury",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_b1_dep.hex()]},
                {"txs": [tx_b2_attrs_ok.hex()]},
            ],
        },
        [["HALT"], ["HALT"]],
    ))
    cases.append((
        "sys_notary_negative_net_fee_on_persist_fault",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"txs": [tx_b1_dep.hex()]},
                {"txs": [tx_b2_attrs_neg_fee.hex()]},
            ],
        },
        "EXPECT_ON_PERSIST_FAULT",
    ))

    # 6. Contract-context probe: storage / Local storage / iterators / declared-event
    # Notify + GetNotifications / BurnGas / CheckMultisig / TemporaryStorage from a
    # contract caller / NEO candidate registration via GAS onNEP17Payment. Each probe
    # is its own transaction so a FAULT in one cannot hide the success path of another.
    t_p1, t_p2 = 1_700_000_015_000, 1_700_000_030_000
    ctx = lambda s: s.syscall("System.Storage.GetContext")  # noqa: E731
    m_stor = (
        sb_cls()
        .push_str("v1").push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("v2").push_str("k2").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("v3").push_str("j1").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.Get")
        .push_str("k2").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .push_str("k1").syscall("System.Storage.GetContext").syscall("System.Storage.AsReadOnly").syscall("System.Storage.Get")
        .push_str("j1").syscall("System.Storage.GetContext").syscall("System.Storage.Delete")
        .push_str("j1").syscall("System.Storage.GetContext").syscall("System.Storage.Get")
        .push_int(0x00).push_str("k").syscall("System.Storage.GetContext").syscall("System.Storage.Find")
        .op("DUP").syscall("System.Iterator.Next").op("DROP").op("DUP").syscall("System.Iterator.Value").op("SWAP")
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .push_int(0x04).push_str("2").push_str("k").syscall("System.Storage.GetContext").syscall("System.Storage.FindWithStart")
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .push_int(7).op("PACK").op("RET")
    ).to_bytes()
    m_local = (
        sb_cls()
        .push_str("lv1").push_str("lk1").syscall("System.Storage.Local.Put")
        .push_str("lv2").push_str("lk2").syscall("System.Storage.Local.Put")
        .push_str("lv3").push_str("lk3").syscall("System.Storage.Local.Put")
        .push_str("lk1").syscall("System.Storage.Local.Get")
        .push_str("lk2").syscall("System.Storage.Local.Delete")
        .push_str("lk2").syscall("System.Storage.Local.Get")
        .push_int(0x04).push_str("lk").syscall("System.Storage.Local.Find")
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .push_int(0x04).push_str("3").push_str("lk").syscall("System.Storage.Local.FindWithStart")
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .push_int(4).op("PACK").op("RET")
    ).to_bytes()
    m_notify = (
        sb_cls()
        .push_str("x").push_int(42).push_int(2).op("PACK").push_str("Evt").syscall("System.Runtime.Notify")
        .op("PUSHNULL").syscall("System.Runtime.GetNotifications").op("SIZE")
        .syscall("System.Runtime.GetExecutingScriptHash").syscall("System.Runtime.GetNotifications")
        .push_int(2).op("PACK").op("RET")
    ).to_bytes()
    m_burn = sb_cls().push_int(1000).syscall("System.Runtime.BurnGas").syscall("System.Runtime.GasLeft").op("RET").to_bytes()
    pk_a, pk_b = api["p256_pubkey_compressed"](4242), api["p256_pubkey_compressed"](4243)
    m_msig = (
        sb_cls()
        .push_bytes(bytes(64)).push_int(1).op("PACK")
        .push_bytes(pk_b).push_bytes(pk_a).push_int(2).op("PACK")
        .syscall("System.Crypto.CheckMultisig")
        .push_bytes(bytes(64)).push_bytes(pk_a).syscall("System.Crypto.CheckSig")
        .push_int(2).op("PACK").op("RET")
    ).to_bytes()
    m_temp = (
        sb_cls()
        .call_contract(temp_le, "put", call_all, [lambda s: s.push_bytes(b"tk1"), lambda s: s.push_bytes(b"tv1"), lambda s: s.push_int(t_p2 + 60_000)]).op("DROP")
        .call_contract(temp_le, "put", call_all, [lambda s: s.push_bytes(b"tk2"), lambda s: s.push_bytes(b"tv2"), lambda s: s.push_int(t_p2 + 60_000)]).op("DROP")
        .call_contract(temp_le, "get", call_all, [lambda s: s.push_bytes(b"tk1")])
        .call_contract(temp_le, "getExpiration", call_all, [lambda s: s.push_bytes(b"tk1")])
        .call_contract(temp_le, "renew", call_all, [lambda s: s.push_bytes(b"tk1"), lambda s: s.push_int(t_p2 + 120_000)]).op("DROP")
        .call_contract(temp_le, "getExpiration", call_all, [lambda s: s.push_bytes(b"tk1")])
        .call_contract(temp_le, "find", call_all, [lambda s: s.push_bytes(b"tk"), lambda s: s.push_int(0x04)])
        .op("DUP").syscall("System.Iterator.Next").op("DROP").syscall("System.Iterator.Value")
        .call_contract(temp_le, "delete", call_all, [lambda s: s.push_bytes(b"tk2")]).op("DROP")
        .call_contract(temp_le, "get", call_all, [lambda s: s.push_bytes(b"tk2")])
        .push_int(5).op("PACK").op("RET")
    ).to_bytes()
    probe_bodies = [("stor", m_stor, "Array"), ("local", m_local, "Array"), ("notify", m_notify, "Array"),
                    ("burn", m_burn, "Integer"), ("msig", m_msig, "Array"), ("temp", m_temp, "Array")]
    probe_code = b""
    probe_methods = []
    for mname, body, rtype in probe_bodies:
        probe_methods.append({"name": mname, "parameters": [], "returntype": rtype, "offset": len(probe_code), "safe": False})
        probe_code += body
    api.get("record_script", lambda _h: None)(probe_code.hex())
    probe_nef = build_nef3_with_tokens(api, probe_code, [])
    probe_manifest = json.dumps({
        "name": "ParityProbe",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": probe_methods,
            "events": [{"name": "Evt", "parameters": [{"name": "a", "type": "Integer"}, {"name": "b", "type": "String"}]}],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    probe_checksum = int.from_bytes(probe_nef[-4:], "little")
    probe_hash = hash160_fn(sb_cls().op("ABORT").push_bytes(bft_acct).push_int(probe_checksum).push_str("ParityProbe").to_bytes())
    tx_probe_deploy = build_custom_tx(
        api, [(bft_acct, 0x80)],
        sb_cls().call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(probe_nef), lambda s: s.push_str(probe_manifest)]).op("DROP").op("RET").to_bytes(),
        sys_fee=5_000_000_000, net_fee=500_000, nonce=701,
    )
    probe_txs = []
    for i, (mname, _, _) in enumerate(probe_bodies):
        call_sb = sb_cls().op("NEWARRAY0").push_int(call_all).push_str(mname).push_bytes(probe_hash).syscall("System.Contract.Call").op("RET")
        probe_txs.append(build_custom_tx(api, [(bft_acct, 0x80)], call_sb.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=710 + i).hex())
    # NEO candidate registration through GAS -> NeoToken.onNEP17Payment (Echidna+ path).
    reg_pub = api["p256_pubkey_compressed"](9101)
    reg_acct = hash160_fn(sb_cls().push_bytes(reg_pub).syscall("System.Crypto.CheckSig").to_bytes())
    reg_sb = sb_cls().call_contract(gas_le, "transfer", call_all, [
        lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(neo_le),
        lambda s: s.push_int(100_000_000_000), lambda s: s.push_bytes(reg_pub),
    ]).op("ASSERT").op("RET")
    probe_txs.append(build_custom_tx(api, [(bft_acct, 0x80), (reg_acct, 0x80)], reg_sb.to_bytes(), sys_fee=500_000_000, net_fee=500_000, nonce=720).hex())
    cases.append((
        "sys_contract_context_probe",
        {
            "op": "exec_blocks",
            "hardfork": "huyao",
            "mode": "single",
            "blocks": [
                {"timestamp": t_p1, "txs": [tx_probe_deploy.hex()]},
                {"timestamp": t_p2, "txs": probe_txs},
            ],
        },
        [["HALT"], ["HALT"] * len(probe_txs)],
    ))

    # Re-run every multi-block case through the production sync paths as well:
    # "noreceipt" (persist_block, Auto, no receipts -> unobserved-notification and
    # direct NEP-17 fast paths eligible) and "batch" (persist_block_batch write-back).
    # These paths emit no per-tx receipts, so they are compared on block hashes,
    # per-block MPT state roots and the full final storage.
    variants: list[tuple[str, dict[str, Any], Any]] = []
    for name, req, exp in cases:
        if req.get("mode") != "single":
            continue
        for alt in ("noreceipt", "batch", "verify", "canonical"):
            alt_req = dict(req)
            alt_req["mode"] = alt
            variants.append((f"{name}__{alt}", alt_req, exp if exp == "EXPECT_ON_PERSIST_FAULT" else "STATE_ONLY"))
    cases.extend(variants)

    def strip_receipts(d: dict[str, Any]) -> dict[str, Any]:
        out = dict(d)
        if isinstance(out.get("per_block"), list):
            out["per_block"] = [{k: v for k, v in b.items() if k != "tx_results"} for b in out["per_block"]]
        return out

    for name, req, exp_per_block in cases:
        for b_spec in req.get("blocks", []):
            api.get("record_tx_scripts", lambda _txs: None)(b_spec.get("txs", []))
        cs_res = cs.call(req)
        rs_res = rs.call(req)
        # Normalize nested tx_results fault messages inside per_block
        def norm_blocks(d: dict[str, Any]) -> dict[str, Any]:
            out = dict(d)
            if isinstance(out.get("per_block"), list):
                nb = []
                for b in out["per_block"]:
                    bc = dict(b)
                    if isinstance(bc.get("tx_results"), list):
                        nt = []
                        for tr in bc["tx_results"]:
                            tc = dict(tr)
                            if "fault" in tc:
                                tc["fault_present"] = tc["fault"] is not None
                                del tc["fault"]
                            nt.append(tc)
                        bc["tx_results"] = nt
                    nb.append(bc)
                out["per_block"] = nb
            return out

        if exp_per_block == "EXPECT_ON_PERSIST_FAULT":
            if expected_rejections is not None:
                expected_rejections.append(req)
            diff = None
            if not expected_fee_rejection("cs", cs_res) or not expected_fee_rejection("rs", rs_res):
                diff = "$.harness_error: expected both clients to reject the negative network fee"
        elif "harness_error" in cs_res or "harness_error" in rs_res:
            diff = "$.harness_error: unexpected block execution failure"
        elif exp_per_block == "STATE_ONLY":
            diff = api["first_diff"](strip_receipts(cs_res), strip_receipts(rs_res))
        else:
            diff = api["first_diff"](norm_blocks(cs_res), norm_blocks(rs_res))
            if diff is None and exp_per_block is not None:
                for idx, exp in enumerate(exp_per_block, start=1):
                    got = [t.get("vm_state") for t in rs_res.get("per_block", [])[idx].get("tx_results", [])]
                    if got != exp:
                        diff = f"$.per_block[{idx}].tx_results[*].vm_state: expected {exp}, got {got}"
                        break
        if diff is not None:
            failures.append({
                "suite": "system-blocks",
                "name": name,
                "request": req,
                "diff": diff,
                "csharp": cs_res,
                "rust": rs_res,
            })
    return len(cases)


def serialize_header(
    api: dict[str, Any],
    prev_hash: bytes,
    merkle: bytes,
    timestamp: int,
    index: int,
    primary_index: int,
    next_consensus: bytes,
    inv: bytes,
    ver: bytes,
) -> bytes:
    buf = bytearray()
    buf.extend(struct.pack("<I", 0))  # Version
    buf.extend(prev_hash)
    buf.extend(merkle)
    buf.extend(struct.pack("<Q", timestamp))
    buf.extend(struct.pack("<Q", 0))  # Nonce
    buf.extend(struct.pack("<I", index))
    buf.append(primary_index)
    buf.extend(next_consensus)
    buf.append(1)  # witness indicator
    buf.extend(api["write_var_bytes"](inv))
    buf.extend(api["write_var_bytes"](ver))
    return bytes(buf)


def suite_header_tx_attrs(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    """Differential tests for verify_header and transaction attribute verification."""
    sb_cls = api["ScriptBuilder"]
    compare_case = api["compare_case"]
    hash160_fn = api["hash160"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    # Query actual genesis header hash & next_consensus from LedgerContract.currentHash
    res_h = cs.call({"op": "exec_script", "hardfork": "huyao", "script_hex": sb_cls().call_contract(hashes["LedgerContract"], "currentHash", api["CALL_ALL"], []).op("RET").to_hex()})
    genesis_hash_bytes = bytes.fromhex(res_h["result_stack"][0]["v"])

    cases: list[tuple[str, dict[str, Any]]] = []
    ok_hdr = serialize_header(api, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, bft_acct, b"", bytes([api["OP"]["PUSHT"]]))
    cases.append(("header_wrong_witness_pusht_bft_reject", {"op": "verify_header", "hardfork": "huyao", "header_hex": ok_hdr.hex()}))
    cases.append(("header_bad_primary_index", {"op": "verify_header", "hardfork": "huyao", "header_hex": serialize_header(api, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 9, bft_acct, b"", b"\x11").hex()}))
    cases.append(("header_non_monotonic_ts", {"op": "verify_header", "hardfork": "huyao", "header_hex": serialize_header(api, genesis_hash_bytes, bytes(32), 1_000, 1, 0, bft_acct, b"", b"\x11").hex()}))
    cases.append(("header_unknown_prevhash", {"op": "verify_header", "hardfork": "huyao", "header_hex": serialize_header(api, b"\x55" * 32, bytes(32), 1_700_000_000_000, 1, 0, bft_acct, b"", b"\x11").hex()}))

    # Signed valid header against seeded prev_header with single-sig NextConsensus AND 1-of-128 PUSHINT8 0x80 NextConsensus!
    priv1 = 555
    pub1 = api["p256_pubkey_compressed"](priv1)
    ver1 = sb_cls().push_bytes(pub1).syscall("System.Crypto.CheckSig").to_bytes()
    nc1 = hash160_fn(ver1)
    prev1 = serialize_header(api, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, nc1, b"", b"\x11")
    prev1_hash = hashlib.sha256(hashlib.sha256(prev1[:-3]).digest()).digest()
    unsigned_h2 = serialize_header(api, prev1_hash, bytes(32), 1_700_000_015_000, 2, 0, nc1, b"", b"")[:-4]
    h2_hash = hashlib.sha256(hashlib.sha256(unsigned_h2).digest()).digest()
    h2_sig = api["p256_sign_deterministic"](priv1, struct.pack("<I", api["NETWORK_MAINNET"]) + h2_hash)
    hdr2_valid = serialize_header(api, prev1_hash, bytes(32), 1_700_000_015_000, 2, 0, nc1, sb_cls().push_bytes(h2_sig).to_bytes(), ver1)
    cases.append(("header_valid_child_of_prev", {"op": "verify_header", "hardfork": "huyao", "header_hex": hdr2_valid.hex(), "prev_header_hex": prev1.hex()}))

    # High PUSHINT8(0x80) 1-of-128 multisig header witness parity (signed vs bad)
    pubs128 = sorted([api["p256_pubkey_compressed"](1000 + i) for i in range(128)])
    pub_to_priv128 = {api["p256_pubkey_compressed"](1000 + i): 1000 + i for i in range(128)}
    ver128_sb = sb_cls().push_int(1)
    for pk in pubs128:
        ver128_sb.push_bytes(pk)
    ver128 = ver128_sb.op("PUSHINT8", bytes([128])).syscall("System.Crypto.CheckMultisig").to_bytes()
    nc128 = hash160_fn(ver128)
    prev128 = serialize_header(api, genesis_hash_bytes, bytes(32), 1_700_000_000_000, 1, 0, nc128, b"", b"\x11")
    prev128_hash = hashlib.sha256(hashlib.sha256(prev128[:-3]).digest()).digest()
    unsigned_h128 = serialize_header(api, prev128_hash, bytes(32), 1_700_000_015_000, 2, 0, nc128, b"", b"")[:-4]
    h128_hash = hashlib.sha256(hashlib.sha256(unsigned_h128).digest()).digest()
    sig128 = api["p256_sign_deterministic"](pub_to_priv128[pubs128[0]], struct.pack("<I", api["NETWORK_MAINNET"]) + h128_hash)
    hdr128 = serialize_header(api, prev128_hash, bytes(32), 1_700_000_015_000, 2, 0, nc128, sb_cls().push_bytes(sig128).to_bytes(), ver128)
    cases.append(("header_1_of_128_pushint8_0x80", {"op": "verify_header", "hardfork": "huyao", "header_hex": hdr128.hex(), "prev_header_hex": prev128.hex()}))

    # Tx attribute verification: HighPriority (non-committee -> fail), NotValidBefore (height=5 > 0 -> fail), OracleResponse (missing req -> fail), NotaryAssisted (insufficient/no deposit -> fail)
    tx_non_comm_hp = build_custom_tx(api, [(nc1, 0x01)], bytes([api["OP"]["RET"]]), sys_fee=0, net_fee=20_000_000, valid_until=100, nonce=1, attributes=[(0x00, b"")])
    # Sign tx cleanly so state_independent passes and state_dependent tests HighPriority!
    def sign_single(priv: int, signers: list[tuple[bytes, int]], script: bytes, net_fee: int, attrs: list[tuple[int, bytes]]) -> bytes:
        pub = api["p256_pubkey_compressed"](priv)
        ver = sb_cls().push_bytes(pub).syscall("System.Crypto.CheckSig").to_bytes()
        unsigned = bytearray([0]) + struct.pack("<IqqI", 77, 0, net_fee, 100) + api["write_var_int"](len(signers))
        for a, sc in signers:
            unsigned.extend(a)
            unsigned.append(sc)
        unsigned.extend(api["write_var_int"](len(attrs)))
        for at, ap in attrs:
            unsigned.append(at)
            unsigned.extend(ap)
        unsigned.extend(api["write_var_bytes"](script))
        txh = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
        sig = api["p256_sign_deterministic"](priv, struct.pack("<I", api["NETWORK_MAINNET"]) + txh)
        inv = sb_cls().push_bytes(sig).to_bytes()
        full = bytearray(unsigned) + api["write_var_int"](1) + api["write_var_bytes"](inv) + api["write_var_bytes"](ver)
        return bytes(full)

    cases.append((
        "tx_attr_high_priority_non_committee",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": sign_single(priv1, [(nc1, 0x01)], bytes([api["OP"]["RET"]]), 20_000_000, [(0x01, b"")]).hex(),
            "gas_balances": [{"account": nc1.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_attr_not_valid_before_future",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": sign_single(priv1, [(nc1, 0x01)], bytes([api["OP"]["RET"]]), 20_000_000, [(0x20, struct.pack("<I", 5))]).hex(),
            "gas_balances": [{"account": nc1.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_attr_not_valid_before_ok",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 5,
            "tx_hex": sign_single(priv1, [(nc1, 0x01)], bytes([api["OP"]["RET"]]), 20_000_000, [(0x20, struct.pack("<I", 5))]).hex(),
            "gas_balances": [{"account": nc1.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_attr_notary_assisted_no_deposit",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": sign_single(priv1, [(nc1, 0x01)], bytes([api["OP"]["RET"]]), 50_000_000, [(0x22, bytes([1]))]).hex(),
            "gas_balances": [{"account": nc1.hex(), "amount": "5000000000"}],
        },
    ))

    # OracleResponse verify_tx parity (missing request vs valid pre-seeded OracleRequest + Role.Oracle vs wrong script)
    oracle_le = hashes["OracleContract"]
    oracle_fixed_script = (
        sb_cls().op("NEWARRAY0").push_int(api["CALL_ALL"]).push_str("finish").push_bytes(oracle_le).syscall("System.Contract.Call").to_bytes()
    )
    api.get("record_native", lambda _c, _m: None)(oracle_le, "finish")

    # Seed OracleRequest id=0 and Role.Oracle node cleanly using canonical C# storage layout from a 1-tx setup block.
    oracle_priv = 9001
    oracle_pub = api["p256_pubkey_compressed"](oracle_priv)
    oracle_ver = sb_cls().push_int(1).push_bytes(oracle_pub).push_int(1).syscall("System.Crypto.CheckMultisig").to_bytes()
    oracle_acct = hash160_fn(oracle_ver)
    # Minimal contract to invoke OracleContract.request (needs IsContract / callback target)
    cb_m1 = sb_cls().op("INITSLOT", bytes([0, 4])).op("RET").to_bytes()
    req_offset = len(cb_m1)
    cb_m2 = (
        sb_cls()
        .call_contract(oracle_le, "request", api["CALL_ALL"], [lambda s: s.push_str("https://example.org/oracle"), lambda s: s.op("PUSHNULL"), lambda s: s.push_str("cb"), lambda s: s.op("PUSHNULL"), lambda s: s.push_int(100_000_000)]).op("DROP")
        .op("RET")
        .to_bytes()
    )
    cb_code = cb_m1 + cb_m2
    api.get("record_script", lambda _h: None)(cb_code.hex())
    cb_nef = build_nef3_with_tokens(api, cb_code, [])
    cb_manifest = json.dumps({
        "name": "OracleDummyCb",
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {
            "methods": [
                {"name": "cb", "parameters": [{"name": "url", "type": "String"}, {"name": "ud", "type": "Any"}, {"name": "code", "type": "Integer"}, {"name": "res", "type": "ByteArray"}], "returntype": "Void", "offset": 0, "safe": False},
                {"name": "req", "parameters": [], "returntype": "Void", "offset": req_offset, "safe": False},
            ],
            "events": [],
        },
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))
    seed_sb = (
        sb_cls()
        .op("INITSLOT", bytes([1, 0]))
        .call_contract(hashes["RoleManagement"], "designateAsRole", api["CALL_ALL"], [lambda s: s.push_int(8), lambda s: s.push_bytes(oracle_pub).op("PUSH1").op("PACK")]).op("DROP")
        .call_contract(hashes["ContractManagement"], "deploy", api["CALL_ALL"], [lambda s: s.push_bytes(cb_nef), lambda s: s.push_str(cb_manifest)])
        .push_int(2).op("PICKITEM").op("STLOC0")
        .op("NEWARRAY0").push_int(api["CALL_ALL"]).push_str("req").op("LDLOC0").syscall("System.Contract.Call").op("DROP")
        .op("RET")
    )
    seed_tx = build_custom_tx(api, [(bft_acct, 0x80), (comm_acct, 0x80)], seed_sb.to_bytes(), sys_fee=5_000_000_000, net_fee=500_000, nonce=601)
    api.get("record_tx_scripts", lambda _txs: None)([seed_tx.hex()])
    seed_res = cs.call({
        "op": "exec_block",
        "hardfork": "huyao",
        "block_index": 1,
        "txs": [seed_tx.hex()],
    })
    assert seed_res.get("tx_results", [{}])[0].get("vm_state") == "HALT", f"seed oracle request failed: {seed_res}"
    oracle_pre_storage = [
        {"id": e["id"], "key_hex": e["key_hex"], "value_hex": e["value_hex"]}
        for e in seed_res.get("storage", [])
        if e.get("id") in (-8, -9)
    ]
    assert oracle_pre_storage, "missing oracle_pre_storage entries (-8/-9)"

    def sign_oracle_tx(sys_fee: int, net_fee: int, script: bytes, scopes: int = 0x00) -> bytes:
        attr_payload = struct.pack("<QB", 0, 0x00) + api["write_var_bytes"](b'{"ok":1}')
        unsigned = (
            bytearray([0])
            + struct.pack("<IqqI", 602, sys_fee, net_fee, 100)
            + api["write_var_int"](1)
            + oracle_acct
            + bytes([scopes])
            + api["write_var_int"](1)
            + bytes([0x11])
            + attr_payload
            + api["write_var_bytes"](script)
        )
        txh = hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()
        sig = api["p256_sign_deterministic"](oracle_priv, struct.pack("<I", api["NETWORK_MAINNET"]) + txh)
        inv = sb_cls().push_bytes(sig).to_bytes()
        return bytes(unsigned) + api["write_var_int"](1) + api["write_var_bytes"](inv) + api["write_var_bytes"](oracle_ver)

    oracle_tx_valid = sign_oracle_tx(90_000_000, 10_000_000, oracle_fixed_script, scopes=0x00)
    oracle_tx_bad_script = sign_oracle_tx(90_000_000, 10_000_000, bytes([api["OP"]["RET"]]), scopes=0x00)
    cases.append((
        "tx_attr_oracle_response_missing_request",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": oracle_tx_valid.hex(),
            "gas_balances": [{"account": oracle_acct.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_attr_oracle_response_valid",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": oracle_tx_valid.hex(),
            "gas_balances": [{"account": oracle_acct.hex(), "amount": "5000000000"}],
            "pre_storage": oracle_pre_storage,
        },
    ))
    cases.append((
        "tx_attr_oracle_response_bad_script",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "block_index": 1,
            "tx_hex": oracle_tx_bad_script.hex(),
            "gas_balances": [{"account": oracle_acct.hex(), "amount": "5000000000"}],
            "pre_storage": oracle_pre_storage,
        },
    ))

    # Notary contract witness: NotaryAssisted tx sent by the Notary contract. State-dependent
    # verification runs Notary.verify(signature) in a Verification engine (HALT -> false).
    notary_le = hashes["Notary"]
    nt_unsigned = (
        bytearray([0])
        + struct.pack("<IqqI", 801, 0, 100_000_000, 100)
        + api["write_var_int"](2)
        + notary_le + bytes([0x00])
        + nc1 + bytes([0x01])
        + api["write_var_int"](1) + bytes([0x22, 1])
        + api["write_var_bytes"](bytes([api["OP"]["RET"]]))
    )
    nt_tx = (
        bytes(nt_unsigned)
        + api["write_var_int"](2)
        + api["write_var_bytes"](sb_cls().push_bytes(bytes(64)).to_bytes()) + api["write_var_bytes"](b"")
        + api["write_var_bytes"](b"") + api["write_var_bytes"](bytes([api["OP"]["PUSHT"]]))
    )
    ns_info = cs.call({"op": "native_surface", "hardfork": "huyao"})
    notary_id = next(c["id"] for c in ns_info["contracts"] if c["name"] == "Notary")

    def int_item(v: int) -> bytes:
        raw_v = b"" if v == 0 else v.to_bytes((v.bit_length() + 8) // 8, "little", signed=True)
        return bytes([0x21]) + api["write_var_int"](len(raw_v)) + raw_v

    # Notary Deposit{Amount, Till} for the payer (Prefix_Deposit = 1) so the sponsored
    # fee check passes and verification actually reaches Notary.verify.
    deposit_val = bytes([0x41, 0x02]) + int_item(5_000_000_000) + int_item(1000)
    cases.append((
        "tx_attr_notary_contract_witness_verify",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": nt_tx.hex(),
            "gas_balances": [{"account": notary_le.hex(), "amount": "5000000000"}, {"account": nc1.hex(), "amount": "5000000000"}],
        },
    ))
    cases.append((
        "tx_attr_notary_contract_witness_verify_with_deposit",
        {
            "op": "verify_tx",
            "hardfork": "huyao",
            "tx_hex": nt_tx.hex(),
            "gas_balances": [{"account": notary_le.hex(), "amount": "5000000000"}, {"account": nc1.hex(), "amount": "5000000000"}],
            "pre_storage": [{"id": notary_id, "key_hex": (bytes([1]) + nc1).hex(), "value_hex": deposit_val.hex()}],
        },
    ))

    for name, req in cases:
        compare_case("header-tx-attrs", name, req, cs, rs, failures)
    return len(cases)


_INSTRUCTION_SIZES = {b: (size, prefix) for _, b, size, prefix in NEO_VM_OPCODES_V3113}


def instruction_offsets(raw: bytes) -> Iterator[int]:
    """Visit instruction starts, stopping at an unknown or truncated instruction."""
    ip = 0
    while ip < len(raw):
        sizes = _INSTRUCTION_SIZES.get(raw[ip])
        if sizes is None:
            return
        yield ip
        size, prefix = sizes
        ip += 1
        if prefix:
            if ip + prefix > len(raw):
                return
            size = int.from_bytes(raw[ip:ip + prefix], "little")
            ip += prefix
        ip += size


def decode_opcodes_and_syscalls(
    scripts_hex: list[str],
    syscall_id_fn: Any,
) -> tuple[set[int], set[str]]:
    """Collect instruction opcodes and syscall IDs without counting operands."""
    sys_by_bytes = {syscall_id_fn(name): name for name in ALL_SYSCALLS_V3113}
    seen_ops: set[int] = set()
    seen_sys: set[str] = set()
    for sh in scripts_hex:
        raw = bytes.fromhex(sh)
        for ip in instruction_offsets(raw):
            seen_ops.add(raw[ip])
            if raw[ip] == 0x41:  # SYSCALL
                sid = raw[ip + 1 : ip + 5]
                if sid in sys_by_bytes:
                    seen_sys.add(sys_by_bytes[sid])
    return seen_ops, seen_sys


def dynamic_coverage_summary(cov: dict[str, Any]) -> dict[str, Any]:
    """Count the declared ABI names reached in their expected engine state."""
    expected = {
        "opcodes": [name for name, *_ in NEO_VM_OPCODES_V3113],
        "syscalls": ALL_SYSCALLS_V3113,
        "natives": [f"{c}.{m}" for c, methods in ALL_NATIVE_METHODS_V3113.items() for m in methods],
    }
    # ABORT always faults. Neo 3.11.6 also retired the two whitelist mutations.
    fault_only = {
        "ABORT", "ABORTMSG",
        "PolicyContract.setWhitelistFeeContract",
        "PolicyContract.removeWhitelistFeeContract",
    }
    summary = {}
    for category, names in expected.items():
        halted = set(cov.get(f"halt_{category}", []))
        faulted = set(cov.get(f"fault_{category}", []))
        missing = [
            name for name in names
            if name not in (faulted if name in fault_only else halted)
        ]
        summary[category] = {
            "covered": len(names) - len(missing),
            "total": len(names),
            "missing": missing,
        }
    return summary


def verify_dynamic_coverage(cov: dict[str, Any]) -> list[str]:
    return [
        f"{category} missing in the expected engine state ({len(item['missing'])}/{item['total']}): "
        + ", ".join(item["missing"])
        for category, item in dynamic_coverage_summary(cov).items()
        if item["missing"]
    ]


def fault_coverage_summary(cov: dict[str, Any]) -> dict[str, Any]:
    """Report FAULT-engine dynamic coverage separately from HALT coverage."""
    fault_ops = set(cov.get("fault_opcodes", []))
    fault_sys = set(cov.get("fault_syscalls", []))
    fault_nat = set(cov.get("fault_natives", []))
    all_nat = [f"{c}.{m}" for c, ms in ALL_NATIVE_METHODS_V3113.items() for m in ms]
    missing_sys = [s for s in ALL_SYSCALLS_V3113 if s not in fault_sys]
    missing_nat = [n for n in all_nat if n not in fault_nat]
    return {
        "opcodes": f"{len([n for n, _, _, _ in NEO_VM_OPCODES_V3113 if n in fault_ops])}/{len(NEO_VM_OPCODES_V3113)}",
        "syscalls": f"{len(ALL_SYSCALLS_V3113) - len(missing_sys)}/{len(ALL_SYSCALLS_V3113)}",
        "natives": f"{len(all_nat) - len(missing_nat)}/{len(all_nat)}",
        "missing_fault_syscalls": missing_sys,
        "missing_fault_natives": missing_nat,
    }


def verify_protocol_coverage(
    scripts_hex: list[str],
    called_natives: dict[str, set[str]],
    syscall_id_fn: Any,
) -> list[str]:
    """Assert 100% opcode (196/196), syscall (43/43), and native ABI method coverage."""
    seen_ops, seen_sys = decode_opcodes_and_syscalls(scripts_hex, syscall_id_fn)
    errors: list[str] = []

    missing_ops = [name for name, b, _, _ in NEO_VM_OPCODES_V3113 if b not in seen_ops]
    if missing_ops:
        errors.append(f"Uncovered NeoVM opcodes ({len(missing_ops)}/196): {', '.join(missing_ops)}")

    missing_sys = [s for s in ALL_SYSCALLS_V3113 if s not in seen_sys]
    if missing_sys:
        errors.append(f"Uncovered syscalls ({len(missing_sys)}/43): {', '.join(missing_sys)}")

    missing_nat: list[str] = []
    for contract_name, expected_methods in ALL_NATIVE_METHODS_V3113.items():
        got = called_natives.get(contract_name, set())
        for m in expected_methods:
            if m not in got:
                missing_nat.append(f"{contract_name}.{m}")
    if missing_nat:
        errors.append(f"Uncovered native methods ({len(missing_nat)}): {', '.join(missing_nat)}")

    return errors


def _rand_witness_condition(api: dict[str, Any], rng: Any, depth: int = 0) -> bytes:
    """Generate a valid bounded WitnessCondition boolean-algebra tree (depth <= 2)."""
    if depth >= 2:
        leaf = rng.randint(0, 4)
    else:
        leaf = rng.randint(0, 7)

    if leaf == 0:
        return bytes([0x00, rng.choice([0x00, 0x01])])  # Boolean
    if leaf == 1:
        return bytes([0x20])  # CalledByEntry
    if leaf == 2:
        return bytes([0x18]) + bytes(rng.getrandbits(8) for _ in range(20))  # ScriptHash
    if leaf == 3:
        return bytes([0x19]) + api["p256_pubkey_compressed"](rng.randint(1, 500))  # Group
    if leaf == 4:
        return bytes([0x28]) + bytes(rng.getrandbits(8) for _ in range(20))  # CalledByContract
    if leaf == 5:
        return bytes([0x29]) + api["p256_pubkey_compressed"](rng.randint(1, 500))  # CalledByGroup
    if leaf == 6:
        return bytes([0x01]) + _rand_witness_condition(api, rng, depth + 1)  # Not
    # And (0x02) or Or (0x03) with 2..3 children (within MaxNestingDepth=2 & MaxSubitems=16)
    kind = rng.choice([0x02, 0x03])
    cnt = rng.randint(2, 3)
    out = bytearray([kind, cnt])
    for _ in range(cnt):
        out.extend(_rand_witness_condition(api, rng, depth + 1))
    return bytes(out)


def fuzz_verify_tx(
    api: dict[str, Any],
    rng: Any,
    idx: int,
    hashes: dict[str, bytes],
    cs: Any,
    rs: Any,
    failures: list[dict[str, Any]],
) -> None:
    """Randomized mempool-admission parity: VerifyStateIndependent + VerifyStateDependent.

    Mixes valid/invalid/non-quick single-sig, 1-of-2 multi-sig, custom (PUSHT) and
    mismatched verification scripts, contract/native witnesses with empty verification,
    signer scopes, attributes, fees, ValidUntilBlock windows, scripts and balances.
    """
    sb_cls = api["ScriptBuilder"]
    hash160_fn = api["hash160"]
    pub = api["p256_pubkey_compressed"]
    net = struct.pack("<I", api["NETWORK_MAINNET"])

    def sig_ver(priv: int) -> bytes:
        return sb_cls().push_bytes(pub(priv)).syscall("System.Crypto.CheckSig").to_bytes()

    ms_privs = [3001, 3002]
    ms_pubs = sorted([pub(p) for p in ms_privs], key=lambda pk: (pk[1:], pk[0]))
    ms_priv_of = {pub(p): p for p in ms_privs}
    ms_sb = sb_cls().push_int(1)
    for pk in ms_pubs:
        ms_sb.push_bytes(pk)
    ms_ver = ms_sb.push_int(2).syscall("System.Crypto.CheckMultisig").to_bytes()

    kinds = ["sig_valid", "sig_bad", "sig_nonquick", "custom_pusht", "custom_mismatch",
             "multisig_valid", "multisig_bad", "contract_empty_unknown", "contract_empty_native"]
    n_signers = rng.choice([1, 1, 2, 2, 3])
    plan = []
    used: set[bytes] = set()
    for i in range(n_signers):
        kind = rng.choice(kinds)
        priv = 5000 + idx * 7 + i
        if kind.startswith("sig"):
            ver = sig_ver(priv)
            acct = hash160_fn(ver)
        elif kind.startswith("multisig"):
            ver = ms_ver
            acct = hash160_fn(ver)
        elif kind == "custom_pusht":
            ver = bytes([api["OP"]["PUSHT"]])
            acct = hash160_fn(ver)
        elif kind == "custom_mismatch":
            ver = bytes([api["OP"]["PUSHT"]])
            acct = bytes(rng.getrandbits(8) for _ in range(20))
        elif kind == "contract_empty_unknown":
            ver = b""
            acct = bytes(rng.getrandbits(8) for _ in range(20))
        else:
            ver = b""
            acct = hashes[rng.choice(["Notary", "Treasury", "OracleContract", "GasToken"])]
        if acct in used:
            continue
        used.add(acct)
        plan.append((kind, priv, ver, acct, rng.choice([0x00, 0x01, 0x80])))

    attrs: list[tuple[int, bytes]] = []
    if rng.random() < 0.25:
        attrs.append((0x01, b""))  # HighPriority
    if rng.random() < 0.25:
        attrs.append((0x20, struct.pack("<I", rng.choice([0, 1, 5, 100]))))  # NotValidBefore
    if rng.random() < 0.25:
        attrs.append((0x21, bytes(rng.getrandbits(8) for _ in range(32))))  # Conflicts
    if rng.random() < 0.25:
        attrs.append((0x22, bytes([rng.choice([0, 1, 2])])))  # NotaryAssisted

    sys_fee = rng.choice([0, 1_000_000, 1_000_000_000])
    net_fee = rng.choice([0, 100_000, 1_500_000, 50_000_000, 200_000_000])
    valid_until = rng.choice([0, 1, 100, 5_760, 6_000_000])
    script = rng.choice([bytes([api["OP"]["RET"]]), bytes([api["OP"]["PUSH1"]]), bytes([0xFF]), bytes([api["OP"]["JMP"], 0x7F])])

    unsigned = bytearray([0]) + struct.pack("<IqqI", 900_000 + idx, sys_fee, net_fee, valid_until)
    unsigned += api["write_var_int"](len(plan))
    for _, _, _, acct, scope in plan:
        unsigned += acct + bytes([scope])
    unsigned += api["write_var_int"](len(attrs))
    for at, ap in attrs:
        unsigned += bytes([at]) + ap
    unsigned += api["write_var_bytes"](script)
    sign_msg = net + hashlib.sha256(hashlib.sha256(bytes(unsigned)).digest()).digest()

    witnesses = bytearray(api["write_var_int"](len(plan)))
    for kind, priv, ver, _, _ in plan:
        if kind == "sig_valid":
            inv = sb_cls().push_bytes(api["p256_sign_deterministic"](priv, sign_msg)).to_bytes()
        elif kind == "sig_bad":
            inv = sb_cls().push_bytes(api["p256_sign_deterministic"](priv, sign_msg + b"x")).to_bytes()
        elif kind == "sig_nonquick":
            inv = bytes([api["OP"]["NOP"]]) + sb_cls().push_bytes(api["p256_sign_deterministic"](priv, sign_msg)).to_bytes()
        elif kind == "multisig_valid":
            inv = sb_cls().push_bytes(api["p256_sign_deterministic"](ms_priv_of[ms_pubs[0]], sign_msg)).to_bytes()
        elif kind == "multisig_bad":
            inv = sb_cls().push_bytes(bytes(64)).to_bytes()
        elif kind.startswith("contract_empty"):
            inv = sb_cls().push_bytes(bytes(64)).to_bytes()
        else:
            inv = b""
        witnesses += api["write_var_bytes"](inv) + api["write_var_bytes"](ver)

    balances = []
    if plan:
        balances.append({"account": plan[0][3].hex(), "amount": str(rng.choice([0, 100_000_000, 5_000_000_000]))})
    req = {
        "op": "verify_tx",
        "hardfork": rng.choice(["domovoi", "echidna", "faun", "gorgon", "huyao"]),
        "block_index": rng.choice([0, 5]),
        "tx_hex": (bytes(unsigned) + bytes(witnesses)).hex(),
        "gas_balances": balances,
    }
    api["compare_case"]("fuzz", f"fuzz_verify_tx_{idx}", req, cs, rs, failures)


def fuzz_try_structured(
    api: dict[str, Any],
    rng: Any,
    idx: int,
    cs: Any,
    rs: Any,
    failures: list[dict[str, Any]],
) -> None:
    """Random nested TRY/CATCH/FINALLY programs (depth <= 3).

    Covers throws in try/catch/finally bodies, rethrow from catch, finally-only
    handlers that propagate, exceptions crossing CALL frames, uncatchable
    ABORT/ASSERT inside handlers, compound exception objects and slot mutation
    inside handlers, each finished with a deterministic result.
    """
    asm = AsmBuilder(api["OP"], api["ScriptBuilder"])
    counter = [0]

    def fresh(prefix: str) -> str:
        counter[0] += 1
        return f"{prefix}{counter[0]}"

    def stmt(depth: int, in_handler: bool) -> None:
        choice = rng.randint(0, 11)
        if choice <= 3:
            asm.push_int(rng.randint(-5, 50)).op("STLOC0").op("LDLOC0").push_int(1).op("ADD").op("STLOC0")
        elif choice == 4:
            # throw primitive / compound exception (maybe conditionally)
            if rng.random() < 0.5:
                asm.push_str(rng.choice(["e", "boom", ""]))
            else:
                asm.push_int(rng.randint(0, 3)).op("NEWARRAY")
            if rng.random() < 0.4:
                skip = fresh("noth")
                asm.op("LDLOC0").push_int(rng.randint(0, 10)).jump("JMPGT_L", skip)
                asm.op("THROW").label(skip).op("DROP")
            else:
                asm.op("THROW")
        elif choice == 5 and depth < 3:
            emit_try(depth + 1)
        elif choice == 6:
            asm.jump("CALL_L", "sub_throw" if rng.random() < 0.5 else "sub_ok")
        elif choice == 7 and in_handler and rng.random() < 0.15:
            asm.op(rng.choice(["ABORT", "PUSHF"]))
            if asm.sb.buf[-1] == api["OP"]["PUSHF"]:
                asm.op("ASSERT")
        elif choice == 8:
            asm.op("LDLOC1").push_int(rng.randint(0, 9)).op("APPEND")
        else:
            asm.op("NOP")

    def emit_try(depth: int) -> None:
        has_catch = rng.random() < 0.75
        has_finally = (not has_catch) or rng.random() < 0.5
        c_lbl = fresh("c") if has_catch else None
        f_lbl = fresh("f") if has_finally else None
        end = fresh("end")
        asm.try_l(c_lbl, f_lbl)
        for _ in range(rng.randint(1, 3)):
            stmt(depth, False)
        asm.jump("ENDTRY_L", end)
        if c_lbl:
            asm.label(c_lbl)
            r = rng.random()
            if r < 0.25:
                asm.op("THROW")  # rethrow the caught item
            else:
                asm.op("STLOC2")
                for _ in range(rng.randint(0, 2)):
                    stmt(depth, True)
                asm.jump("ENDTRY_L", end)
        if f_lbl:
            asm.label(f_lbl)
            for _ in range(rng.randint(0, 2)):
                stmt(depth, True)
            asm.op("ENDFINALLY")
        asm.label(end)

    asm.op("INITSLOT", bytes([3, 0]))
    asm.op("NEWARRAY0").op("STLOC1")
    for _ in range(rng.randint(1, 3)):
        if rng.random() < 0.7:
            emit_try(1)
        else:
            stmt(0, False)
    asm.op("LDLOC0").op("LDLOC1").op("SIZE").op("LDLOC2").op("ISNULL").push_int(3).op("PACK").op("RET")
    asm.label("sub_throw").push_str("sub").op("THROW")
    asm.label("sub_ok").op("LDLOC0").op("DROP").op("RET")
    script = asm.build(api["ScriptBuilder"])
    hf = rng.choice(["echidna", "faun", "gorgon", "huyao"])
    req = {"op": "exec_script", "hardfork": hf, "script_hex": script.to_hex()}
    api["compare_case"]("fuzz", f"fuzz_try_struct_{idx}_{hf}", req, cs, rs, failures)


def fuzz_transfer_blocks(
    api: dict[str, Any],
    rng: Any,
    idx: int,
    hashes: dict[str, bytes],
    cs: Any,
    rs: Any,
    failures: list[dict[str, Any]],
) -> None:
    """Random multi-block NEP-17 traffic aimed at the Rust fast paths.

    Block 1 funds a small account set from the BFT multisig. Blocks 2..N carry
    random plain GAS/NEO transfer scripts (the shape the direct NEP-17 path
    recognises) mixed with insufficient balances, self transfers, zero and
    negative amounts, transfers to native contracts with/without data, wrong
    signer scopes and multi-call scripts. Every case runs under Auto (receipts),
    noreceipt, verify, canonical and batch, comparing receipts (single), roots
    and final storage.
    """
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, api["hash160"])
    gas_le, neo_le = hashes["GasToken"], hashes["NeoToken"]
    accts = [bytes([0x60 + (idx % 64), i]) + bytes(18) for i in range(5)]

    fund = sb_cls()
    for a in accts:
        fund.call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s, t=a: s.push_bytes(t), lambda s: s.push_int(10_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        fund.call_contract(neo_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s, t=a: s.push_bytes(t), lambda s: s.push_int(1000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
    fund.op("RET")
    blocks = [{"txs": [build_custom_tx(api, [(bft_acct, 0x01)], fund.to_bytes(), sys_fee=5_000_000_000, net_fee=1_000_000, nonce=10_000 + idx).hex()]}]

    nonce = 20_000 + idx * 100
    for _ in range(rng.randint(1, 3)):
        txs = []
        for _ in range(rng.randint(1, 8)):
            sender = rng.choice(accts)
            token = rng.choice([gas_le, gas_le, neo_le])
            to = rng.choice(accts + [sender, hashes["Treasury"], hashes["Notary"], bytes(20)])
            amount = rng.choice([0, 1, 7, 999, 10**8, 10**11, -1])
            data = rng.choice(["null", "null", "int", "bytes"])
            scope = rng.choice([0x01, 0x01, 0x01, 0x00, 0x80])
            from_acct = sender if rng.random() < 0.9 else rng.choice(accts)

            def data_push(s: Any, d: str = data) -> Any:
                if d == "null":
                    return s.op("PUSHNULL")
                if d == "int":
                    return s.push_int(5)
                return s.push_bytes(b"\x01\x02")

            sb = sb_cls().call_contract(token, "transfer", call_all, [
                lambda s, f=from_acct: s.push_bytes(f), lambda s, t=to: s.push_bytes(t),
                lambda s, a=amount: s.push_int(a), data_push,
            ])
            if rng.random() < 0.8:
                sb.op("ASSERT")
            if rng.random() < 0.15:
                sb.call_contract(token, "balanceOf", call_all, [lambda s, f=from_acct: s.push_bytes(f)])
            sb.op("RET")
            nonce += 1
            txs.append(build_custom_tx(api, [(sender, scope)], sb.to_bytes(), sys_fee=rng.choice([20_000_000, 2_000_000, 50]), net_fee=500_000, nonce=nonce).hex())
        blocks.append({"txs": txs})

    base = {"op": "exec_blocks", "hardfork": rng.choice(["faun", "gorgon", "huyao"]), "blocks": blocks}
    api.get("record_tx_scripts", lambda _t: None)([t for b in blocks for t in b["txs"]])

    def strip(d: dict[str, Any], keep_receipts: bool) -> dict[str, Any]:
        out = dict(d)
        if isinstance(out.get("per_block"), list):
            nb = []
            for b in out["per_block"]:
                bc = dict(b)
                if not keep_receipts:
                    bc.pop("tx_results", None)
                elif isinstance(bc.get("tx_results"), list):
                    bc["tx_results"] = [{**{k: v for k, v in t.items() if k != "fault"}, "fault_present": t.get("fault") is not None} for t in bc["tx_results"]]
                nb.append(bc)
            out["per_block"] = nb
        return out

    for mode in ("single", "noreceipt", "verify", "canonical", "batch"):
        req = dict(base, mode=mode)
        cs_res = cs.call(req)
        rs_res = rs.call(req)
        diff = api["first_diff"](strip(cs_res, mode == "single"), strip(rs_res, mode == "single"))
        if diff is not None:
            failures.append({"suite": "fuzz", "name": f"fuzz_transfer_blocks_{idx}_{mode}", "request": req, "diff": diff, "csharp": cs_res, "rust": rs_res})


def fuzz_witness_condition_and_header(
    api: dict[str, Any],
    rng: Any,
    idx: int,
    cs: Any,
    rs: Any,
    failures: list[dict[str, Any]],
) -> None:
    """Seeded fuzzing for WitnessCondition boolean algebra and block Header verification."""
    compare_case = api["compare_case"]
    sb_cls = api["ScriptBuilder"]
    sub = idx % 3
    if sub in (0, 1):
        acct = bytes(rng.getrandbits(8) for _ in range(20))
        action = rng.choice([0x00, 0x01])
        cond = _rand_witness_condition(api, rng, depth=0)
        rule_bytes = bytes([action]) + cond
        if sub == 0:
            raw_signer = acct + bytes([0x80, 0x01]) + rule_bytes
            req = {"op": "verify_signer", "signer_hex": raw_signer.hex()}
            compare_case("fuzz", f"fuzz_wcond_signer_{idx}", req, cs, rs, failures)
        else:
            hf = rng.choice(["faun", "gorgon", "huyao"])
            sb = sb_cls().push_bytes(acct).syscall("System.Runtime.CheckWitness").op("RET")
            req = {
                "op": "exec_script",
                "hardfork": hf,
                "script_hex": sb.to_hex(),
                "signers": [{"account": acct.hex(), "scopes": 0x40, "rules_hex": [rule_bytes.hex()]}],
            }
            compare_case("fuzz", f"fuzz_wcond_exec_{idx}_{hf}", req, cs, rs, failures)
    else:
        hf = rng.choice(["faun", "gorgon", "huyao"])
        prev_hash = bytes(rng.getrandbits(8) for _ in range(32))
        merkle = bytes(rng.getrandbits(8) for _ in range(32))
        timestamp = rng.choice([0, 1000, 1_700_000_000_000, 1_800_000_000_000])
        h_index = rng.choice([0, 1, 2, 10])
        primary_index = rng.randint(0, 9)
        next_cons = bytes(rng.getrandbits(8) for _ in range(20))
        ver = bytes([api["OP"]["PUSHT"]]) if rng.choice([True, False]) else bytes([api["OP"]["PUSHF"]])
        hdr = serialize_header(api, prev_hash, merkle, timestamp, h_index, primary_index, next_cons, b"", ver)
        req = {"op": "verify_header", "hardfork": hf, "header_hex": hdr.hex()}
        compare_case("fuzz", f"fuzz_header_{idx}_{hf}", req, cs, rs, failures)
