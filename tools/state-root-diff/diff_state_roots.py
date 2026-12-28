#!/usr/bin/env python3
"""Compare a contiguous Rust replay with independent block and state roots."""

import argparse
import json
from pathlib import Path
import re
import sys


def unique_fields(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON field")
    return obj


def height(value):
    if type(value) is not int or not 0 <= value <= 0xFFFFFFFF:
        raise ValueError("expected a u32 height")
    return value


def hash256(value):
    if not isinstance(value, str) or not re.fullmatch(r"(?:0[xX])?[a-fA-F0-9]{64}", value):
        raise ValueError("expected a 32-byte hex hash")
    return "0x" + value[-64:].lower()


def load_state_roots(path, *, replay=False):
    with path.open(encoding="utf-8") as source:
        data = json.load(source, object_pairs_hook=unique_fields)
    if not isinstance(data, dict) or not isinstance(data.get("state_roots"), list):
        raise ValueError(f"{path}: expected a state_roots array")
    roots = {}
    for row in data["state_roots"]:
        if not isinstance(row, dict):
            raise ValueError(f"{path}: expected an object per height")
        index = height(row.get("height"))
        if index in roots:
            raise ValueError(f"{path}: duplicate height {index}")
        roots[index] = (hash256(row.get("block_hash")), hash256(row.get("state_root_hash")))
    if replay:
        if not roots:
            raise ValueError("empty Rust replay")
        start = height(data.get("start_height", min(roots)))
        end = height(data.get("end_height", max(roots)))
        if min(roots) != start or max(roots) != end or len(roots) != end - start + 1:
            raise ValueError("Rust replay does not cover its contiguous height range")
    return roots


def compare_state_roots(rust_path, csharp_path, output_path):
    rust = load_state_roots(rust_path, replay=True)
    reference = load_state_roots(csharp_path)
    missing = mismatches = 0
    examples = []
    for index in range(min(rust), max(rust) + 1):
        local = rust[index]
        other = reference.get(index)
        if other == local:
            continue
        if other is None:
            missing += 1
        else:
            mismatches += 1
        if len(examples) < 10:
            examples.append((index, local, other))

    matching = len(rust) - missing - mismatches
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("w", encoding="utf-8") as out:
        out.write("# Neo-rs 状态根差分报告\n\n")
        out.write(f"- Rust 重放范围 {min(rust)}–{max(rust)}，共 {len(rust)} 个区块\n")
        out.write(f"- 区块哈希和状态根均一致 {matching}\n")
        out.write(f"- C# 参考缺失 {missing}\n")
        out.write(f"- 区块哈希或状态根不符 {mismatches}\n")
        if examples:
            out.write("\n## 前十个存在差异或缺失的高度\n")
        for index, local, other in examples:
            out.write(f"\n### 高度 {index}\n\n")
            out.write(f"- Rust 区块 {local[0]}，状态根 {local[1]}\n")
            if other is None:
                out.write("- C# 参考缺失\n")
            else:
                out.write(f"- C# 区块 {other[0]}，状态根 {other[1]}\n")
    print(f"Compared {len(rust)} blocks: {matching} matched, {missing} missing, {mismatches} mismatched")
    return matching == len(rust)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_state_roots", type=Path)
    parser.add_argument("csharp_state_roots", type=Path)
    parser.add_argument("output_report", type=Path)
    args = parser.parse_args()
    try:
        output = args.output_report
        for source in (args.rust_state_roots, args.csharp_state_roots):
            if output.exists() and output.samefile(source):
                raise ValueError("report path must differ from both input files")
        return 0 if compare_state_roots(args.rust_state_roots, args.csharp_state_roots, output) else 1
    except (OSError, ValueError) as error:
        print(f"Comparison failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
