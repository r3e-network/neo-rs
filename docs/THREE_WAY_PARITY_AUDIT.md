# Neo N3 三方协议一致性审计报告（C# `v3.11.3` × NeoGo `v0.124.0` × `neo-rs`）

本报告基于全仓 18-op 对称差分引擎（`tools/parity-oracle/run_3way_check.py`）、双端 C# 回归套件（`tools/parity-oracle/run_parity_suite.py`）以及 24 核覆盖率引导三方模糊测试器（`tools/parity-fuzz`）在 Windows MSVC 环境下的实测输出整理，所有计数与源码行号均来自本地真实运行与源码核对。

## 1. 能力协商矩阵与测试环境

| 客户端 | 版本 | 支持硬分叉 | 对称操作 (`ops`) | 参考源码树 |
| --- | --- | --- | --- | --- |
| `csharp-neo` | `3.11.3` | 10（`pre_aspidochelone`..`iara`） | 18（含 `capabilities`） | `D:\Git\neo-core-v3.11.3`、`D:\Git\neo-node-v3.11.3` |
| `neo-go` | `0.124.0` | 9（`pre_aspidochelone`..`huyao`） | 18（含 `capabilities`） | `D:\Git\neo-go` |
| `neo-rs` | `0.1.0` | 10（`pre_aspidochelone`..`iara`） | 18（含 `capabilities`） | `d:\Git\neo-rs` |

- 三方共同硬分叉交集为 **9 个**（`pre_aspidochelone`..`huyao`）；`iara` 在三方结果中自动剥离为 `version_lag`。
- 18 个对称 `ops`：`capabilities`, `native_surface`, `exec_script`, `exec_block`, `exec_blocks`, `parse_manifest`, `verify_signer`, `verify_tx`, `verify_header`, `p2p_decode`, `dbft_decode`, `consensus_fsm`, `mempool_sim`, `oracle_filter`, `oracle_policy`, `rpc_batch`, `state_rpc_batch`, `plugins_rpc_batch`。
- 报告产物：`tools/parity-oracle/last_3way_report.json`（`seed=20261220`, `fuzz_count=5000`, `elapsed_seconds=45.15`）。

## 2. 确定性三方五态三角裁决汇总

### 2.1 修复前后变化

| 指标 | 修复前 | 修复后（当前实测） | 说明 |
| --- | ---: | ---: | --- |
| `total` | 14,781 | 14,781 | 23 个子套件总用例数 |
| `version_lag` | 490 | 490 | `iara` 硬分叉版本差（NeoGo `0.124.0` 暂不支持） |
| `ALL_MATCH` | 10,640 | **10,679** | 三方严格一致（+39） |
| `RS_OUTLIER` | 49 | **10** | 全部收敛为单一 `rust-stricter` 簇（`Ping`/`Pong` 尾随字节） |
| `GO_OUTLIER` | — | **3,537** | `CS == RS != GO`（见第 5.3 节） |
| `CS_OUTLIER` | — | **55** | 全部为 `p2p_decode` 宽松解析（见第 5.2 节） |
| `THREE_WAY_SPLIT` | 16 | **3** | `dbft_decode` ×2、`plugins_rpc_batch` ×1（-13） |
| `harness_error` | — | **7** | `exec_blocks` 负手续费测试夹具 ×5 + `neo-go` `rpcsrv` panic ×2 |
| `l2_exception_bytes` | — | **30** | L2 捕获异常字节串差异（11 种唯一模式，均 `CS == RS != GO`） |
| `l3_wire_partitions` | — | **1,480** | L3 线协议拒收/放行分歧向量 |
| `proof_xcheck_issues` | — | **0** | 6 向 Merkle proof 交叉验证零失败 |
| `cluster_count` | — | **145** | 根因聚类总数 |

### 2.2 分套件结果

