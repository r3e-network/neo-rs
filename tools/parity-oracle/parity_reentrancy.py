"""Deep cross-contract reentrancy, TRY/CATCH/FINALLY propagation, Storage.Find mid-iteration mutations, and live hardfork activation parity."""

from __future__ import annotations

import json
import struct
from typing import Any

from parity_contracts import _deploy_hash
from parity_extended import bft_and_committee_accounts, build_custom_tx, build_nef3_with_tokens


class _Asm:
    """Minimal label-resolving assembler wrapping ScriptBuilder."""

    def __init__(self, api: dict[str, Any]) -> None:
        self._op = api["OP"]
        self._sb_cls = api["ScriptBuilder"]
        self._buf = bytearray()
        self._labels: dict[str, int] = {}
        self._fixups: list[tuple[int, int, str]] = []

    def raw_sb(self, fn: Any) -> _Asm:
        sb = self._sb_cls()
        fn(sb)
        self._buf.extend(sb.to_bytes())
        return self

    def op(self, name: str, operand: bytes = b"") -> _Asm:
        self._buf.append(self._op[name])
        if operand:
            self._buf.extend(operand)
        return self

    def syscall(self, name: str) -> _Asm:
        return self.raw_sb(lambda s: s.syscall(name))

    def push_str(self, val: str) -> _Asm:
        return self.raw_sb(lambda s: s.push_str(val))

    def push_bytes(self, val: bytes) -> _Asm:
        return self.raw_sb(lambda s: s.push_bytes(val))

    def push_int(self, val: int) -> _Asm:
        return self.raw_sb(lambda s: s.push_int(val))

    def label(self, name: str) -> _Asm:
        self._labels[name] = len(self._buf)
        return self

    def jump(self, op_name: str, target_label: str) -> _Asm:
        pos = len(self._buf)
        self._buf.append(self._op[op_name])
        self._fixups.append((len(self._buf), pos, target_label))
        self._buf.extend(b"\x00\x00\x00\x00")
        return self

    def try_l(self, catch_label: str | None, finally_label: str | None) -> _Asm:
        pos = len(self._buf)
        self._buf.append(self._op["TRY_L"])
        if catch_label is not None:
            self._fixups.append((len(self._buf), pos, catch_label))
        self._buf.extend(b"\x00\x00\x00\x00")
        if finally_label is not None:
            self._fixups.append((len(self._buf), pos, finally_label))
        self._buf.extend(b"\x00\x00\x00\x00")
        return self

    def offset(self) -> int:
        return len(self._buf)

    def build(self) -> bytes:
        out = bytearray(self._buf)
        for patch_pos, instr_pos, lbl in self._fixups:
            rel = self._labels[lbl] - instr_pos
            struct.pack_into("<i", out, patch_pos, rel)
        return bytes(out)


def _manifest(name: str, methods: list[dict[str, Any]], events: list[dict[str, Any]] | None = None) -> str:
    return json.dumps({
        "name": name,
        "groups": [],
        "features": {},
        "supportedstandards": [],
        "abi": {"methods": methods, "events": events or []},
        "permissions": [{"contract": "*", "methods": "*"}],
        "trusts": [],
        "extra": None,
    }, separators=(",", ":"))


