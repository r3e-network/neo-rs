# Neo-RS v1.0 终极纯净架构与开发计划（Clean-Slate Master Blueprint）

> **核心架构哲学**：
> 1. **对外协议 100% 精确等价**：在 Neo N3 P2P 线协议、交易/区块字节格式、196 条 NeoVM 指令、43 个 Syscall、12 个原生合约 128 个方法、每 1 femtoGAS 动态计费、标准 RPC 语义及每块 MPT `StateRoot` 上，与官方 `Neo C# v3.11.3+` 保持 **100% 零分叉共识一致**。
> 2. **对内架构 0% 历史包袱**：**不考虑任何内部旧版本兼容，不保留任何过渡垫片、双存储后端、多套重复快速路径或旧 CLI 别名**。凡是早期从 C# 机械移植遗留的错误抽象、冗余分层、锁竞争反模式、过时依赖库与重复代码，**一律彻底物理删除（Clean-Cut Deletion）**，直接一步到位构建最整洁、最正交、最高效、最完整的 `v1.0` 终态架构。

---

## 一、十大历史包袱“彻底物理删除”清单（Scorched-Earth Deletion Manifest）

在叠加上层新能力前，首先通过做减法清除仓库内所有叠床架屋的历史债务，确保每一个核心职责在全仓**只有唯一一套最优实现**：

| 序号 | 彻底物理删除的错误 / 冗余 / 过时设计 | 唯一保留的终态架构替代方案 | 架构净化收益 |
| :--- | :--- | :--- | :--- |
| **1** | **删除 `RocksDB` 全家桶**（`rocksdb`、`librocksdb-sys`、`providers/rocksdb`、`rocksdb_integration_tests` 及 C++ 编译链） | **唯一持久化引擎：`MDBX`（热状态）+ `StaticFiles`（冷历史与变更集）**（测试/Fork 仅用轻量 `MemoryStore`） | 彻底告别 LSM 读放大、后台 Compaction 卡顿与跨平台 C++ 编译噩梦，单套存储逻辑极度干净 |
| **2** | **删除传统 Hash-Keyed 引用计数 MPT**（删 `0xf0` `NodeHash -> Bytes + RefCount`、`MptTrackable.reference` 及新旧双树切换开关） | **唯一状态树：`PathTrie`（无引用计数路径树）+ `StaticFiles` 扁平历史变更索引（Flat History + Undo Log）** | 消灭非全状态引用计数开销与随机哈希写放大；归档查询直接通过扁平历史变更集微秒级回溯，无需存百 GB 历史树节点 |
| **3** | **删除分裂的 4 套旁路执行器与旧 3 波次并行器**（删 `ParallelTransactionLoop` 全快照克隆器、`simple_tx_fast_path.rs`、`empty_fast_path.rs`、`direct_nep17.rs`） | **唯一执行管线：`纯数据原生状态微内核` + `DAG 引导的 Block-STM (MVMemory)`**（`workers=1` 即确定性串行模式） | 简单转账/空块天然是 `MVMemory` 上的零 VM 微算子（`hybrid_fast_op` 直调微内核），全仓仅存唯一一份协议记账代码 |
| **4** | **删除 `neo-vm` 内部锁与双层栈投影层**（删 `ExecutionContext` 内 `Arc<Mutex<EvaluationStack/SharedStates>>` 反模式锁、`stack_projection.rs`、`tree_convert.rs` 及内外双套解释器） | **唯一 VM 内核：`!Sync` 单线程独占的 `Bump-Arena` 无锁 `Register-IR` 解释器 + 后台 `Cranelift` 原生 JIT** | 消除每条指令的互斥锁与跨栈原子引用计数开销，VM 代码量缩减 35%+，快慢执行语义 100% 同源 |
| **5** | **删除仿 C# Akka 的 `neo-actors` 与跨包虚表胶水海**（删 `neo-actors`、`*Port`、`EngineFactory`、`NativeStateReader`、`state_service_glue.rs`、`adapters/`） | **唯一并发与模块模型：合并循环依赖包为 `neo-execution`，服务间直走 Tokio 强类型通道与无锁 RingBuffer** | 消除无类型邮箱排队、`Box<dyn>` 动态分发与层层解包胶水，编译器可跨 VM 与原生合约全链路内联 |
| **6** | **删除双套区块/交易平行结构体**（删 `neo_protocol::execution::{Block, Header, Witness}` 镜像模型与 `conversions.rs`） | **唯一协议实体：零拷贝线协议支撑的单一 `Block / Header / Transaction` + 编译期零开销 Typestate（`Wire<T>` → `Verified<T>`）** | 消除每个区块全量结构体与交易列表的往返深拷贝，编译期静态防漏验签 |
| **7** | **删除 `neo-json`（仿 C# `JToken` DOM 树）与停滞的 `bincode 1.3`** | **唯一序列化栈：`neo-codec`（Neo 线协议）+ `serde_json`（附 150 行深度/保序确定性校验器）** | 砍掉整套手写 JSON DOM crate 与双树内存互转，消除未维护序列化库安全隐患 |
| **8** | **删除 `warp 0.4` 泛型路由框架与 `neo-rpc` 空壳重导出包** | **唯一网络服务栈：基于 `axum` + `hyper 1` + `tonic` 的单一 `neo-rpc` 网关** | 解决 `warp` 组合子导致的编译极慢与二进制膨胀，HTTP / WebSocket / gRPC / MCP / Admin 同栈统一 |
| **9** | **删除重叠密码学库与多版本依赖碎片**（删重复曲线库 `secp256k1-sys` 或 `k256` 二去一、双版本 `sha2`/`blake2`/`base64`、4 版本 `hashbrown`、3 版本 `getrandom`、`lazy_static`） | **每种密码学算法与基础容器全仓唯一版本、唯一权威后端，全面使用标准库 `LazyLock`** | 大幅缩短全量编译耗时、减小二进制体积、收窄供应链安全审计边界 |
| **10** | **删除 50+ 扁平顶层 CLI Flag（不留旧别名）与 15+ 份复制粘贴的 `.toml` 配置文件** | **唯一配置与交互契约：正交子命令 CLI + 代码内置权威主/测试网基线（零配置文件即启动，外部仅写差异覆盖）** | 终结改一个协议参数同步改 15 份文件的维护灾难，CLI 清晰度对齐 Reth / Foundry |