| 子套件 | `ALL_MATCH` | `GO_OUTLIER` | `CS_OUTLIER` | `RS_OUTLIER` | `THREE_WAY_SPLIT` | `version_lag` | `harness_error` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `block-persist` | 0 | 18 | 0 | 0 | 0 | 1 | 0 |
| `codec` | 2,202 | 747 | 55 | 10 | 2 | 0 | 0 |
| `consensus-fsm` | 2 | 5 | 0 | 0 | 0 | 0 | 0 |
| `contract-lifecycle` | 7 | 16 | 0 | 0 | 0 | 0 | 0 |
| `deep-reentrancy-iterators` | 0 | 11 | 0 | 0 | 0 | 0 | 0 |
| `fuzz` | 3,078 | 2,478 | 0 | 0 | 0 | 0 | 0 |
| `governance` | 0 | 5 | 0 | 0 | 0 | 0 | 0 |
| `hardfork-matrix` | 3,604 | 84 | 0 | 0 | 0 | 461 | 0 |
| `header-tx-attrs` | 7 | 11 | 0 | 0 | 0 | 0 | 0 |
| `manifest-codec` | 3 | 12 | 0 | 0 | 0 | 0 | 0 |
| `mempool` | 35 | 49 | 0 | 0 | 0 | 0 | 0 |
| `native-surface` | 0 | 9 | 0 | 0 | 0 | 1 | 0 |
| `natives` | 127 | 17 | 0 | 0 | 0 | 27 | 0 |
| `negative-matrix` | 968 | 24 | 0 | 0 | 0 | 0 | 0 |
| `opcodes` | 466 | 5 | 0 | 0 | 0 | 0 | 0 |
| `oracle-crypto-stdlib` | 51 | 4 | 0 | 0 | 0 | 0 | 0 |
| `oracle-filter` | 77 | 6 | 0 | 0 | 0 | 0 | 0 |
| `plugins-rpc` | 1 | 0 | 0 | 0 | 1 | 0 | 0 |
| `rpc` | 1 | 0 | 0 | 0 | 0 | 0 | 1 |
| `state-rpc` | 1 | 1 | 0 | 0 | 0 | 0 | 1 |
| `stm-conflict-fuzz` | 0 | 3 | 0 | 0 | 0 | 0 | 0 |
| `syscalls` | 49 | 1 | 0 | 0 | 0 | 0 | 0 |
| `system-blocks` | 0 | 31 | 0 | 0 | 0 | 0 | 5 |

### 2.3 双端 C# `v3.11.3` 回归验证

- 全量 28 套套件执行 `run_parity_suite.py --release --suite all --fuzz-count 5000`：**`24,409 passed, 0 failed`（`33.59s`）**。
- 覆盖门禁（C# 动态执行统计）：`HALT` `opcodes=196/196, syscalls=43/43, natives=127/127`；`FAULT` `opcodes=116/196, syscalls=43/43, natives=127/127`；`JIT 4-way`: `ir_executed=314, jit_executed=314`（`jit-verify` `9,836/9,836`）。

## 3. 本轮已闭环的 `RS_OUTLIER` 与 Harness 修复

1. **`neo-consensus` `purged > f` 预提案协调与 C# / NeoGo 对齐**：`neo-consensus/src/service/handlers/prepare.rs:171-183` 与 C# `v3.11.3` `ReconcilePreProposalPayloads` 及 NeoGo `dbft` 保持一致（清理冲突的预提案 `PrepareResponse` 并打 `warn!` 告警日志，不再单方面发送 `ChangeView(BlockRejectedByPolicy)`）。单测 `neo-consensus/src/service/tests/safety.rs` 与差分用例 `parity_consensus_fsm.py` 均已更新并通过。
2. **`neo-p2p` 入站压缩校验与 C# / NeoGo 对齐**：`neo-p2p/src/p2p/protocol_message.rs:533-539` 移除入站 `!command.allows_compression()` 硬拒绝，与 C# `Message.cs:125-128` 及 NeoGo `pkg/network/message.go:130-136` 一致（仅出站限制可压缩命令），同时严格保留 `command_max_uncompressed_payload_size` 预分配上限防解压炸弹。
3. **`tools/parity-oracle/src/codec_ops.rs:123-140`**：`PrepareRequest` 解码改用 `deserialize_body_bounded(..., u16::MAX as usize)`，使截断报文返回 `ok: false`，结构合法但超过 `max_tx` 的报文返回 `ok: true, verify: false` 与完整 `canonical_hex`（消除了 30 条 `dbft_decode` `RS_OUTLIER` 与 14 条 `THREE_WAY_SPLIT`）。
4. **`tools/parity-oracle/src/rpc_ops.rs`**：`state_rpc_batch` 在 `per_block[]` 补齐 `state_root`（64 位小写 hex）。
5. **`go-oracle` 死锁修复与 `neo-parity-fuzz` 吞吐优化**：`tools/parity-oracle/go-oracle/{rpc_state_ops.go, mempool_ops.go, consensus_fsm_ops.go}` 补齐 `go bc.Run(); defer bc.Close()` 避免 `bc.events <-` 死锁；`tools/parity-fuzz/src/oracle_pool.rs` 在 `normalize_l1` 剥离空 `tx_results: []`；`tools/parity-fuzz/src/targets.rs` 将 `MdbxStore::open` 采样节流至约 1/500 迭代。

