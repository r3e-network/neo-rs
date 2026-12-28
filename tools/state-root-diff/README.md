# 端到端区块、状态根与执行收据差分工具

## 目标

从创世开始重放区块，通过真实 neo-rs 执行管线生成状态根，并与独立来源逐块比较。若启用收据验证，还会比较系统与交易执行的 trigger、VM state、GAS、异常存在性、数量和顺序。只有完成两侧差分后才能声明对应范围的 parity。

以下命令从仓库根目录执行。已有本地节点和参考节点时，参见 [RPC 区间核对、并行续跑和旧脚本迁移](FULL-VERIFICATION-GUIDE.md)。

## 有限夹具处理器

`rust_state_processor.rs` 复用 `neo_validator::executor::NeoExecutor` 与 `neo-system` 的规范执行管线，不另建 MPT 实现，也不构造替代哈希。处理器要求输入为从高度 0 开始的连续区块，核对高度、哈希、大小、时间戳和交易数量，并拒绝执行失败、哈希不一致或零状态根。

```bash
cargo run -p state-root-diff --bin rust-state-processor -- \
  tools/state-root-diff/tests/fixtures/test_blocks.json \
  rust_state_roots.json
```

该示例输入是随仓库提交的创世到高度 10 的测试夹具（`tests/fixtures/test_blocks.json`）；`data/` 目录仅存放运行期下载产物，已被 .gitignore 忽略。

可选的第三个输出路径会导出原生合约存储，用于定位首个键值分歧。

```bash
cargo run -p state-root-diff --bin rust-state-processor -- \
  tools/state-root-diff/tests/fixtures/test_blocks.json \
  rust-state-roots-0-10.json rust-state-0-10-native-storage.json
```

也可从明确指定的 MainNet RPC 生成小型夹具。以下示例假设 RPC 已在本机启动，并已独立导出 C# 参考文件 `csharp-roots.json`。

```bash
python3 tools/state-root-diff/block_downloader.py \
  --rpc http://127.0.0.1:10332 --start 0 --end 10 --output blocks-0-10.json
cargo run --locked -p state-root-diff --bin rust-state-processor -- \
  blocks-0-10.json replay-roots.json
python3 tools/state-root-diff/diff_state_roots.py \
  replay-roots.json csharp-roots.json root-diff.md
```

下载器检查 MainNet 网络号和区块连续性，只有全部获取成功且文件不超过 256 MiB 才替换目标文件。任一步失败时停止，避免把旧文件误作本次结果。非零起点的片段只能用于单独检查，不能交给从创世执行的处理器。

参考 JSON 对象的 `state_roots` 数组每行须有整数 `height` 和 32 字节十六进制 `block_hash`、`state_root_hash`。比较器按 Rust 重放区间逐高度检查两种哈希，允许参考覆盖更长区间。退出码 0 表示匹配，1 表示有缺失或差异，2 表示输入格式、参数或文件读写错误。完整 MainNet 使用下面的持久化工具。

## 持久化 MainNet 全链验证器

`mainnet_state_verifier.rs` 使用 MDBX 和 JSONL 审计文件，按批次处理区块。默认从两个公共 RPC 获取相同高度的证据。

1. 校验双方协议身份、network、执行参数和 hardfork；只允许公共节点本地 `msperblock` 出块间隔与发布配置不同。
2. 批量获取原始区块和状态根，要求双上游原始字节与状态根完全一致。公共 C# 种子当前拒绝超过 10 条的 JSON-RPC batch，验证器会把更大的请求拆成不超过 10 条的子批次。
3. 严格反序列化区块，拒绝尾随字节、错误高度和错误 RPC id／缺失响应。
4. 通过 `NeoExecutor` 真实执行并逐块比较块哈希和状态根。
5. 默认每条审计记录单独 flush；显式启用 `--batch-durable` 时，先同步批边界 WAL，再 flush 该批审计。重启时要求数据库检查点、双上游检查点和审计末尾完全一致。
6. 数据库若已前进而审计未确认，重启 fail-closed，不静默跳过未确认区块。

```bash
cargo run --release -p state-root-diff --bin mainnet-state-verifier -- \
  --end 70000 --batch-size 2048
```