def suite_deep_reentrancy_iterators(
    api: dict[str, Any],
    cs: Any,
    rs: Any,
    hashes: dict[str, bytes],
    failures: list[dict[str, Any]],
) -> int:
    sb_cls = api["ScriptBuilder"]
    call_all = api["CALL_ALL"]
    compare_case = api["compare_case"]
    hash160_fn = api["hash160"]
    bft_acct, comm_acct = bft_and_committee_accounts(sb_cls, hash160_fn)

    cm_le = hashes["ContractManagement"]
    gas_le = hashes["GasToken"]
    policy_le = hashes["PolicyContract"]
    std_le = hashes["StdLib"]

    count = 0

    def check(name: str, req: dict[str, Any], exp_states: list[list[str]] | None = None) -> None:
        nonlocal count
        compare_case("deep-reentrancy-iterators", name, req, cs, rs, failures, expected_tx_states=exp_states)
        count += 1

    # ==================================================================
    # 1. Deep Reentrancy (A -> B -> A) + Cross-Frame TRY/CATCH/FINALLY
    # ==================================================================
    # ReentA.enter(b_hash, mode):
    #   modes:
    #     0 = normal reentrancy: B calls A.enter again, A returns calling script hash == B
    #     1 = un-caught in B, caught in A: A(2) THROW("err2"), unwinds through B to A(1) CATCH + FINALLY
    #     2 = ABORT inside re-entry: must bypass ALL try/catch/finally and rollback entire tx
    #     3 = B catches exception from A(2), writes "b_caught", then re-throws to A(1) CATCH + FINALLY
    #     4 = B calls A.writeCheck() with attenuated CallFlags=READ_STATES (0x01) inside B's TRY/CATCH
    asm_a = _Asm(api)
    # method 0: enter(b_hash: Hash160, mode: Integer) -> Any (offset 0)
    (
        asm_a
        .op("INITSLOT", bytes([1, 2]))  # loc0 = counter / exc
        .syscall("System.Runtime.GetInvocationCounter")
        .op("DUP").op("STLOC0")
        .push_int(1).jump("JMPNE_L", "a_reentered")
        # counter == 1: outer frame
        .op("LDARG1").push_str("a_outer_mode").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .try_l("a_catch", "a_finally")
        .op("LDARG1").syscall("System.Runtime.GetExecutingScriptHash").op("PUSH2").op("PACK")
        .push_int(call_all).push_str("bounce").op("LDARG0").syscall("System.Contract.Call")
        .push_str("a_after_call").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .jump("ENDTRY_L", "a_ret_outer")
        .label("a_catch")
        .op("STLOC0")
        .push_str("caught").push_str("a_caught").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDLOC0").op("PUSH1").op("PACK").push_str("ALog").syscall("System.Runtime.Notify")
        .jump("ENDTRY_L", "a_ret_outer")
        .label("a_finally")
        .push_str("fin").push_str("a_finally").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("ENDFINALLY")
        .label("a_ret_outer")
        .push_int(1).op("RET")
        # counter >= 2: re-entered A
        .label("a_reentered")
        .op("LDARG1").push_str("a_re_mode").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_int(1).jump("JMPEQ_L", "a_do_throw")
        .op("LDARG1").push_int(3).jump("JMPEQ_L", "a_do_throw")
        .op("LDARG1").push_int(2).jump("JMPEQ_L", "a_do_abort")
        # mode 0 (or others): return CallingScriptHash
        .syscall("System.Runtime.GetCallingScriptHash").op("RET")
        .label("a_do_throw")
        .push_str("reent_boom").op("THROW")
        .label("a_do_abort")
        .op("ABORT")
    )
    off_write_chk = asm_a.offset()
    # method 1: writeCheck() -> Integer
    (
        asm_a
        .push_str("bad").push_str("attenuated").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_int(77).op("RET")
    )
    code_a = asm_a.build()
    api.get("record_script", lambda _h: None)(code_a.hex())
    nef_a = build_nef3_with_tokens(api, code_a, [])
    hash_a = _deploy_hash(api, bft_acct, nef_a, "ReentA")
    man_a = _manifest(
        "ReentA",
        [
            {"name": "enter", "parameters": [{"name": "b", "type": "Hash160"}, {"name": "mode", "type": "Integer"}], "returntype": "Any", "offset": 0, "safe": False},
            {"name": "writeCheck", "parameters": [], "returntype": "Integer", "offset": off_write_chk, "safe": False},
        ],
        [{"name": "ALog", "parameters": [{"name": "v", "type": "Any"}]}],
    )

    # ReentB.bounce(a_hash, mode):
    asm_b = _Asm(api)
    (
        asm_b
        .op("INITSLOT", bytes([1, 2]))
        .op("LDARG1").push_str("b_pre").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDARG1").push_int(3).jump("JMPEQ_L", "b_catch_rethrow")
        .op("LDARG1").push_int(4).jump("JMPEQ_L", "b_attenuated")
        # normal call into A.enter(0x00..00, mode)
        .op("LDARG1").push_bytes(bytes(20)).op("PUSH2").op("PACK")
        .push_int(call_all).push_str("enter").op("LDARG0").syscall("System.Contract.Call")
        .op("STLOC0")
        .op("LDLOC0").push_str("b_res").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("LDLOC0").op("RET")
        # mode == 3: B catches A(2)'s THROW, writes "b_caught", then throws a new exception to A(1)
        .label("b_catch_rethrow")
        .try_l("b_c3", None)
        .op("LDARG1").push_bytes(bytes(20)).op("PUSH2").op("PACK")
        .push_int(call_all).push_str("enter").op("LDARG0").syscall("System.Contract.Call")
        .op("DROP").jump("ENDTRY_L", "b_after3")
        .label("b_c3")
        .op("DROP")
        .push_str("yes").push_str("b_caught3").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("from_b").op("THROW")
        .label("b_after3")
        .push_int(0).op("RET")
        # mode == 4: B calls A.writeCheck() with CallFlags::READ_STATES (0x01) inside TRY/CATCH
        .label("b_attenuated")
        .try_l("b_c4", "b_f4")
        .op("NEWARRAY0").push_int(0x01).push_str("writeCheck").op("LDARG0").syscall("System.Contract.Call")
        .push_str("b_w_ok").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .jump("ENDTRY_L", "b_done4")
        .label("b_c4")
        .op("DROP")
        .push_str("denied").push_str("b_caught4").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .jump("ENDTRY_L", "b_done4")
        .label("b_f4")
        .push_str("fin4").push_str("b_fin4").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("ENDFINALLY")
        .label("b_done4")
        .push_int(4).op("RET")
    )
    code_b = asm_b.build()
    api.get("record_script", lambda _h: None)(code_b.hex())
    nef_b = build_nef3_with_tokens(api, code_b, [])
    hash_b = _deploy_hash(api, bft_acct, nef_b, "ReentB")
    man_b = _manifest(
        "ReentB",
        [{"name": "bounce", "parameters": [{"name": "a", "type": "Hash160"}, {"name": "mode", "type": "Integer"}], "returntype": "Any", "offset": 0, "safe": False}],
    )

    sb_deploy_reent = (
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_a), lambda s: s.push_str(man_a)]).op("DROP")
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_b), lambda s: s.push_str(man_b)]).op("DROP")
        .op("RET")
    )
    tx_reent_dep = build_custom_tx(api, [(bft_acct, 0x80)], sb_deploy_reent.to_bytes(), sys_fee=5_000_000_000, nonce=3700)
    reent_txs = [
        build_custom_tx(
            api, [(bft_acct, 0x01)],
            sb_cls().call_contract(hash_a, "enter", call_all, [lambda s: s.push_bytes(hash_b), lambda s, m=mode: s.push_int(m)]).op("DROP").op("RET").to_bytes(),
            sys_fee=500_000_000, nonce=3701 + idx,
        ).hex()
        for idx, mode in enumerate([0, 1, 3, 4, 2])
    ]

    for exec_mode in ("single", "batch"):
        check(
            f"reentrancy_and_exceptions_{exec_mode}",
            {
                "op": "exec_blocks",
                "hardfork": "huyao",
                "mode": exec_mode,
                "blocks": [
                    {"txs": [tx_reent_dep.hex()]},
                    {"txs": reent_txs},
                ],
                "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
            },
            exp_states=[["HALT"], ["HALT", "HALT", "HALT", "FAULT", "FAULT"]] if exec_mode == "single" else None,
        )

    # ==================================================================
    # 2. Storage.Find + FindOptions + Mid-Iteration Mutation Semantics
    # ==================================================================
    asm_it = _Asm(api)
    # method 0: seed()
    sb_seed = sb_cls()
    for k, num, txt in [("p_1", 10, "v1"), ("p_2", 20, "v2"), ("p_3", 30, "v3"), ("p_4", 40, "v4"), ("p_5", 50, "v5")]:
        sb_seed.call_contract(std_le, "serialize", call_all, [lambda s, n=num, t=txt: s.push_str(t).push_int(n).op("PUSH2").op("PACK")])
        sb_seed.push_str(k).syscall("System.Storage.GetContext").syscall("System.Storage.Put")
    # Also seed Local storage keys l_1..l_3 for Storage.Local.Find mid-mutation check
    for k, val in [("l_1", "lv1"), ("l_2", "lv2"), ("l_3", "lv3")]:
        sb_seed.push_str(val).push_str(k).syscall("System.Storage.Local.Put")
    sb_seed.op("RET")
    asm_it.raw_sb(lambda s: s.raw(sb_seed.to_bytes()))

    off_opts = asm_it.offset()
    # method 1: runOpts(opts: Integer) -> puts Iterator items into Notify("Item", v)
    (
        asm_it
        .op("INITSLOT", bytes([1, 1]))
        .op("LDARG0").push_str("p_").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Find")
        .op("STLOC0")
        .label("loop1")
        .op("LDLOC0").syscall("System.Iterator.Next")
        .jump("JMPIFNOT_L", "done1")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Item").syscall("System.Runtime.Notify")
        .jump("JMP_L", "loop1")
        .label("done1")
        .op("RET")
    )

    off_with_start = asm_it.offset()
    # method 2: runWithStart(start: ByteArray, opts: Integer)
    (
        asm_it
        .op("INITSLOT", bytes([1, 2]))
        .op("LDARG1").op("LDARG0").push_str("p_").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.FindWithStart")
        .op("STLOC0")
        .label("loop2")
        .op("LDLOC0").syscall("System.Iterator.Next")
        .jump("JMPIFNOT_L", "done2")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("StartItem").syscall("System.Runtime.Notify")
        .jump("JMP_L", "loop2")
        .label("done2")
        .op("RET")
    )

    off_mid_mut = asm_it.offset()
    # method 3: runMidMutation(opts: Integer)
    # Steps up to 2 items cleanly, mutates p_2b (Put), p_3 (Put overwrite), p_4 (Delete), p_0 (Put behind), then drains remaining!
    (
        asm_it
        .op("INITSLOT", bytes([1, 1]))
        .op("LDARG0").push_str("p_").syscall("System.Storage.GetContext").syscall("System.Storage.Find")
        .op("STLOC0")
        # Step 1 & Step 2
        .op("LDLOC0").syscall("System.Iterator.Next").op("ASSERT")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Mid").syscall("System.Runtime.Notify")
        .op("LDLOC0").syscall("System.Iterator.Next").op("ASSERT")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Mid").syscall("System.Runtime.Notify")
        # Mid-iteration mutations!
        .push_str("new2b").push_str("p_2b").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("upd3").push_str("p_3").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .push_str("p_4").syscall("System.Storage.GetContext").syscall("System.Storage.Delete")
        .push_str("new0").push_str("p_0").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        # Drain remaining items
        .label("loop3")
        .op("LDLOC0").syscall("System.Iterator.Next")
        .jump("JMPIFNOT_L", "done3")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Mid").syscall("System.Runtime.Notify")
        .jump("JMP_L", "loop3")
        .label("done3")
        .op("RET")
    )

    off_local_mut = asm_it.offset()
    # method 4: runLocalMutation()
    (
        asm_it
        .op("INITSLOT", bytes([1, 0]))
        .push_int(0x00).push_str("l_").syscall("System.Storage.Local.Find")
        .op("STLOC0")
        .op("LDLOC0").syscall("System.Iterator.Next").op("ASSERT")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Loc").syscall("System.Runtime.Notify")
        .push_str("lv1b").push_str("l_1b").syscall("System.Storage.Local.Put")
        .push_str("l_2").syscall("System.Storage.Local.Delete")
        .label("loop4")
        .op("LDLOC0").syscall("System.Iterator.Next")
        .jump("JMPIFNOT_L", "done4")
        .op("LDLOC0").syscall("System.Iterator.Value").op("PUSH1").op("PACK").push_str("Loc").syscall("System.Runtime.Notify")
        .jump("JMP_L", "loop4")
        .label("done4")
        .op("RET")
    )

    code_it = asm_it.build()
    api.get("record_script", lambda _h: None)(code_it.hex())
    nef_it = build_nef3_with_tokens(api, code_it, [])
    hash_it = _deploy_hash(api, bft_acct, nef_it, "IterProbe")
    man_it = _manifest(
        "IterProbe",
        [
            {"name": "seed", "parameters": [], "returntype": "Void", "offset": 0, "safe": False},
            {"name": "runOpts", "parameters": [{"name": "opts", "type": "Integer"}], "returntype": "Void", "offset": off_opts, "safe": False},
            {"name": "runWithStart", "parameters": [{"name": "start", "type": "ByteArray"}, {"name": "opts", "type": "Integer"}], "returntype": "Void", "offset": off_with_start, "safe": False},
            {"name": "runMidMutation", "parameters": [{"name": "opts", "type": "Integer"}], "returntype": "Void", "offset": off_mid_mut, "safe": False},
            {"name": "runLocalMutation", "parameters": [], "returntype": "Void", "offset": off_local_mut, "safe": False},
        ],
        [
            {"name": "Item", "parameters": [{"name": "v", "type": "Any"}]},
            {"name": "StartItem", "parameters": [{"name": "v", "type": "Any"}]},
            {"name": "Mid", "parameters": [{"name": "v", "type": "Any"}]},
            {"name": "Loc", "parameters": [{"name": "v", "type": "Any"}]},
        ],
    )

    tx_it_b1 = build_custom_tx(
        api, [(bft_acct, 0x80)],
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_it), lambda s: s.push_str(man_it)]).op("DROP")
        .call_contract(hash_it, "seed", call_all, []).op("DROP")
        .op("RET").to_bytes(),
        sys_fee=5_000_000_000, nonce=3800,
    )
    sb_it_opts = sb_cls()
    for opt in [0x01, 0x02, 0x04 | 0x08, 0x04 | 0x08 | 0x10, 0x04 | 0x08 | 0x20, 0x80 | 0x01]:
        sb_it_opts.call_contract(hash_it, "runOpts", call_all, [lambda s, o=opt: s.push_int(o)]).op("DROP")
    sb_it_opts.call_contract(hash_it, "runWithStart", call_all, [lambda s: s.push_bytes(b"p_3"), lambda s: s.push_int(0x01)]).op("DROP")
    sb_it_opts.call_contract(hash_it, "runWithStart", call_all, [lambda s: s.push_bytes(b"p_3"), lambda s: s.push_int(0x80 | 0x01)]).op("DROP")
    sb_it_opts.op("RET")
    tx_it_opts = build_custom_tx(api, [(bft_acct, 0x01)], sb_it_opts.to_bytes(), sys_fee=500_000_000, nonce=3801)
    tx_it_mid_fwd = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(hash_it, "runMidMutation", call_all, [lambda s: s.push_int(0x01)]).op("DROP").op("RET").to_bytes(), sys_fee=500_000_000, nonce=3802)
    tx_it_mid_bwd = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(hash_it, "runMidMutation", call_all, [lambda s: s.push_int(0x80 | 0x01)]).op("DROP").op("RET").to_bytes(), sys_fee=500_000_000, nonce=3803)
    tx_it_local_mut = build_custom_tx(api, [(bft_acct, 0x01)], sb_cls().call_contract(hash_it, "runLocalMutation", call_all, []).op("DROP").op("RET").to_bytes(), sys_fee=500_000_000, nonce=3804)

    for exec_mode in ("single", "batch"):
        check(
            f"storage_iterators_and_mid_mutations_{exec_mode}",
            {
                "op": "exec_blocks",
                "hardfork": "huyao",
                "mode": exec_mode,
                "blocks": [
                    {"txs": [tx_it_b1.hex()]},
                    {"txs": [tx_it_opts.hex(), tx_it_mid_fwd.hex(), tx_it_local_mut.hex()]},
                    {"txs": [tx_it_mid_bwd.hex()]},
                ],
                "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
            },
            exp_states=[["HALT"], ["HALT", "HALT", "HALT"], ["HALT"]] if exec_mode == "single" else None,
        )

    # ==================================================================
    # 3. Dynamic Mid-Chain Hardfork Activation (HF_Huyao -> HF_Iara @ 3)
    # ==================================================================
    tx_hf_b1 = build_custom_tx(
        api, [(bft_acct, 0x80), (comm_acct, 0x80)],
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [lambda s: s.push_bytes(bft_acct), lambda s: s.push_bytes(comm_acct), lambda s: s.push_int(50_000_000_000), lambda s: s.op("PUSHNULL")]).op("ASSERT")
        .call_contract(policy_le, "activateHardfork", call_all, [lambda s: s.push_str("Iara"), lambda s: s.push_int(2)]).op("DROP")
        .call_contract(policy_le, "getHardforkActivationHeight", call_all, [lambda s: s.push_str("Iara")]).push_int(3).op("EQUAL").op("ASSERT")
        .op("RET").to_bytes(),
        sys_fee=500_000_000, nonce=3900,
    )
    g2_inf = bytes([0xC0]) + bytes(95)
    # Check CryptoLib.bls12381Deserialize(g2_inf) across height 2 (Huyao), 3 (Iara activation), 4 (post-Iara)
    def hf_probe_tx(nonce: int) -> str:
        sb = (
            sb_cls()
            .call_contract(policy_le, "getHardforkActivationHeight", call_all, [lambda s: s.push_str("Iara")]).op("DROP")
            .call_contract(hashes["CryptoLib"], "bls12381Deserialize", call_all, [lambda s: s.push_bytes(g2_inf)]).op("DROP")
            .op("RET")
        )
        return build_custom_tx(api, [(bft_acct, 0x01)], sb.to_bytes(), sys_fee=500_000_000, nonce=nonce).hex()

    for exec_mode in ("single", "batch"):
        check(
            f"dynamic_hardfork_huyao_to_iara_{exec_mode}",
            {
                "op": "exec_blocks",
                "hardfork": "huyao",
                "mode": exec_mode,
                "blocks": [
                    {"txs": [tx_hf_b1.hex()]},
                    {"txs": [hf_probe_tx(3901)]},
                    {"txs": [hf_probe_tx(3902)]},
                    {"txs": [hf_probe_tx(3903)]},
                ],
                "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
            },
            exp_states=[["HALT"], ["FAULT"], ["HALT"], ["HALT"]] if exec_mode == "single" else None,
        )

    # ==================================================================
    # 4. Re-entrant ContractManagement.destroy during onNEP17Payment
    #    (Gorgon+ BlockAccountInternal -> VoteInternal -> GAS.Mint -> onNEP17Payment)
    # ==================================================================
    neo_le = hashes["NeoToken"]
    # Contract ReentDestroy:
    # - doDestroy(): calls ContractManagement.destroy()
    # - onNEP17Payment(from, amount, data): if mode_storage == 1, re-entrantly calls ContractManagement.destroy()
    # - setReentrant(flag): stores flag in storage key "re"
    asm_rd = _Asm(api)
    # offset 0: doDestroy() -> Void
    (
        asm_rd
        .op("NEWARRAY0").push_int(call_all).push_str("destroy").push_bytes(cm_le).syscall("System.Contract.Call").op("DROP")
        .op("RET")
    )
    off_rd_set = asm_rd.offset()
    # setReentrant(flag: Integer) -> Void
    (
        asm_rd
        .op("INITSLOT", bytes([0, 1]))
        .op("LDARG0").push_str("re").syscall("System.Storage.GetContext").syscall("System.Storage.Put")
        .op("RET")
    )
    off_rd_pay = asm_rd.offset()
    # onNEP17Payment(from, amount, data) -> Void
    (
        asm_rd
        .op("INITSLOT", bytes([0, 3]))
        .push_str("re").syscall("System.Storage.GetReadOnlyContext").syscall("System.Storage.Get")
        .op("DUP").op("ISNULL").jump("JMPIF_L", "rd_pay_done")
        .push_int(1).op("NUMEQUAL").jump("JMPIFNOT_L", "rd_pay_ret")
        .op("NEWARRAY0").push_int(call_all).push_str("destroy").push_bytes(cm_le).syscall("System.Contract.Call").op("DROP")
        .op("RET")
        .label("rd_pay_done")
        .op("DROP")
        .label("rd_pay_ret")
        .op("RET")
    )
    code_rd = asm_rd.build()
    api.get("record_script", lambda _h: None)(code_rd.hex())
    nef_rd = build_nef3_with_tokens(api, code_rd, [])
    hash_rd = _deploy_hash(api, bft_acct, nef_rd, "ReentDestroy")
    man_rd = _manifest(
        "ReentDestroy",
        [
            {"name": "doDestroy", "parameters": [], "returntype": "Void", "offset": 0, "safe": False},
            {"name": "setReentrant", "parameters": [{"name": "flag", "type": "Integer"}], "returntype": "Void", "offset": off_rd_set, "safe": False},
            {
                "name": "onNEP17Payment",
                "parameters": [
                    {"name": "from", "type": "Hash160"},
                    {"name": "amount", "type": "Integer"},
                    {"name": "data", "type": "Any"},
                ],
                "returntype": "Void",
                "offset": off_rd_pay,
                "safe": False,
            },
        ],
    )
    # Block 1: deploy ReentDestroy and fund it with 10 NEO (not re-entrant yet)
    tx_rd_b1 = build_custom_tx(
        api, [(bft_acct, 0x80)],
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(nef_rd), lambda s: s.push_str(man_rd)]).op("DROP")
        .call_contract(neo_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s: s.push_bytes(hash_rd),
            lambda s: s.push_int(10),
            lambda s: s.op("PUSHNULL"),
        ]).op("ASSERT")
        .op("RET").to_bytes(),
        sys_fee=5_000_000_000, nonce=3910,
    )
    # Block 2 (non-reentrant destroy with unclaimed GAS): must HALT on both gorgon and huyao
    tx_rd_destroy_ok = build_custom_tx(
        api, [(bft_acct, 0x01)],
        sb_cls().call_contract(hash_rd, "doDestroy", call_all, []).op("DROP").op("RET").to_bytes(),
        sys_fee=500_000_000, nonce=3911,
    )
    # Block 2 (reentrant destroy): enable reentrancy then call doDestroy() -> inner destroy adds
    # Prefix_BlockedAccount[hash_rd], so outer SnapshotCache.Add MUST FAULT on Gorgon!
    tx_rd_destroy_reent = build_custom_tx(
        api, [(bft_acct, 0x01)],
        sb_cls()
        .call_contract(hash_rd, "setReentrant", call_all, [lambda s: s.push_int(1)]).op("DROP")
        .call_contract(hash_rd, "doDestroy", call_all, []).op("DROP")
        .op("RET").to_bytes(),
        sys_fee=500_000_000, nonce=3912,
    )
    for hf in ("gorgon", "huyao"):
        check(
            f"destroy_with_unclaimed_gas_{hf}",
            {
                "op": "exec_blocks",
                "hardfork": hf,
                "mode": "single",
                "blocks": [
                    {"txs": [tx_rd_b1.hex()]},
                    {"txs": [tx_rd_destroy_ok.hex()]},
                ],
                "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
            },
            exp_states=[["HALT"], ["HALT"]],
        )
    check(
        "reentrant_destroy_on_nep17_payment_gorgon_fault",
        {
            "op": "exec_blocks",
            "hardfork": "gorgon",
            "mode": "single",
            "blocks": [
                {"txs": [tx_rd_b1.hex()]},
                {"txs": [tx_rd_destroy_reent.hex()]},
            ],
            "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
        },
        exp_states=[["HALT"], ["FAULT"]],
    )

    # ==================================================================
    # 5. TemporaryStorage PostPersist expiry in simple-GAS-transfer block
    #    (verifies SimpleTxFastState never skips TemporaryStorage cleanup)
    # ==================================================================
    temp_le = hashes["TemporaryStorage"]
    ts_put = (
        sb_cls()
        .op("INITSLOT", bytes([0, 1]))
        .call_contract(temp_le, "put", call_all, [
            lambda s: s.push_bytes(b"fk"),
            lambda s: s.push_bytes(b"fv"),
            lambda s: s.op("LDARG0"),
        ]).op("DROP")
        .op("RET")
        .to_bytes()
    )
    ts_get_off = len(ts_put)
    ts_get = (
        sb_cls()
        .call_contract(temp_le, "get", call_all, [lambda s: s.push_bytes(b"fk")])
        .op("RET")
        .to_bytes()
    )
    ts_code = ts_put + ts_get
    api.get("record_script", lambda _h: None)(ts_code.hex())
    ts_nef = build_nef3_with_tokens(api, ts_code, [])
    ts_hash = _deploy_hash(api, bft_acct, ts_nef, "TempSimpleFast")
    ts_man = _manifest(
        "TempSimpleFast",
        [
            {"name": "putExp", "parameters": [{"name": "ttl", "type": "Integer"}], "returntype": "Void", "offset": 0, "safe": False},
            {"name": "getExp", "parameters": [], "returntype": "ByteArray", "offset": ts_get_off, "safe": True},
        ],
    )
    t_ts_b1 = 1_700_000_015_000
    t_ts_b2 = t_ts_b1 + 30_000
    t_ts_b3 = t_ts_b2 + 15_000
    tx_ts_b1 = build_custom_tx(
        api, [(bft_acct, 0x80)],
        sb_cls()
        .call_contract(cm_le, "deploy", call_all, [lambda s: s.push_bytes(ts_nef), lambda s: s.push_str(ts_man)]).op("DROP")
        .call_contract(ts_hash, "putExp", call_all, [lambda s: s.push_int(t_ts_b1 + 5_000)]).op("DROP")
        .op("RET").to_bytes(),
        sys_fee=5_000_000_000, nonce=3920,
    )
    # Block 2: ONLY a plain GAS.transfer (canonical SimpleTxFastState candidate!)
    plain_recip = bytes([0x61]) * 20
    tx_ts_b2_simple_gas = build_custom_tx(
        api, [(bft_acct, 0x01)],
        sb_cls()
        .call_contract(gas_le, "transfer", call_all, [
            lambda s: s.push_bytes(bft_acct),
            lambda s: s.push_bytes(plain_recip),
            lambda s: s.push_int(1_000_000),
            lambda s: s.op("PUSHNULL"),
        ]).op("ASSERT").to_bytes(),
        sys_fee=50_000_000, nonce=3921,
    )
    tx_ts_b3_check = build_custom_tx(
        api, [(bft_acct, 0x01)],
        sb_cls()
        .call_contract(ts_hash, "getExp", call_all, []).op("ISNULL").op("ASSERT")
        .op("RET").to_bytes(),
        sys_fee=50_000_000, nonce=3922,
    )
    for exec_mode in ("single", "batch"):
        check(
            f"temp_storage_expiry_simple_gas_transfer_block_{exec_mode}",
            {
                "op": "exec_blocks",
                "hardfork": "huyao",
                "mode": exec_mode,
                "blocks": [
                    {"timestamp": t_ts_b1, "txs": [tx_ts_b1.hex()]},
                    {"timestamp": t_ts_b2, "txs": [tx_ts_b2_simple_gas.hex()]},
                    {"timestamp": t_ts_b3, "txs": [tx_ts_b3_check.hex()]},
                ],
                "gas_balances": [{"account": bft_acct.hex(), "amount": "500000000000"}],
            },
            exp_states=[["HALT"], ["HALT"], ["HALT"]] if exec_mode == "single" else None,
        )

    return count