## 4. 24 核覆盖率引导三方模糊测试（`neo-parity-fuzz`）

命令：`target\release\neo-parity-fuzz.exe fuzz --target all --iterations 24000 --threads 24 --oracle-verify-cap 200 --out-dir tools\parity-oracle\divergences`

合计：**`168,000` 次执行 / `1,400` 次三方验证 / `0` 内部不一致**（`Interpreter == RegisterIR == Cranelift JIT`，`Trie == HashBottomUp == PathBottomUp == MDBX`）。

| 目标 | 执行次数 | 耗时 | 吞吐 (`exec/s`) | 活跃边 (`edges`) | 内部 bug | `ALL_MATCH` | `RS` | `GO` | `CS` | `SPLIT` | `herr` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `vm_cfg_and_compounds` | 24,000 | 0.12s | 205,176 | 23,923 | 0 | 200 | 0 | 0 | 0 | 0 | 0 |
| `stdlib_crypto_json` | 24,000 | 0.01s | 4,225,277 | 19 | 0 | 146 | 0 | 54 | 0 | 0 | 0 |
| `stateful_multiblock` | 24,000 | 0.01s | 1,665,382 | 47 | 0 | 0 | 0 | 200 | 0 | 0 | 0 |
| `mpt_trie_and_proofs` | 24,000 | 0.05s | 468,524 | 33 | 0 | 0 | 0 | 200 | 0 | 0 | 0 |
| `dbft_mixed_mesh` | 24,000 | 0.01s | 1,685,582 | 10 | 0 | 27 | 0 | 34 | 0 | 139 | 0 |
| `mempool_and_fees` | 24,000 | 0.01s | 4,090,606 | 2 | 0 | 0 | 0 | 200 | 0 | 0 | 0 |
| `wire_partition_and_rpc` | 24,000 | 0.01s | 3,950,422 | 97 | 0 | 86 | 8 | 92 | 7 | 3 | 4 |

### 最小化复现（`shrink`）实测产物

使用 `neo-parity-fuzz.exe shrink` 生成的两份最小化 PoC（已验证输出于 `tools/parity-oracle/divergences/`）：

- **`CS_OUTLIER`**：`csharp_bugs/wire_partition_and_rpc_106e47235b95_1797720434417.shrunk.json`（`p2p_decode`，`msg_hex = "020110d604a9765864ffd3a10c8b293c850eda"`，向 `Verack` 注入 16 字节载荷，C# 返回 `ok: true`，Go 与 Rust 均拒收）。
- **`GO_OUTLIER`**：`neogo_bugs/stdlib_crypto_json_0b28ec3bf4aa_1797720427237.shrunk.json`（8 条 VM 指令反汇编，调用 `StdLib.base64UrlEncode` 传入非法 UTF-8 字节 `0x9e`，C# 与 Rust 均 `FAULT` `fee=101444`，NeoGo 返回 `HALT` `fee=101509`）。

## 5. 跨客户端差异根因台账

### 5.1 `RS_OUTLIER`（确定性 `10` / 模糊 `8` — 均为单一 `rust-stricter` 规则）

