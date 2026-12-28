# Cross-client measurements from 26 December 2026

This table preserves the results [published with revision 606b3b284](https://github.com/r3e-network/neo-rs/blob/606b3b284576078707fb29bd295682faf99b5be6/README.md).
The report compares warmed-up incremental throughput on one x86-64 workstation
for release builds of neo-rs, neo-go v0.125.0 and Neo C# v3.11.6 on .NET 10.
The rates come from changes in work divided by changes in elapsed time.
The comparison column uses the same harness. Other engine modes are shown
separately. Each row lists the check recorded for that workload.

These figures predate v1.3.0. They cannot establish end-to-end network
throughput, sync duration, or equivalence across all historical blocks.
For new measurements use the [regression guide](../BENCHMARK_REGRESSION.md)
and record the build, inputs, storage settings and machine.

[Chart](../../assets/three_way_benchmark.png) · [Dark SVG](../../assets/three_way_benchmark_dark.svg) · [Light SVG](../../assets/three_way_benchmark_light.svg)

| ID | Workload (Unit) | 3-Way Parity Check | `neo-cli` (C# `v3.11.6`) | `neo-go` (`v0.125.0`) | `neo-rs` (Same-Harness Mode) | `neo-rs` Extra Modes | Speedup (`vs C#` / `vs Go`) |
| :--- | :--- | :--- | ---: | ---: | ---: | :--- | :---: |
| **BM-1** | NeoVM Compute Loop (`MIPS`, 19 ops/iter) | `HALT` / `gas=40716040` | `24.51` (`40,793.3 µs`) | `27.40` (`36,495.8 µs`) | **`16,352.24`** (`61.2 µs`) | — | **`667.2x` / `596.8x`** |
| **BM-2** | `StdLib` Serialize + Deserialize (`ops/s`) | `HALT` / `gas=898129444` | `37,102` (`26.95 µs`) | `205,335` (`4.87 µs`) | **`2,722,274`** (`0.37 µs`) | — | **`73.4x` / `13.26x`** |
| **BM-3** | On-Chain P-256 ECDSA + SHA256 (`verifies/s`) | `HALT` / `gas=498592593` | `8,753` (`114.25 µs`) | `21,660` (`46.17 µs`) | **`360,815`** (`2.77 µs`) | — | **`41.2x` / `16.66x`** |
| **BM-4** | Empty Block Persist + MPT `StateRoot` (`blk/s`) | `3c9a6631f6..` | `1,793` (`557.72 µs`) | `27,012` (`37.02 µs`) | **`178,971`** (`5.59 µs`) | Canonical: `120,431` (`8.30 µs`)<br>Batch Fast: `171,336` (`5.84 µs`) | **`99.8x` / `6.63x`** |
| **BM-5** | NEP-17 `GasToken.transfer` + MPT (`TPS`, 20 tx/blk) | `9e13a80378..` | `12,714` (`78.65 µs`) | `100,205` (`9.98 µs`) | **`465,062`** (`2.15 µs`) | Canonical\*: `128,580` (`7.78 µs`)<br>Batch Fast\*: `277,508` (`3.60 µs`)<br>Batch MDBX\*: `111,251` (`8.99 µs`) | **`36.6x` / `4.64x`** |
| **BM-6** | Contract Storage + Iterator + MPT (`TPS`, 12 tx/blk) | `8eb83a758e..` | `4,540` (`220.28 µs`) | `18,091` (`55.28 µs`) | **`84,481`** (`11.84 µs`) | Canonical\*: `71,470` (`13.99 µs`)<br>Batch+Block-STM\*: `57,500` (`17.39 µs`) | **`18.6x` / `4.67x`** |
| **BM-7a** | Mempool Cold ECDSA + Sort (`tx/s`, unseen sigs) | `230/230`, 0 hits | `8,269` (`120.94 µs`) | `20,240` (`49.41 µs`) | **`139,256`** (`7.18 µs`) | — | **`16.8x` / `6.88x`** |
| **BM-7b** | Mempool Warm `SignatureCache` + Sort (`tx/s`) | `230/230`, hit | `8,115` (`123.22 µs`) | `20,609` (`48.52 µs`) | **`385,134`** (`2.60 µs`) | — | **`47.5x` / `18.69x`** |
| **BM-8** | MPT Proof `getproof` + `verifyproof` RPC (`QPS`) | `440/440` proofs | `9,788` (`102.17 µs`) | `77,193` (`12.96 µs`) | **`337,781`** (`2.96 µs`) | — | **`34.5x` / `4.38x`** |