---

## 二、终态 12-Crate 极简正交工作区拓扑（31 包 → 12 包）

打破早年为了规避循环依赖而切碎的 31 个碎片包，按**严格单向无环四层架构（DAG）**重组为 **12 个高内聚、零胶水 Crate**（另有独立 `neo-web` WASM 导出目标与统一验证工具 `tools/neo-verify`）：

### Layer 0：纯函数 `no_std` 协议与无状态执行底座（可直接编译至 `x86_64`、`aarch64`、`wasm32` 与 `riscv32` zkVM）
1. **`neo-primitives`**：基础定长值类型（`UInt160`、`UInt256`、`Hardfork`、`CallFlags`、`WitnessScope`）与零拷贝 `neo-codec` 二进制线协议编解码核心，`#![forbid(unsafe_code)]`。
2. **`neo-crypto`**：唯一权威密码学原语（融合 SHA-NI 硬件加速、P-256 分片解压公钥缓存与批量多标量验签、K-256、BLS12-381、Ed25519）与无引用计数 **`PathTrie` / Merkle Range Proof** 算法核。
3. **`neo-protocol`**：唯一权威的 `Block`、`Header`、`Transaction`、`Signer`、`Witness`、`WitnessRule`、`ProtocolSettings` 与 23 条 P2P 帧协议定义（内置 Typestate 验真状态标记）。
4. **`neo-vm`**：完全无锁（`!Sync`）的 **Bump-Arena 内存模型 + 定长 `Register-IR` 字节码引擎 + Huyao `RunStats` 精确计费核**（启用 `jit` 特性时挂载后台 `Cranelift` W^X 原生机器码编译器）。
5. **`neo-execution`**：**将原 `neo-smart-contract` + `neo-native-contracts` + 区块状态转移规则深度合流！** 内置唯一一份**纯数据原生合约微内核**（12 个原生合约 128 方法零虚表直接内联调度）、`ApplicationEngine` 以及纯函数入口 `execute_block_stateless(block, witness) -> (PostStateRoot, ChangeSet, Receipts)`——**既直接编译进 SP1 / RISC Zero 构成 `zkNeo` 证明核，又是全节点在线执行的唯一状态机核心**。