| 簇指纹 | 数量 | 位置 | 行为对比 | 风险与处理策略 |
| --- | ---: | --- | --- | --- |
| `c6b1a08266b0` | 10（确定性）+ 8（模糊） | `neo-p2p/src/p2p/protocol_message.rs:610`、`tools/parity-oracle/parity_codec.py:288,311` | `Ping`（cmd `24`）/ `Pong`（cmd `25`）定长载荷后附带尾随字节时，C# 与 NeoGo 忽略尾随字节并 `ok: true`，`neo-rs` 返回 `trailing bytes present after payload deserialization` | **零共识分叉风险**；合法 C#/Go 节点不会发出此类畸形帧。保留严格拒绝作为防畸形/防延展性策略（已列入 `rust-stricter` `trailing_bytes_inside_payload`）。 |

### 5.2 `CS_OUTLIER`（确定性 `55` / 模糊 `7`）

| 类别 | 数量 | 精确源码定位 | 差异描述与风险 |
| --- | ---: | --- | --- |
| `p2p_decode` 宽松帧接受（簇 `7159e6023014`） | 55（确定性） | C# `D:\Git\neo-core-v3.11.3\src\Neo\Network\P2P\Message.cs:118-144`；Go `D:\Git\neo-go\pkg\network\message.go:107-125,177-186` | 接受保留 flags（如 `0x9d`）、载荷尾随字节及非空 `Verack`/`GetAddr`/`FilterClear`（见 `case_4966`/`case_5038`/`case_5046`）。 |
| `p2p_decode` 无载荷命令附带载荷（模糊新捕获） | 5（模糊） | 同上（`CMDVerack`=1、`CMDGetAddr`=16、`CMDFilterClear`=50） | 如 `020110...`（`Verack` 附带 16B）、`021004...`（`GetAddr` 4B）、`003207...`（`FilterClear` 7B）：C# `ok: true`，Go 与 Rust 均 `ok: false`。 |
| `oracle_policy` `is_internal_ip("198.18.0.1")`（模糊新捕获） | 2（模糊） | C# `D:\Git\neo-node-v3.11.3\plugins\OracleService\Helper.cs:69-80`；Go `D:\Git\neo-go\pkg\services\oracle\network.go:24` | C# `IsInternal` 缺少 RFC 2544 基准测试网段 `198.18.0.0/15`，返回 `false`；Go 与 Rust 均正确拦截并返回 `true`（潜在 SSRF 策略缺口）。 |

### 5.3 `GO_OUTLIER` 与 `L2` 关键发现（`CS == RS != GO`）