默认存储为 `reports/mainnet/full-validation/store`，审计为 `reports/mainnet/full-validation/verified.jsonl`，本次摘要为 `last-run.json`。可用 `--data-path` 和 `--audit-path` 选择独立证据目录；`--execution-mode canonical|auto|verify` 选择执行模式，默认 Canonical。

### 有界预取与性能剖析

默认启用仅下一批的有界预取，将下一批双上游 RPC 获取与当前批本地执行重叠。`--no-prefetch` 可关闭预取，用于同区段串行 A/B。最多保留当前批和下一批证据；当前批失败会 abort 并 await 下一批任务。区块执行、状态比较、存储提交和审计仍逐高度顺序进行，不跳过 VM、native hooks、MPT、状态根或收据验证。

`last-run.json` 的 `replay_profile` 分别记录 `upstream_seconds`（上游任务实际耗时）、`upstream_wait_seconds`（主循环等待墙钟耗时）、`decode_compare_seconds`、`local_execution_seconds`、`receipt_compare_seconds`、`durable_flush_seconds` 和 `audit_seconds`。`durable_flush_seconds` 只统计 `--batch-durable` 在批边界显式同步 WAL 的耗时，默认逐块 sync 时为 0。`overlapped_seconds` 表示阶段计时重叠估计；`unaccounted_seconds` 表示串行阶段之外的未归属耗时。预取时上游实际耗时可能与本地执行重叠，不能直接相加解释为墙钟耗时。

`--profile-execution` 默认关闭；开启后，`last-run.json` 另含 `execution_profile`，记录规范持久化管线的 snapshot open、transaction hash、OnPersist、transaction loop、transaction VM、PostPersist、participant precommit、store commit、runtime update 和 post-commit，以及状态根 change extraction 与 MPT。存储内部另记录 `store_writer_snapshot_open_seconds`、`store_change_application_seconds`、`store_write_batch_build_seconds`、`store_database_write_seconds` 和 `store_cache_invalidation_seconds`，分别对应 writer snapshot open、change application、WriteBatch build、database write 与 cache invalidation。

MPT 内部记录 `mpt_update_seconds`、`mpt_commit_seconds`、`mpt_root_hash_seconds`、`mpt_hash_seconds`、`mpt_serialization_seconds`、`mpt_hash256_seconds`、`mpt_node_cache_seconds`、`mpt_node_read_seconds`、`mpt_node_deserialize_seconds`、`mpt_node_encode_seconds` 和 `mpt_node_write_seconds`。update、commit、root hash 是包含式阶段，哈希、序列化和节点 I/O 还存在嵌套。

`transaction_vm_seconds` 已包含在 `transaction_loop_seconds` 中，`state_change_extraction_seconds` 与 `mpt_seconds` 已包含在 `participant_precommit_seconds` 中，上述五个存储子阶段全部包含在 `store_commit_seconds` 中，汇总时不得重复相加。profiler 仅观察墙钟耗时，不改变执行、提交顺序或错误处理。

MPT 提交复用解析时已有的 `initial_ref == 0` 不存在证据，通过 `put_with_hint` 避免新区块快照重复查询持久层；已有节点仍走原路径，快照状态冲突仍 fail-closed。高度 120,001–125,000 的两轮 A/B 中，本地执行从 4.6095 秒降至平均 3.9317 秒，MPT 下降 37.62%，节点写入下降 96.54%；两组各 125,001 条审计的高度、块哈希、状态根、交易数、收据数和收据标记全部一致。

StateService 另为每个 handler 实例持有独立的 65,536 项有界紧凑节点缓存，状态根关闭时不分配；独立链和存储不共享进程级条目，full-state trie 不按缓存引用计数裁剪历史根，重启从持久存储冷恢复。相同区段相对无缓存两轮均值，缓存两轮 node read 下降 33.14%、节点反序列化下降 99.14%、MPT 下降 16.04%，本地执行从 3.9317 秒降至 3.7115 秒（约 1.0593 倍）。