### Layer 1：状态持久化与确定性共识内核（与物理网络 I/O 完全解耦，支持 `MadSim` 100% 确定性仿真）
6. **`neo-storage`**：唯一冷热分层存储引擎——**`MDBX`（活跃 Plain State + 最新 `PathTrie` 节点）+ `StaticFiles`（Headers / Blocks / Txs / Receipts / Flat State History ChangeSets 顺序段文件，CRC32 校验 + `mmap` 直读）** + 轻量 `MemoryStore`（供单测与 `fork` 沙盒使用）。内置多域水位原子对齐、断电 Auto-Unwind 自愈与在线三档滑动窗口修剪（`Pruned / Full / Archive`）。
7. **`neo-consensus`**：纯状态机化的 **dBFT 2.0 共识内核 + 冲突感知型 `Mempool`（支持 `Conflicts` 属性高费率替换 RBF 与全链路已验签凭证穿透）+ 实时增量候选块构建器（Continuous Block Builder）+ DAG 引导的 `Block-STM (MVMemory)` 并行调度器**。

### Layer 2：网络同步、异步扩展服务、零信任密钥堡垒与统一网关
8. **`neo-network`**：IPv4/IPv6 双栈 P2P 传输、`/16` & `/48` & ASN 反日蚀分桶、哨兵节点（Sentry）加密专有通道、全局 RSS 内存水位自适应背压、**五阶段 `Staged Sync` 全量批处理管道**与 **NeoFS / 对等扩展双源 `Snap Sync` 状态直拉引擎**。
9. **`neo-services`**：统一 **`ExEx`（Execution Extensions）不可变变更集流式总线**，驱动：
   - 跨核异步 `PathTrie` 算根与最近 `K` 块内存逆向 Undo 证明缓存（带队列有界背压与 `StateValidator` 签名完成栅栏）；
   - `ApplicationLogs`、`TokensTracker`（NEP-17/NEP-11）、`DeferredRelay`（`NotValidBefore` 未来交易托管）；
   - 完整闭环的 `OracleService`（连接态防 DNS 重绑定 SSRF + NeoFS 流式抓取 + 多节点 `SubmitOracleResponse` 签名聚合）；
   - `WASI` 沙盒与 gRPC Sidecar 第三方跨语言安全插件宿主。