| 类别 | 样本/数量 | 精确源码定位 | 差异描述与主网分叉风险 |
| --- | --- | --- | --- |
| **`StdLib.base64UrlEncode` / `base64UrlDecode` UTF-8 语义分歧** | `stdlib_crypto_json` 54（模糊）+ `natives` `case_686` ×4 | C# `D:\Git\neo-core-v3.11.3\src\Neo\SmartContract\Native\StdLib.cs:147-161`；Go `D:\Git\neo-go\pkg\core\native\std.go:355-370`；Rust `neo-execution/src/native/std_lib/encoding.rs:18-23`、`mod.rs:347-356` | **高危链上状态根分叉风险**：C# 与 Rust 对 `Encode` 拒绝非法 UTF-8（`FAULT` `fee=101444`），对 `Decode("-__-")` 替换为 `U+FFFD`（`efbfbdefbfbdefbfbd`）；NeoGo 按原始字节处理（`HALT` `fee=101509` / 返回 `fbfffe`）。 |
| **`CryptoLib.bls12381Deserialize` 非法点放行** | 簇 `dbcce6ca3bcc` ×27（含 `case_692`） | Go `D:\Git\neo-go\pkg\core\native\crypto.go:368-379` | **高危链上状态根分叉风险**：C# 与 Rust 均 `FAULT`（`fee=31658385`），NeoGo 返回 `HALT`（`fee=47487640`）。 |
| **`StdLib.jsonSerialize` 非 ASCII / Emoji 转义差异** | `L2` `case_9267` 等 | Go `D:\Git\neo-go\pkg\vm\stackitem\json.go:173` | **高危链上状态根分叉风险**：`["😀",...]` 在 C# 与 Rust 输出 `\uD83D\uDE00`（UTF-16 代理对），NeoGo `json.Marshal` 输出原始 UTF-8 字节 `f09f9880`。 |
| **VM 越界异常字符串差异（L2 捕获异常字节）** | `opcodes` `case_198`/`case_200`（各 ×10） | C# `D:\Git\neo-core-v3.11.3\src\Neo\SmartContract\ApplicationEngine.cs:397`；Go `D:\Git\neo-go\pkg\vm\vm.go:1621,1641,1674,1710` | **合约 `TRY/CATCH` 可观测差异**：C# 与 Rust 输出 `"The index of VMArray is out of range, 0/[0, 0)."` / `"The index of Buffer is out of range, -1/[0, 2)."`；NeoGo 输出 `"The value 0 is out of range."`。 |
| **`negative-matrix` `Null` vs 20 零字节** | `L2` `case_8091` | `last_3way_report.json` `caught_exception_bytes_divergence` | C# 与 Rust 返回 `Null`；NeoGo 返回 20 字节全零 `ByteString`。 |
| **`oracle_filter` `null` 根对象 & `content_type` 带引号 `CHARSET`** | `case_9200` ×1、`case_9144` ×5 | `last_3way_report.json` | 对 `input="null", filter="$.x"` C# 与 Rust 返回 `Error`，NeoGo 返回 `Success` (`[]`)；对 `application/json; CHARSET="UTF-8"` C# 与 Rust 返回 `Error`，NeoGo 返回 `Success`。 |
| **`exec_blocks` `final_storage` 数量差异（69 vs 58）** | 簇 `f8b1db73cdd2` ×754 + 模糊 200 | `tools/parity-oracle/go-oracle/main.go:899-934` | **无共识分叉**：经逐键比对，全部 5 个区块的 `hash` 与 MPT `state_root` 三方 100% 一致，差异仅在于 NeoGo 未在 `-4`（`LedgerContract`）命名空间存放这 11 条账本索引键（`05*` ×5、`09*` ×5、`0c` ×1）；其余 58/58 键与值完全一致。 |
| **`state_rpc_batch` / `mpt_trie_and_proofs`** | `case_7966` ×1、模糊 200 | `last_3way_report.json`、`divergences/neogo_bugs/mpt_trie_and_proofs_*.json` | `getstateheight` 在无校验根时 C# 与 Rust 返回 `validatedrootindex: null`，NeoGo 返回 `0`；错误码 `-607`（CS/RS）vs `-32602`（GO）。 |
| **`mempool_and_fees` `verify_tx`** | 模糊 200、确定性 `verify_tx` | `divergences/neogo_bugs/mempool_and_fees_*.json` | 无效签名测试 tx 在 C# 与 Rust 先报 `InsufficientFunds`（`network_fee=53000`），NeoGo 先报 `InvalidSignature`（`network_fee="error"`）。 |
| **`consensus_fsm` 超时动作** | `dbft_mixed_mesh` 模糊 34、确定性 5 | `divergences/neogo_bugs/dbft_mixed_mesh_*.json` | 超时时 C# 与 Rust 均发出 `ChangeView(new_view=1, Timeout)`；NeoGo 先发出 `RecoveryRequest`。 |
| **`p2p_decode` 未知命令 `81`** | 模糊样本 `025115...` | `divergences/neogo_bugs/wire_partition_and_rpc_*.json` | C# 与 Rust 返回 `ok: true, payload_hex: ""`；NeoGo 报 `array is too big (221)`。 |

### 5.4 `THREE_WAY_SPLIT`（确定性 `3` / 模糊 `3` + `dbft_mixed_mesh` `139`）