`--disable-mpt-node-cache` 可在独立 A/B 中显式绕过节点缓存，不清空条目或重置统计。`last-run.json` 的 `mpt_node_cache` 记录开关、容量、条目数、命中、未命中和命中率。`--profile-execution` 另记录 `process_memory` 的 initial/final/peak RSS 和采样数。RSS 是整个进程的观测值，包括 MDBX、预取证据与 VM，不能全部归因于节点缓存。

高密度收据实验覆盖 **765,001–766,000**，四轮各 1,000 块、5,414 笔交易、7,414 条收据。缓存两轮相对无缓存均值：本地执行下降 **6.45%**、MPT 下降 **14.75%**、node read 下降 **33.93%**，平均命中率 **77.21906%**；平均最终／峰值 RSS 观测增加 **35.04 MiB（1.27%）**。四份完整 JSON 审计逐高度一致，详见 `reports/mainnet/replay-receipt-mpt-cache-ab-765001-766000.json`。

### 空块与简单转账快速路径 A/B

默认执行模式始终是 Canonical。空块和连续空块保留全部 native hooks、MPT、状态根和逐块提交；不会合并多个空块的状态转换或复用旧状态根。默认 interop 注册表按 pre-Faun／Faun 隔离共享，私有注册写时克隆；NEO committee 仅以完整存储字节为键缓存纯解码结果，不缓存可变链状态或旧状态根。

高度 **120,001–121,000** 的 1,000 块 clean A/B 中，committee 纯解码缓存使本地执行 **0.7393880 → 0.6365462 秒（-13.91%）**、PostPersist **0.1535920 → 0.0505641 秒（-67.08%）**，两份审计逐字节一致。`NEO_PERSIST_PROFILE=1` 可输出 committee／GAS 记录／mint／voter 的逐块细分诊断，但输出本身有开销，profiled 与 clean 结果不能交叉比较。

高密度 **765,001–766,000** 的 Canonical／Auto 同段实验各验证 5,414 笔交易和 7,414 条收据，完整审计一致。Auto 仅命中 **4 笔** direct，本地执行 **13.9411 秒**，Canonical 为 **12.2441 秒**；没有端到端提速证据，Auto 继续保持可选。连续 32 空块与单块 10 笔 GAS 已有 Criterion 基准，但没有旧同口径数据；单空块和单笔转账微基准噪声较大，不宣称稳定整块加速。

完整数据与限制见 `reports/mainnet/replay-empty-transfer-ab.json` 和 `reports/mainnet/replay-profiling.md`。这些限定区段不代表全 MainNet 已验证。

默认 batch size 为 32。实测报告及完整 A/B 范围见 `reports/mainnet/replay-profiling.md`，早期机器可读汇总为 `reports/mainnet/replay-profiling-summary.json`。公共 RPC 延迟存在波动，单次配对观测不是稳定加速保证。

### 离线执行模式对照

离线区块包支持 `--execution-mode canonical|auto|verify`，默认使用 `canonical`。
`auto` 对满足条件的交易启用直接执行，`verify` 对符合条件的转账同时运行直接执行和解释器并比较结果。
每次对照使用独立的空存储和审计目录。下例从创世块开始比对每个高度的参考状态根。

```bash
cargo run --release -p state-root-diff --bin mainnet-state-verifier -- \
  --offline-package target/state-verification/chain.0.acc \
  --reference-roots data/reference_stateroots_to_tip.jsonl \
  --execution-mode auto --offline-block-batch --end 300000 --batch-size 256 --batch-durable \
  --data-path target/offline-auto/store --audit-path target/offline-auto/verified.jsonl
```

默认只合并连续空块。添加 `--offline-block-batch` 后，创世块单独执行，随后通过节点的 `.acc` 导入路径合并空块和含交易的区块，每次最多 4096 块。每次提交后逐高度读取已存储的区块哈希和状态根。要做逐块对照，改用互斥选项 `--disable-empty-block-batch`。

`last-run.json` 中的 `execution_mode` 和 `offline_block_batch` 记录本次运行的执行模式和导入选项。`reference_roots_compared` 是实际对比的高度数。
不提供 `--reference-roots` 时没有独立的逐高度状态根比对。区块包本身不含外部执行回执。