10. **`neo-signer`**：零信任统一签名与策略堡垒——原生支持 `NEP-6 (.json)`、**`SQLiteWallet (.db3)`**、HSM (PKCS#11/Ledger)、TEE (SGX/TDX/SEV-SNP 加密公平排序)、**ECDSA P-256 `2-of-3 / 3-of-5` 分布式门限签名（MPC-TSS）**、官方 **`SignClient` gRPC 双向协议**；最底层强制焊死 **`fsync` 单调高水位防双签锁库**（同时锁死本地与远程共识/`StateRoot` 双签）、私钥页 `mlock`/`VirtualLock` 防 Swap 落盘，以及面向 AI 的 **`PolicyVault` 会话密钥策略引擎**。
11. **`neo-rpc`**：基于 `axum` + `hyper 1` + `tonic` 的一体化服务网关（含客户端 SDK）：
    - 标准 JSON-RPC 2.0 + OpenAPI v3 REST 网关 + 四维防 DoS 资源防火墙（QPS / CPU 墙钟 / Arena 内存 / Iterator 上限）；
    - 带 `StateRoot` MPT Merkle 证明的**零信任 Proof-Carrying RPC**；
    - 带 `from_block` 环形重放缓冲的 WebSocket / gRPC Streaming / HMAC Webhook 实时订阅；
    - 时间旅行调试接口 `debug_traceTransaction / debug_traceBlock`（调用树、Storage Diff、资产流向图、Huyao femtoGAS 火焰图、`.neodbg` 导出）；
    - **原生内置 MCP Server（`stdio` + `Streamable HTTP`）**、`/llms.txt`、`agent_simulateTransaction` 意图预演人类可读账单、防链上 Prompt 注入污点隔离信封与交易主动防火墙；
    - 内置零外部依赖的一体化 Web 工作台（原 `neo-admin`：含本地区块浏览器、ABI 交互沙盒、Passkey/WebAuthn 硬件审批与安全评分卡）。

### Layer 3：旗舰守护进程、轻客户端与验证矩阵
12. **`neo-node`**：既提供 50 行代码可嵌入定制的 **`NeoNodeBuilder` Rust SDK**，又编译为单一零依赖全功能二进制：
    `neo-node <run | dev | fork | init | doctor | tui | attach | db | wallet | snapshot | signer>`（内置异构双核 Shadow Canary 自动熔断网关、黑匣子飞行记录仪 Flight Recorder、在线 `pprof` 火焰图、K8s/Systemd/Windows Service 生产托管）。
- *配套跨端与对抗套件*：
  - **`@neo-rs/web-light-client`（`neo-light-client` WASM 目标）**：前端浏览器直接追踪多签 `StateRoot` 并微秒级校验 Proof RPC 返回数据；
  - **`tools/neo-verify`**：集 `Neo C# v3.11.3` / `Neo-Go` / `neo-rs` 三端语义差分 Fuzz、`MadSim` 确定性混沌网络仿真（DST）、主网全历史重放与 `Kani` / `Stateright` 形式化验证于一体的唯一权威验证平台。

---

## 三、零妥协四波次直达 `v1.0.0 GA` 开发计划

因为彻底抛弃了双引擎并行维护和旧兼容垫片，整个开发周期更短、架构更纯粹，分为 **四个正交波次（Waves）** 推进：

### Wave 1：大清扫、12-Crate 重组、无锁微内核与自动化防分叉铁笼
1. **一次性物理清创**：直接删除 `RocksDB`、`MptCache` 引用计数旧树、`ParallelTransactionLoop`、`simple_tx_fast_path`、`empty_fast_path`、`direct_nep17`、`neo-actors`、`neo-json`、`neo-rpc` 旧垫片、`warp`、双套 `Block` 模型、15+ 份冗余 `.toml` 与重复密码学依赖；完成 **12-Crate 正交目录重组**。
2. **`neo-execution` 单一微内核与无锁 Arena VM**：
   - 将全部 12 个原生合约状态变迁收拢为纯数据微内核，由升级版 `neo_native_methods!` 宏从单一强类型函数自动生成 ABI、VM 入口与直调入口，存储键全面栈上定长数组零分配；
   - 拔除 `neo-vm` 中所有 `Arc<Mutex<...>>` 与栈投影转换层，落地线程本地 **Bump-Arena 内存池** 与定长 **`Register-IR` 单源双派发解释器**；
   - 全业务包加上 `#![forbid(unsafe_code)]`，底层受控 `unsafe` 建立 `Miri` + `Loom` + 死锁检测 CI 硬门禁。
3. **`tools/neo-verify` 三端差分 Fuzz + DST 混沌仿真上线**：
   - 接通 `Neo C# v3.11.3`、`Neo-Go` 与 `neo-rs` 三端语义感知字节码/治理变异 Fuzz；
   - 接通 `MadSim` 7 节点 dBFT 单种子确定性混沌仿真网络与 `Kani` 计费/编解码无溢出穷举证明，为后续三个波次锁死 100% 零分叉护栏。

### Wave 2：唯一 `MDBX + StaticFiles` 存储引擎、异步 `PathTrie` 与极速同步管道
1. **打磨唯一持久化底座 `MDBX + StaticFiles`**：
   - `StaticFiles` 按段顺序存储不可变 Headers / Blocks / Txs / Receipts 及 **扁平状态历史变更集（Flat History ChangeSets，支撑归档节点微秒级任意高度状态回溯与历史证明，无需任何 Hash-Trie 冗余节点）**，全段带 CRC32 校验与 `mmap` 零拷贝直读；
   - `MDBX` 独占最新合约 Plain State 与当前 `PathTrie`，内置 RPC 只读快照 5 秒硬超时防空间膨胀保护、五域水位一致性启动自检与断电 Auto-Unwind 自动回滚自愈、一致性热备份以及 `Pruned / Full / Archive` 三档在线滑动修剪。
2. **异步 `PathTrie` 流水线生产闭环**：
   - Plain State 提交与后台 `PathTrie` 算根彻底跨核流水线解耦，配备有界变更集队列背压、内存最近 `K=128` 块轻量逆向 Undo 证明环、`StateValidator` 签名完成栅栏与五步优雅停机排空。
3. **五阶段 `Staged Sync` + 双源 `Snap Sync` + `ExEx` 总线**：
   - 落地 `Headers（P-256 批量多标量验签）→ Bodies 多路自适应分片直写 → Witness 全核预验 → 纯内存 Plain-State 折叠执行 → bottom_up 一次性流式建 PathTrie` 五阶段同步；
   - 接通 **NeoFS 签名状态分片直拉 + `neo-rs` 对等节点零拷贝状态流传输** 双源 Snap Sync（分钟级冷启动）；
   - 全局进程 RSS 内存水位背压控制器与 IPv4/IPv6 双栈 P2P 上线；`ApplicationLogs`、`TokensTracker`、`DeferredRelay` 全面迁入 `ExEx` 异步流式消费者。

### Wave 3：默认全局 `Block-STM`、安全 `Cranelift JIT`、`zkNeo` 无状态核与全栈安全堡垒
1. **DAG 引导的 `Block-STM (MVMemory)` 全局副作用闭环并设为唯一默认执行器**：
   - 利用 `Signers/WitnessScopes/Conflicts` 与 Mempool 预测读写集做入 VM 前静态连通分量分区；
   - 完整染色并精确有序处理 `Oracle.Request` 自增 ID、`ContractManagement.NextAvailableId` 与块内合约变更、`Policy` 动态变更、`OnPersist` 批量预扣费余额下界、`TotalSupply` 可交换增量（Commutative Delta）及 `UnknownHardforkException` 整节点停机语义；
   - 打通 Mempool → dBFT → Persist 已验签凭证穿透、`Conflicts` 优先费替换（RBF）与主节点实时增量候选块构建器（Continuous Block Builder）；稳态热路径完成全面对象池化（趋近零 `malloc/free`）与可选 Thread-per-Core / NUMA 绑核。
2. **安全硬化版 `Cranelift` 后台原生 JIT**：
   - 后台低优先级单线程限时异步编译高频热点合约并按 `(script_hash, hardfork_mask, limits_digest)` 本地持久化缓存，织入基本块精确指令计数与 Huyao `RunStats` 检查点；严格执行**禁关键路径同步编译（防 JIT 炸弹）、虚拟栈蹦床调用（防原生栈溢出 `SIGSEGV`）、禁浮点指令、强制 `W^X` 只读执行页**四大安全铁律。
3. **`no_std` 无状态执行核（`zkNeo`）与机构级验证人安全全闭环**：
   - 验证 `neo-execution` 在 `riscv32` zkVM（SP1 / RISC Zero）内对真实主网区块与 `ExecutionWitness` 生成零知识有效性证明；对外冻结 `NeoNodeBuilder` 50 行可嵌入 SDK；
   - 落地全签名路径 `fsync` 高水位防双签锁、哨兵节点（Sentry）内网隔离拓扑、ECDSA P-256 `2-of-3 / 3-of-5` 分布式门限签名（MPC-TSS）、官方 `SignClient` gRPC 双向协议、`SQLiteWallet (.db3)`、连接态防 DNS 重绑定的 `OracleService` 多节点签名聚合、`WASI`/gRPC 安全插件宿主、链上动态硬分叉预警哨兵、C# 异构影子自动熔断（Shadow Canary）、私钥 `mlock` 内存锁定以及 Linux `seccomp/Landlock` / Windows `JobObject` OS 级子进程沙盒。

### Wave 3.5：CVM 原生直通 + Split-Enclave 双模 TEE 与跨平台硬件信任根终态重构
1. **彻底退役过时 SGX 宿主进程模型与 C++ 动态库**：
   - 删除 `libloading` / `libsgx_dcap_quoteverify.so` 动态库依赖与 `50ms` sidecar 文件轮询（`sgx_quote_service.rs`）；
   - 统一采用 **Linux 6.7+ `configfs-tsm`**（`/sys/kernel/config/tsm/report`，零 `unsafe`）为主取证通道（旧内核回退 `/dev/tdx_guest`、`/dev/sev-guest` `ioctl`），并在 **AWS Nitro Enclaves** 上采用 `AF_VSOCK` + `< 5MB` 静态 `musl` **`neo-enclave-agent`** 最小 TCB 隔离签名器。
2. **全平台纯 Rust 离线 `ChainVerifier` 验签链（覆盖 Linux / Windows / macOS / `wasm32`）**：
   - 以纯 Rust `ring` / `rustls-webpki` / `p256` 实现 `AwsNitroChainVerifier`（Root-G1 + `COSE_Sign1` ES384）、`AmdSevSnpChainVerifier`（`ARK -> ASK -> VCEK` P-384 + 严格零填充防延展性）及 Intel TDX/SGX DCAP PCK 链离线校验，让浏览器 `neo-web` WASM 轻客户端也能本地验签节点 Quote 后再加密提交防抢跑交易。
3. **正交拆解 Tier 1 机密计算与 Tier 2 跨平台硬件密钥根**：
   - 将 `TeeProvider`（机密内存 + 远程证明）与 `HardwareKeyProvider`（不可导出 P-256 硬件私钥：`Windows CNG TPM 2.0 / Pluton`、`macOS Apple Silicon Secure Enclave`、`PKCS#11`、`Nitro AF_VSOCK`）彻底解耦，杜绝将纯软件或 TPM 误报为机密内存远程证明（已修复 `TeeRuntime::hardware_attested()` 漏检 `backend.is_hardware()` 的高危漏洞）。
4. **密钥无盘流转、防快照回滚双签与 Crate 解耦**：
   - 删除 TOML 明文 `committee_epoch_key_hex`，改由 **RA-TLS（临时公钥绑定 `report_data[0..32]`）+ 链上允许测量值白名单 + 委员会门限分片（DKLs23）** 内存态注入；
   - 在 TEE 验证者冷启动签名解锁前强制执行 **Quorum State Anchor**（校验最新 `M = 2f + 1` 区块头将防双签水位锚定至全网最新高度），并叠加跨云异构 `2-of-3`（Nitro + SEV-SNP + TDX）MPC-TSS 彻底免疫宿主机全目录快照回滚；
   - 将 `TeeMempool` 与公平排序移回节点交易池层并消除 `ACTIVE_RUNTIME` 全局静态单例，将无 I/O 证据解析与验签器下沉为可直编 `wasm32` 的轻量核心层。

### Wave 4：AI-Native 智能体网关、统治级开发者套件（`fork` / `trace`）、极致 UX 与 `v1.0.0 GA` 认证
1. **AI-Agent 原生安全网关全面上线**：
   - `neo-rpc` 内置标准 **MCP Server（`stdio` + `Streamable HTTP`）**、`/llms.txt` 与合约精度/ABI 语义自解释层；
   - 上线 `agent_simulateTransaction` 意图沙盒预演与人类可读净资产变动账单 + `SimulationTicket`；
   - 上线 `PolicyVault` 会话密钥额度/白名单硬约束 + **WebAuthn / Passkey 硬件人工审批流**；
   - 全局启用链上不可信字符串 `untrusted_onchain_data` 污点信封（彻底免疫链上 Prompt 注入）、交易主动防火墙（拦截天价手续费手滑、拦截向无 `onNEP17Payment` 普通合约转币丢币、警示仿冒代币事件）与全局哈希链防篡改审计账本。
2. **统治级开发者套件与消费级运维美学**：
   - 上线 **`neo-node fork --rpc <mainnet> [--block N]` 主网懒加载内存分叉沙盒（Neo 版 Foundry Anvil，支持免私钥 `impersonateAccount`、改余额、时间快进、秒级 `snapshot/revert`）** 与 **`neo-node dev` 1 秒零空转全栈私链**；
   - 上线 `debug_traceTransaction / debug_traceBlock` 时间旅行调试器（调用树、Storage Diff、资产流向图、Huyao femtoGAS 火焰图、VS Code `.neodbg` 导出）；
   - 发布 **`@neo-rs/web-light-client` 浏览器零信任 WASM NPM 包**，与节点 Proof-Carrying RPC 及断线重放实时流（WebSocket / gRPC / Webhook）完成端到端闭环；
   - 完成正交子命令 CLI、全入口自动识别并双向对照 `N...` 地址 / `0x` 大端哈希 / 小端 Base64 / `.neo` NNS 域名、`rustc` 级带修复示例的可行动报错诊断、`neo-node init` 硬件自适应向导、`neo-node doctor` 一键体检（含 NTP 时钟漂移预警）、`neo-node tui / attach` 终端 `btop` 仪表盘、一体化 Web 区块浏览器管理台、黑匣子飞行记录仪（Flight Recorder）、在线 `pprof` 火焰图及 K8s / Systemd / Windows Service 生产套件。
3. **`v1.0.0 GA` 铁血验收签发**：
   - **全历史零分叉**：主网与测试网从 Genesis `0` 至最新高度（含 `15,990,000` Huyao 及链上模拟激活 `Iara`）全量重放，`StateRoot`、`VMState`、`ApplicationLogs` 与官方 C# `v3.11.3` **100% 零差异**；
   - **极限压测与硬件 SLO**：
     - *4C/8G 边缘节点（`Pruned`）*：稳态 RSS **≤ 3.5 GB** 绝不 OOM，磁盘 **≤ 60 GB**，Snap Sync **< 8 分钟**；
     - *8C/16G 标准全节点（`Full`）*：稳态 RSS **≤ 8 GB**，磁盘 **≤ 160 GB**，Snap Sync **< 4 分钟**，全历史 Staged Sync **< 2.5 小时**，混合块吞吐 **≥ C# v3.11.3 的 5x**；
     - *16C/64G 机构共识验证机*：区块验证+提交 P99 **< 80 ms**（P999 **< 150 ms**），单机只读 `invokescript` **≥ 15,000 QPS**；
   - **数学、混沌与安全供应链闭环**：三端语义差分 Fuzz **≥ 1 亿次变异零偏差**；`MadSim` 混沌网络 **≥ 100,000 轮随机种子脑裂/掉电恢复通过**；`Miri` + `Loom` + `Kani` 100% 绿灯；主网 Shadow Canary 连续运行 **≥ 30 天零熔断零内存泄漏**；独立安全审计高/中危清零；全平台 **可复现构建（Reproducible Builds + SLSA Provenance + SBOM + Cosign 签名）** 一键分发。

---

## 四、交叉审计新增专项 Backlog（16 项核实清单与排期）

针对 `neo-storage`、`neo-vm`、`neo-p2p`、`neo-rpc-server`、`neo-primitives`、`neo-cryptography`、`neo-consensus` 与 `neo-node` 的穿透复核清单（逐项区分已落地与待排期）：

| 批次 | 核实项与精确位置 | 状态 | 终态处置 |
| :--- | :--- | :--- | :--- |
| **Batch 1** | MDBX `mmap` 文件页（`RssFile`）被计入 `VmRSS` 导致 P2P/节点内存守卫误报 `Critical`（`neo-node/src/memory_guard.rs`、`neo-p2p/src/memory_pressure.rs`） | **已修复** | Linux 优先读 `RssAnon:`（回退 `VmRSS - RssFile` / `VmRSS`）；Windows `neo-node` 切 `GetProcessMemoryInfo` `PrivateUsage` |
| **Batch 1** | P2P 单连接入站队列 `64 MiB` 放大风险（`neo-p2p/src/p2p/remote_node.rs`、`handshake.rs`、`local_node/state.rs`） | **已修复** | 单连接降至 `8 MiB`，新增按 `LocalNode` 隔离的 `256 MiB` 全局上限与 `Drop` 自动归还 `InboundQueueAccount`（零泄漏、多实例隔离） |
| **Batch 1** | `neo-storage/src/cache/` 全仓零外部调用死目录（仅 `trackable.rs` 复用 `Trackable`） | **已删除** | `Trackable` / `TrackableEntry` 迁入 `persistence/data_cache/trackable.rs`，删除 `src/cache/` 及 `ClonedCache`/`cache::DataCache` 死重导出 |
| **Batch 1** | `TeeRuntime::hardware_attested()` 在 `--release` 下误判 `Software` 为硬件证明（`neo-wallets/src/tee/runtime.rs`） | **已修复** | 增加 `config.backend.is_hardware()` 门禁（Wave 3.5 已验证） |
| **Batch 2（高危 UB/并发）** | `ExecutionEngine` 自引用裸指针 `HostPtr`（`neo-vm/src/execution_engine/mod.rs`）迫使 `RpcServer::sessions` 使用全局 `Mutex<HashMap<Uuid, Session>>`（`neo-rpc-server/src/rpc_server.rs`） | **已修复** | 彻底删除 `HostPtr` 与 `attach_host()`，全链路改为零 `unsafe` 的作用域借用 `execute_with_host<H: InteropHost>` 与 `invoke_with_vm`；`RpcServer::sessions` 升级为 `DashMap<Uuid, (String, Arc<Mutex<Session>>)>` + 原子配额锁 `session_insert_lock` |
| **Batch 2（多实例隔离）** | 进程级静态 `MESSAGE_HANDLERS: OnceLock<RwLock<Vec<...>>>` 每帧加读锁 `.clone()` 且多实例串台（`neo-p2p/src/p2p/remote_node/message_handlers.rs`） | **已修复** | 下沉至 `LocalNode` 实例级 `MessageHandlerRegistry`（`RwLock<Arc<[MessageHandlerEntry]>>` 不可变快照，O(1) 零拷贝分发、零串台） |
| **Batch 2（内存守卫统一）** | `neo-p2p/src/memory_pressure.rs` 与 `neo-node/src/memory_guard.rs` 双套监控重叠且依赖 `sysinfo` | **已修复** | 共享 `parse_proc_status_anon_bytes`；Linux 上 `neo-p2p` 移除 `sysinfo`（迁入 `cfg(not(target_os = "linux"))`）；Windows `neo-node` 切 `PrivateUsage` |
| **Batch 3（存储引擎提速）** | `StoreCache` `SNAPSHOT_INTERNAL_REFS = 7`（6 个装箱闭包）与 `ReadCache` 叠加 `MdbxStore` `mmap`；`MdbxStore` 单表 `data_dbi`/`meta_dbi` | **部分完成（多 DBI 延后）** | 消除 6 个闭包为单一 `StoreBacking` 枚举（`SNAPSHOT_INTERNAL_REFS: 7 -> 1`）；新增 `Store::is_memory_mapped()` 在 `MdbxStore` 默认关闭冗余 `ReadCache`（保留 `hot_key_cache`）。`MdbxStore` 多 DBI 拆分暂缓：当前 `SCHEMA_VERSION = 1`，需先补基准测试与 v2 平滑迁移器后再切换 |
| **Batch 4（依赖/结构精简）** | `key_builder.rs`、`blake2*`、`zstd`、`p12`/`sha1`、`sysinfo` 与 `neo-node` 垫片文件逐项核实 | **已核实并完成可安全精简项** | 删除 `neo-node/src/` 4 个死重导出垫片（`hsm_wallet.rs`/`tee_wallet.rs`/`probe_containment.rs`/`probe_controller.rs`）。核实保留：`neo-execution/src/key_builder.rs`（已是 `neo_storage::KeyBuilder` 薄 `Deref` 包装）、`blake2b_simd`/`blake2`（分别用于 BLAKE2b AVX-512 与 Blake2s256）、`zstd`（已为 `optional = true`）、`p12`/`sha1`（`rpc_tls.rs` `.pfx` 解析）、`neo-node` `sysinfo`（`DiskExt` 磁盘检查）。`neo-primitives` `std` 隔离与 `neo-consensus/src/mempool/` 剥离保留至后续架构批次 |