1. **`dbft_decode` `case_7725` / `case_7730`（簇 `4b675ebbe54e` ×2）**：`RecoveryMessage` 含两个 `ChangeViewPayloadCompact`（`validator_index` 为 `2`、`0`）且带尾随字节。C#（`D:\Git\neo-node-v3.11.3\plugins\DBFTPlugin\Messages\RecoveryMessage\RecoveryMessage.cs:42,114`）保留 `Dictionary` 插入顺序 `[2, 0]`；`neo-rs`（`neo-consensus/src/messages/recovery.rs:258-259`）解析出完全相同字段后按 `validator_index` 升序序列化为 `[0, 2]`；NeoGo 拒绝尾随字节（`trailing bytes in RecoveryMessage`）。**属重序列化顺序差异，非字段解析差异。**
2. **`plugins_rpc_batch` `case_7968`（簇 `0684707f1e64` ×1）**：已修复 `neo-vm/src/error.rs:313` `"ABORT is executed."` 末尾句点及 `System.Runtime.Notify` 循环引用/不支持类型异常对齐（新增 `VmError::NotSupported` `"Specified method is not supported."` 并对齐 `runtime_notify_legacy` 校验序），`responses[5]` 与 `responses[6]` 现均已与 C# 完全一致；当前剩余差异前移至最后的 `responses[23]`（`getnep11properties` 传入非十六进制 tokenId `'dG9rMQ=='` 时 C# 返回 .NET `FormatException` `-2146233033`，`neo-rs` 返回标准 JSON-RPC `-32602 Invalid params`，已在 `parity_plugins_rpc.py:214` 归一化）。
3. **模糊 `wire_partition_and_rpc` `rpc_batch` `getstateheight`（已清零 `0`）**：修复 `tools/parity-oracle/src/rpc_ops.rs` 仅在 `op == "state_rpc_batch"` 时挂载 `StateService`，与 C# `RpcOps.HandleRpcBatch` 和 Go `handleRpcBatch(req, false, false)` 完全对齐；重跑 `neo-parity-fuzz`（每目标 10,000 次迭代）`wire_partition_and_rpc` `THREE_WAY_SPLIT = 0`。
4. **模糊 `dbft_mixed_mesh`（`139`）**：均因本地节点作为 `primary`（如 `my_index=1`）时，`cs` 与 `rs` 初始未主动发 `PrepareRequest`，而 `go-oracle` 在初始化后直接触发了 `PrepareRequest` 与 `RecoveryRequest`（测试夹具驱动语义差）。

### 5.5 `harness_error`（`7`）

- `system-blocks` `case_4891`、`case_4913`–`case_4916`（×5）：负手续费构造触发三方 `OnPersist` 报错（三端均拒绝，报错文案不同）。
- `rpc` `case_7963`（×1）：**NeoGo `rpcsrv` 运行时 panic** — `invalid memory address or nil pointer dereference`（C# 与 `neo-rs` 正常返回）。
- `state-rpc` `case_7965`（×1）：**NeoGo `rpcsrv` 运行时 panic** — `slice bounds out of range [:-1]`（C# 与 `neo-rs` 正常返回）。

## 6. Stage B `M3` / `M5` 收尾落地记录

- **`M3`（目录合流与去壳）已完成**：原 `neo-system/src/state_service/oracle/` 与 `neo-system/src/oracle_service/` 已合并为单一模块 `neo-system/src/oracle/`（`oracle::OracleService` 为非泛型宿主运行时，`oracle::OracleEngine` 保留 trait 参数化以支撑 `oracle::service::tests` 隔离单测；已删除旧 `oracle_service/` 目录与冗余 `neo-oracle` 过渡注释）。同步更新 41 个引用文件，`oracle::` `90/90`、`layer_boundary_tests` `35/35`、`oracle_response_tx_rules_are_owned_by_neo_oracle` `1/1` 全部通过。
- **`M5`（`mimalloc` + 追块期自动延迟 MPT 与近链尖重建）已完成**：在 `mimalloc`（`neo-node/src/main.rs:118`）与 `rebuild_mpt_from_plain_state` 基础上，`StateServiceCommitHandlers` 新增仅限裁剪模式（`full_state = false`、无 async/flat-history/event/profile sink）生效的 `catchup_defer_mpt` 与 `rebuild_deferred_mpt_at_tip`；`neo-system/src/blockchain/handlers/persistence.rs` 在落后超过 `1024` 块时自动跳过逐块 MPT 写入，并在追至 `header_height - tip <= 256`（含批量与单块收尾，以及重启后 `current_root_index < tip` 场景）时自动底部向上重建 `PathTrie` 并恢复逐块提交。新增单测 `catchup_defer_mpt_skips_intermediate_writes_and_rebuilds_exact_root` 通过（`snap_sync::` `4/4`）。