### 独立核对两次或多次离线重放

每次重放应从独立空库开始，使用同一份 `.acc`、同一参考根和相同目标高度。将 `verified.jsonl` 与 `last-run.json` 放在各自的输出目录。从仓库根目录运行以下命令，按需替换文件和目录。需要 Python 3.8 或更高版本，仅使用标准库。

```sh
python -B tools/state-root-diff/compare_offline_runs.py \
  --package target/state-verification/chain.0.acc \
  --roots data/reference_stateroots_to_tip.jsonl \
  --checkpoint 1730000 --checkpoint 4120000 \
  target/review-auto target/review-verify
```

[比对器](compare_offline_runs.py)逐行读取，不在内存里保存整条链。它要求各份审计字节相同，校验完整运行标志、连续高度、区块包偏移、区块头版本和前块哈希，独立计算区块哈希，读取交易数并核对逐高度参考根。记录中的重复 JSON 字段、截断行、超长记录、缺口或不匹配会导致非零退出。审计和参考记录每行上限 64 KiB。审计需要以换行符结尾，参考根应从高度 0 连续按升序排列，可以长于核对范围。

可以重复传入目标范围内的 `--checkpoint`，输出会列出该高度及前后各一块的状态根，首末位置按实际范围裁剪。输出还包括行数、非空块数、交易总数和审计文件的 SHA-256。只核对到目标高度。比对器不执行交易、不复算 Merkle 根或见证，也不能证明参考数据的来源或执行回执的完整性。

使用小型夹具测试比对器本身，无需下载主网数据。

```sh
python -B -m unittest discover -s scripts/tests -p test_compare_offline_runs.py
```

### 离线抽查应用日志

已有独立导出的 `getapplicationlog` 结果时，可在离线命令中追加 `--receipt-samples samples.jsonl`。每行一个高度，严格递增，不超过 `--end`。`block_log` 为按区块哈希查询得到的 `result`，`transactions` 为按交易哈希查询得到的 `result` 数组。可以提供其中一种或两种，去掉外层 JSON-RPC 封装。交易只列有独立记录的项目，顺序须与区块内顺序一致。

```json
{"height":253855,"transactions":[{"txid":"0x963b426bbb2ba84b322f213ed23884927a4f4ce60b29d56ce09ddf58a7b9ecff","executions":[{"trigger":"Application","vmstate":"HALT","gasconsumed":"4276561","exception":null}]}]}
```

程序从空库开始重放。它把抽样高度从合并批次中分出，执行该区块一次，按真实交易哈希和位置核对触发器、VM 状态、GAS 整数值及有无异常。区块日志必须同时含 `OnPersist` 与 `PostPersist`。发现错序、缺失或不一致时退出失败，开启 `--batch-durable` 后不会发布失败批次的审计行。文件上限为 16 MiB，不能与限时重放、审计修复、跳过检查点历史或 `--verify-receipts` 同用。

`last-run.json` 的 `receipt_samples_compared` 分别记录抽样高度、系统回执和交易回执数量。离线抽查始终保留 `receipts_verified = false`。`--verify-receipts` 仍要求在线模式的两个独立上游和完整区块回执。抽查不核对事件通知、异常文本或结果栈，也不验证导出来源身份。

### 逐高度核对独立执行收据

先用 [C# 导出器](../csharp-receipt-runner/README.md)从同一个主网区块包生成 `receipts.jsonl`。以下示例对应结束高度 3,000，含创世块。为每次重放选择新的输出目录。

```sh
cargo run --release --locked -p state-root-diff --bin mainnet-state-verifier -- \
  --offline-package /path/to/chain.0.acc --end 3000 \
  --reference-roots data/reference_stateroots_to_tip.jsonl \
  --receipt-archive receipts.jsonl --execution-mode verify \
  --batch-durable --batch-size 256 \
  --data-path reports/offline-3000/store \
  --audit-path reports/offline-3000/verified.jsonl
```

`--receipt-archive` 使用与抽查相同的 JSONL 格式。它从文件逐行读取，每行含换行符最多 16 MiB。必须从包起点连续覆盖到 `--end`，逐块包含两条系统执行及按实际顺序排列的所有交易执行。空块可以省略 `transactions`。每块单独执行以取得收据，批次仍控制落盘和发布审计的边界。任一高度缺失、重复、错序、收据不匹配或结束后有多余数据都会失败。失败后应换空库和新审计文件重跑，先前完成的批次可能已落盘。

该选项与 `--receipt-samples` 互斥，其他运行限制和比对字段与抽查相同。成功时查看 `last-run.json` 中的 `receipt_archive_compared`。`heights` 必须等于区块数，`system_receipts` 等于区块数的两倍，`transaction_receipts` 等于区间交易总数。单一来源的离线收据比对保留 `receipts_verified = false`。省略 `--reference-roots` 时不会进行跨实现状态根校验。

<a id="indexed-source"></a>

### 从独立重放构建交易所快照源库

主网 [H5,209 的历史交易](../../docs/PROTOCOL_CONSISTENCY.md#mainnet-acc-imports)可以在已确认区块内执行，但未通过严格节点导入的独立交易准入检查。要从创世生成包含应用日志、代币历史和 StateReads 的 NCSP v4，使用源码工具的 `--indexed-source`。常规 `neo-node --import-acc`、P2P 和交易池的验证规则保持不变。普通离线审计不会自动建立这些索引。

先准备以下材料。输入来源决定证据强度。请独立核实区块包和参考数据，避免把同一次执行生成的结果当成交叉验证。

1. 从创世开始、至少含高度 1 的完整未压缩主网 `.acc` 文件，以及从可信渠道独立确认的整包 SHA-256。该摘要覆盖文件头、长度和含见证的区块原始字节。只计算待检查文件自身的摘要无法确认其来源。
2. 从高度 0 连续覆盖至包尾的参考根文件。另用 [C# 参考实现](../csharp-receipt-runner/README.md)导出相同区间的完整执行收据。仅有部分收据或只有历史状态根时，请使用上面的审计命令。
3. 一个存在的父目录和全新的输出目录名。给主库、历史变更、三个索引、审计记录和导出包预留空间。以下示例假设已在仓库根目录设置输入路径及摘要。

```bash
set -euo pipefail
cargo build --release --locked -p state-root-diff --bin mainnet-state-verifier
cargo build --release --locked -p neo-node --features full,ai-first,tee
bin="${CARGO_TARGET_DIR:-target}/release"
node="$(cd "$bin" && pwd)/neo-node"
"$bin/mainnet-state-verifier" \
  --offline-package "${ACC_FILE:?}" --package-sha256 "${ACC_SHA256:?}" \
  --reference-roots "${REFERENCE_FILE:?}" --receipt-archive "${RECEIPTS_FILE:?}" \
  --indexed-source ./exchange-build --batch-durable --batch-size 256
```

校验器在创建工作目录前检查整包摘要，再对执行时读到的字节重新计算。创世块必须逐字节匹配主网配置。后续每块均检查规范编码、区块体、Merkle 根、前块链接、区块头和共识见证，逐高度对照状态根和收据。这里核对的是已确认区块的执行结果。应分别核实索引来源、见证来源及收据未涵盖的事件、栈和异常原文。

该模式执行至包尾。不要另行指定 `--data-path`、`--audit-path` 或提前停止。启用 `--batch-durable` 后，按块比较，按批同步存储再发布该批审计行。失败时保留的 `.building` 仅供排查。不要启动、导出或续写这个目录。下一次选择新目录。

成功后检查 `exchange-build/source/last-run.json` 的完成标记、根与收据计数，以及 `indexed_source` 中的摘要、区块哈希、状态根和区块头见证数量。对于截止高度 H，见证数应为 H，状态根数和收据覆盖高度数都应为 H+1。单份离线收据仍记录 `receipts_verified=false`。比较第二份独立重放时，将两端的 `source` 目录传给 [compare_offline_runs.py](compare_offline_runs.py)。

导出配置仅用于这份停止写入的源库，默认关闭 RPC。源库保留完整账本、ApplicationLogs、NEP-11 和 NEP-17 历史及 StateReads，使用裁剪的状态树，不能为归档角色提供所有历史状态证明。

```bash
(
  cd ./exchange-build/source
  export NEO_PLUGINS_DIR="$PWD/data/Plugins"
  "$node" --network mainnet --config ./export.toml \
    --export-ncsp ../exchange.ncsp --export-ncsp-indexes
)
```

按[签名说明](../../docs/ncsp-signing.md)签署导出文件，使用另一份独立重放结果[比对三个索引摘要](../../docs/NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes)。发布前按[接收角色要求](../../docs/fast-sync.md#restore-role-indexes-with-ncsp-v4)在新目录演练恢复。区块包的 SHA-256 与生成的 NCSP 文件摘要分别使用。没有 StateValidator 见证时，仍需满足[显式检查点策略](../../docs/fast-sync.md#recover-without-a-statevalidator-witness)。

### 离线批边界耐久同步

离线验证器可显式添加 `--batch-durable`，在批次边界同步 MDBX 并刷新审计缓冲。应使用独立实验目录，与正式证据目录分开。

```bash
cargo run --release -p state-root-diff --bin mainnet-state-verifier -- \
  --offline-package target/state-verification/chain.0.acc \
  --end 120000 --batch-size 2048 --batch-durable --profile-execution \
  --data-path reports/mainnet/replay-batch-durable/store \
  --audit-path reports/mainnet/replay-batch-durable/verified.jsonl
```

- 验证器默认使用 MDBX 的 `Durable` 配置。显式启用 `--batch-durable` 后改用 `CatchUp`，并在每批完成后调用 `flush_durable()`。这两个选项均不改变在线节点配置。
- 在批次同步模式下，验证器暂存整批审计记录。只有执行、比对、数据库同步均成功后才将该批记录写入审计文件并报告进度。摘要的 `batch_durable` 字段记录本次配置。
- 中断后，数据库可能领先于审计文件。续跑会校验末行结束符、高度、区块哈希和状态根。需要时可显式使用 `--repair-offline-audit`，从同一区块包和持久化记录重建最多 4096 条缺失记录。此修复需要至少一条完整的锚点记录，不能替代从空库开始的参考根比对。

该模式仍会执行每个区块并生成 MPT 状态根。审计文件的缓冲区刷新不保证整机掉电时数据已经落盘。

### 从已有检查点开始新审计

独立 A/B 可复制已经验证的存储，再以空审计只记录后续新区块。此时必须显式添加 `--new-audit-at-checkpoint`；它要求本地已有检查点且审计缺失或为空，检查点块哈希和状态根仍由双上游复核。默认续跑规则不变，非空旧审计不能借该参数截断或改写。

```bash
cargo run --release -p state-root-diff --bin mainnet-state-verifier -- \
  --verify-receipts --end 766000 --batch-size 128 --batch-durable \
  --profile-execution --new-audit-at-checkpoint --disable-mpt-node-cache \
  --data-path reports/mainnet/replay-receipt-mpt-no-cache-765000/store \
  --audit-path reports/mainnet/replay-receipt-mpt-no-cache-765000/verified.jsonl
```

新审计只证明其实际包含的高度；例如 765,001–766,000 的收据审计不代表 0–765,000 的收据已经验证。

### 执行收据验证

加 `--verify-receipts` 后，工具同时查询块哈希和每个交易哈希的 `getapplicationlog`：当前 Neo/C# 上游的块级日志包含 OnPersist／PostPersist，交易级日志包含 Application。工具校验块哈希、交易哈希和触发器，按 `OnPersist → 各交易 Application → PostPersist` 重组，再比较双上游及本地收据。

```bash
cargo run --release -p state-root-diff --bin mainnet-state-verifier -- \
  --verify-receipts --end 20000 --batch-size 512 \
  --data-path reports/mainnet/full-validation-receipts-v2/store \
  --audit-path reports/mainnet/full-validation-receipts-v2/verified.jsonl
```

batch 512 已在高度 18,001–20,000 的 A/B 和正式目录 16,001–20,000 的续跑中验证；这些不是高交易密度区段，不能把 512 当作所有历史区段的通用最佳值。大批量会增加 `getapplicationlog` 调用数和响应大小，仍受 `--max-response-bytes` 限制，后续应按交易数、请求数和响应字节自适应分块。

不能假定“收据数 = 交易数 + 2”后直接查询块日志；真实高度 105 已证明交易 Application 收据需要按交易哈希获取。带收据和不带收据的审计不能混合续跑。收据 parity 目前覆盖上述字段，不等同于完整 VM 指令 trace 或所有 JSON 通知／结果栈字段的逐字节比较。

## 当前真实验证范围

[v1.3.0 的快照验收](../../docs/releases/v1.3.0-validation.md#indexed-replay)另外覆盖了主网高度 0–30,000 的收据核对和恢复查询。该次复测使用独立目录，未改写下表的历史审计数据。

独立摘要生成时，双上游共同链高为 **14,778,998**；这是历史摘要水位。以下数字只代表已完成区段，**全 MainNet 尚未完成**。

| 验证活动 | 范围 | 区块 | 结果 |
|---|---:|---:|---|
| 正式 Canonical 原始块、哈希与状态根 | 0–120,000 | 120,001 | 全部一致 |
| 独立 Canonical 原始块、哈希与状态根 | 0–845,000 | 845,001 | 247,994 笔交易全部一致；正式水位未改 |
| 正式 Canonical 上述范围及执行收据 | 0–25,000 | 25,001 | 全部一致 |
| 正式收据范围内的交易 | 0–25,000 | 162 笔 | 全部一致 |
| 正式收据范围内的系统与交易执行 | 0–25,000 | 50,164 条 | 全部一致 |
| 高密度收据缓存 A/B | 765,001–766,000 | 四轮各 1,000 | 每轮 5,414 笔交易、7,414 条收据，完整审计一致 |
| 独立检查点连续收据 | 765,001–840,000 | 75,000 | 54,981 笔交易、204,981 条收据；与 Canonical 主审计交叉一致 |
| Canonical／Auto／Verify 三模式哈希与状态根 | 0–11,000 | 11,001 | 全部一致 |
| Verify 实际 direct／Canonical 隔离双执行 | 0–11,000 | 52 笔 | 无指纹或状态分歧 |

- 最新独立续跑与交叉复核：`reports/mainnet/mainnet-continuation-765001-845000.json`。
- 独立连续性与公共区段复核：`reports/mainnet/full-validation-audit-summary.json`。
- 三模式报告：`reports/mainnet/execution-mode-parity-0-11000.json`。
- Canonical 当前日志：`.replay-atomic-canonical-110001-120000.log`。
- 收据当前日志：`.replay-atomic-receipts-20001-25000.log`。
- 性能剖析：`reports/mainnet/replay-profiling.md` 与 `reports/mainnet/replay-profiling-summary.json`。
- 高度 105 块级／交易级日志行为：`reports/mainnet/receipt-height-105.json`。
- 早期 `full-validation-receipts` 在高度 105 停止是工具错误假设的失败现场，不作为 parity 证据；有效收据证据位于 `full-validation-receipts-v2`。
- Auto 在相同 MainNet 区段没有展示端到端加速，公共 RPC 与存储开销占主导；不得把 direct 命中次数写成同步提速。

## 完整差分流程

1. 使用持久化工具从创世连续执行，不在受污染或未确认的状态上继续。
2. 发现分歧时记录高度、区块哈希、本地／上游根或收据字段并停止。
3. 提取该高度的交易、执行收据和存储变化，定位首个差异。
4. 修复后从创世或明确可信的检查点重跑；收据范围与状态根范围分别记录。
5. 只有指定范围内每个高度及所请求的收据字段都一致，才能记录为该范围的 100% parity。

## 依赖与边界

- neo-validator、neo-system、neo-execution 与 neo-storage 的执行和存储实现。
- 在线双源重放需要两个独立且协议配置匹配的 RPC 节点。在线收据核对还需要历史 `getapplicationlog`。
- 全链验证需要足够的运行时间、网络稳定性和磁盘容量。当前链高会继续增长，未执行、缺失日志、跳过区块和仅生成根均不计为完成。
- 全仓单元测试和本地基准不替代 MainNet 全历史、长时运行或部署环境验证。
