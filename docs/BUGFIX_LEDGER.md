# neo-rs 缺陷与修复清单

[v1.3.2 Verification Record](releases/v1.3.2-validation.md)汇总 1.3.2 发布前门禁、性能优化与已修复问题。[v1.3.1 备份恢复与发布核对](releases/v1.3.1-validation.md)列出备份、恢复和发版问题。[v1.3.0 发布前核对记录](releases/v1.3.0-validation.md)另列安装、脚本、浏览器、验证工具和发布流程的问题。以下数字与分支状态以各轮清点时间为准。

> 本页保留首轮 266 项的编号、证据和统计口径。[共识恢复与交易隔离](CONSENSUS_RECOVERY_REVIEW.md)另列 62 项，[快照恢复](NCSP_RESTORE_REVIEW.md)新增 27 项，[快速同步与进度复核](NCSP_SYNC_ACCEPTANCE.md)新增 14 项。累计确认并在本地修复 **369 项**，其中运行、客户端和部署 300 项，工具与测试 69 项。快照恢复一轮的 5 项开发中问题单列。

**已确认并在本地工作区修复 266 项**，其中产品、示例客户端和部署 203 项，校验与测试工具 63 项。清点日期为 2026-12-27。截至这轮清点，修复已按任务提交至本地 `main` 分支，尚未推送或部署到生产环境。

第一版列了 125 项。三组独立复核和对历史失败用例的补查，移出 6 项能力补充或测试加固，补入 60 项遗漏。后续复测又发现并修复发布汇总错误（N186）和跨平台依赖解析错误（N187）。此前日志汇总漏掉了 Linux 测试根目录，补查到 4 项已修复的行为（N188–N191）。其中同一签名日志的预检和实际打开问题合并计数。再用普通账户复查主网校验流程，定位并修复 10 项工具问题（N192–N201）。随后对照实际导入、升级、私网观测和校验工具的调用流程，补入 N202–N227。参考状态根预下载器再补入 N228–N236。N237–N247 来自委员会签后交接、治理解读和 NeoFS、私网、N3 服务注册前的参数检查。N248–N249 是深层 RPC 诊断调用的快照释放和 JSON 回读问题。N250–N256 涵盖私网落盘刷新、签名轮次交接、集成页与监督器停机。N257 是三方对照程序的跳过误报。N258–N261 涉及低空间回滚、失败备份与状态提示。N262–N264 涵盖回环服务验收、时钟调整和真实签名状态的监测。N265 来自四席候选人升级后未能重新进入签名轮次的排查，恢复连接和监控提示按同一原因计一项。N266 归并了服务计划与启动时 Web 访问和签名参数的差异。N267 由交易所收件箱跨页交易定位复测发现。N268–N271 来自解压包、Python 3.8 和私网启动入口复测。N272 覆盖分段传输时的拒绝响应。完整 MCP 消息超限和发布包缺项分别并入 N086、N113。同一回环服务的别名自比归入 N196，NeoFS 延迟样本归入 N083。原编号保留，未计入的条目放在末尾，最大编号不是缺陷总数。

## 统计和证据

- 审计起点覆盖 `v1.2.0`（`ab6a768c1`）至 `606b3b284` 的 19 个提交，也包括此后本轮开发和联调中发现并修好的问题。未逐项二分引入提交，不能把这些问题全部归于原有版本。
- 按能够单独验证的错误行为计数，同一故障出现在 Web、Agent、监控等多处只计一次。独立触发条件和独立的错误结果可以分别计数。这个数字不代表独立根因数、漏洞数或线上事故数。
- 综合原始记录和独立旧版复测，**266 项**有前后对照。旧版复测给 N003、N040、N049、N061、N064、N066、N081、N082、N088、N089、N090、N091、N100、N101、N104、N105、N106、N108、N111、N112、N118、N119、N120、N121、N260 补齐了前后证据。另有 N046、N067、N078、N092、N093、N110、N122、N123、N178 的进程或受控试验日志。
- 分阶段看，原始日志中 232 项有同名用例从失败到通过的记录，16 项附当前通过的回归用例，18 项依据实机联调、工作流、代码或[复审记录](OPTIMIZATION_REVIEW.md)。若同一用例覆盖多项行为，首次失败可能停止在较早的断言。不能推断每个断言都独立复现过。
- 上述 232 项对应 227 个不同测试名。N028、N029、N030 共用交易状态测试，N069、N070 共用就绪检查测试，N065、N162 共用候选人状态测试，N113、N269 共用原生包校验测试。这四组的每一项均有各自的失败记录。计入当前回归后，合计 243 个不同测试名。
- 逐项清单的“旧版”链接到本次独立复测，“前后”指原始日志中同名用例在两个阶段的结果，“回归”指当前用例通过，“复审”链接到详细记录。证据来自不同阶段，部分测试在此期间补充了断言。仅保留现有证据支持的结论。

## 旧版独立复测

把重点场景的测试装入独立源码副本。Rust 夹具只在测试模块运行，脚本夹具使用临时目录和离线输入。确认断言失败的实际原因后再计入。缺少功能、无法编译、准备数据失败均不算复现。表中的各行有重叠，不能相加。

| 版本 | 实测用例 | 对应编号 | 已测场景均复现的编号数 |
| --- | ---: | ---: | ---: |
| `v1.2.0` | 96 | 85 | 83 |
| `282163d84` 的 RPC 子集 | 24 | 24 | 24 |
| 审计起点 `606b3b284` | 146 | 134 | 134 |
| 本地修复版本，同审计起点输入 | 146 | 134 | 0 |

- 在 `606b3b284` 直接复现的 134 项为 N001–N007、N009、N012–N013、N018–N019、N021–N030、N034–N037、N040–N045、N049–N056、N058–N059、N061、N064、N066、N081–N082、N088–N091、N094–N101、N104–N108、N111–N112、N114、N118–N121、N126–N127、N132–N137、N184–N185、N187、N189–N207、N209–N212、N215–N225、N227–N236、N249、N252–N253、N257–N260、N265。同一组对照在修复版本通过。
- 其中在 `v1.2.0` 也复现了 83 项，为 N001–N007、N009、N044–N045、N049–N050、N058–N059、N061、N064、N066、N081、N089–N091、N111–N112、N114、N118–N121、N126–N127、N134、N136–N137、N184–N185、N187、N189–N207、N209–N212、N215–N225、N227–N236、N249、N257、N265。N107 的两种场景中，有编号空档的轮换丢失旧归档，路径受阻后的重试用例通过。部分复现单列，未归入该列。其余编号仅根据适用范围记录，没有推算是哪一版引入。
- N118、N119 用离线桩核对 Python 运行器的分派和归类。N120、N121、N257 实际运行 Go 驱动，三版均使用 neo-go v0.125.0。`v1.2.0` 的原始依赖清单在本机只读构建时要求更新，因此只在临时副本换用当前 `go.mod` 与 `go.sum`，保留旧版全部 Go 源文件。这三项验证的是固定依赖下的旧驱动。
- N192–N201 分别在两版历史代码和工作树对照 14 个用例。两版主网校验脚本的 Git 内容相同。本地假 RPC 用于核对实际请求、报告和断点，测试导入器用于记录采样命令。重复字段、别名和响应编号问题按同一输入校验错误计一项。调度内存和写盘量的改善不计入缺陷总数。
- 另有 23 个脚本用例比较普通导入、逐块校验、断点和采样路径，2 个 MDBX 用例复核缺块归档与恢复索引。两版历史代码各出现 25 个失败，当前工作区各项通过。部分用例对应同一编号。N208 只在本轮调度改动以后出现。
- 参考根预下载器单独对照 10 个用例，两版历史脚本内容相同。回复包络与根值歧义合并为一项。另计错误高度，因为它可发生在只有唯一、格式完全正确的根值时。所有下载用例都使用模拟 RPC 和临时文件。
- N248 是 Windows 工作区和单测进程报出的栈溢出，命名用例随进程退出，记录中保留线程名及错误原文。它与 N249 的 JSON 解码失败分开统计。N249 在释放方式已修正的版本上仍能单独复现。
- N252、N253 对照测试在 Linux 运行独立监督进程，子进程收到停止请求后分别返回 75 或被 SIGKILL 终止。旧版 v1.2.0 没有这条转发分支，未套用上述用例。N258–N260 在临时目录复测回滚、写入中断和退出日志。N258 的版本对照检查旧程序的文件标识，低空间运行另在隔离环境验证。
- N132 用相同的 65 条余额夹具复核。`v1.2.0` 通过，`282163d84` 引入按 64 条一页读取余额的实现后出现跨页混读，`606b3b284` 仍可复现。父提交 `fcf5c2175` 原样因钱包费率类型不一致编译失败，仅在单独对照副本采用后续提交中相同的一行 `i64::from` 转换后，该测试通过。这一额外对照不计入上表。
- [逐项复测观察](#逐项复测观察)按编号列出审计起点的实际结果。复测只说明所列输入的行为，不能断定其余问题何时引入。

## 建议优先复核

- **交易所资金判断**　N025–N033、N132–N138、N213、N267。核对日志完整性、合法终态冲突、区块归属、确认数及索引连续性。误报的 12,345 个 GAS 最小单位来自合成测试，没有据此认定发生实际资金损失。
- **共识与停机**　N061–N072、N139–N153、N250–N251、N255–N256、N264–N265。核对换视图、指定服务切换和私网恢复。节点进程活着并不能证明它能参与下一轮签名。
- **签名与配置**　N075–N079、N154–N175。核对实际签名账户、网络、费用上限、提案哈希和模拟结果，重启后再次核对生效身份。
- **发布与恢复**　N093–N114、N176–N178、N186、N252–N254、N258–N261。核对安装目标、候选摘要、观察期和退出状态，保留可恢复版本。

## 按模块汇总

同一模块在不同阶段发现的问题合并统计，每项只归入一个模块。

| 模块 | 已在本地修复 |
| --- | ---: |
| 存储、执行与硬分叉 | 13 |
| 交易预检、交易池与重播 | 14 |
| 交易所收款、回执与日志 | 16 |
| 代币索引和应用日志恢复 | 21 |
| 区块同步与导入 | 11 |
| 共识、Oracle 与节点状态 | 32 |
| 管理台、签名及 Agent | 34 |
| 升级、服务、容器及发布 | 46 |
| 校验与测试工具 | 63 |
| 角色配置与签名身份 | 14 |
| RPC 诊断回执 | 2 |
| **合计** | **266** |

## 按编号核对

| 编号范围 | 类别 | 确认 | 已修复 |
| --- | --- | ---: | ---: |
| N001–N007、N009 | 存储、执行与硬分叉 | 8 | 8 |
| N010–N013、N015–N020 | 交易预检、交易池与重播 | 10 | 10 |
| N021–N033、N267 | 交易所收款、回执与日志 | 14 | 14 |
| N034–N037、N039–N049 | 代币索引和应用日志恢复 | 15 | 15 |
| N050–N060 | 区块同步与导入 | 11 | 11 |
| N061–N070、N072 | 共识、Oracle 与节点状态 | 11 | 11 |
| N073–N079、N081–N088、N263、N272 | 管理台、签名及 Agent | 17 | 17 |
| N089–N114 | 升级、服务、容器及发布 | 26 | 26 |
| N115–N124 | 离线校验、差分与验收工具 | 10 | 10 |
| N126–N138 | 补查 · 执行、交易和索引 | 13 | 13 |
| N139–N153 | 补查 · 角色、选举和服务 | 15 | 15 |
| N154–N164 | 补查 · 启动配置与签名身份 | 11 | 11 |
| N165–N178 | 补查 · 管理台和部署 | 14 | 14 |
| N179–N185 | 补查 · 校验工具 | 7 | 7 |
| **N186** | 后续复核 · 发行包 | 1 | 1 |
| **N187** | 后续复核 · 校验工具 | 1 | 1 |
| N188–N191 | 补充隔离测试 · 健康检查与签名配置 | 4 | 4 |
| N192–N201 | 普通账户复测 · 主网校验工具 | 10 | 10 |
| N202–N210 | 主网验证集成 · 校验工具 | 9 | 9 |
| **N211** | 归档导入上限 | 1 | 1 |
| **N212** | 导入进度 · 校验工具 | 1 | 1 |
| N213–N214 | 交易所与升级联调 | 2 | 2 |
| N215–N216 | 归档中断与恢复 | 2 | 2 |
| N217–N225 | 主网证据与断点 · 校验工具 | 9 | 9 |
| **N226** | 私网管理与 Agent | 1 | 1 |
| **N227** | 校验终点 · 校验工具 | 1 | 1 |
| N228–N236 | 参考状态根预下载 · 校验工具 | 9 | 9 |
| N237–N238 | 委员会审批和交接 | 2 | 2 |
| N239–N242 | NeoFS 服务配置 | 4 | 4 |
| N243–N247、N266 | 服务计划和启动参数 | 6 | 6 |
| N248–N249 | RPC 诊断回执 | 2 | 2 |
| N250、N255–N256 | 私网监控 | 3 | 3 |
| **N251** | 管理台 | 1 | 1 |
| N252–N254 | 服务监督 | 3 | 3 |
| N257、N262 | 校验工具 | 2 | 2 |
| N258–N260 | 升级与恢复 | 3 | 3 |
| **N261** | 管理台与回滚 | 1 | 1 |
| N264–N265 | 共识与监控 | 2 | 2 |
| N268–N271 | 校验工具：系统验收 | 4 | 4 |
| 合计 | 不含末尾单列项 | 266 | 266 |

## 存储、执行与硬分叉

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N001 | StateService 原始键被范围扫描漏掉 | 统一正反向扫描、限量读取和分页。 | [旧版](#逐项复测观察) · [前后](../neo-storage/src/persistence/data_cache/cache/tests.rs#L1544) · [复审 24](OPTIMIZATION_REVIEW.md#L24) |
| N002 | 已删除的键重写后仍被删除缓存遮住 | 重新读取时按最新可见值处理。 | [旧版](#逐项复测观察) · [前后](../neo-storage/src/persistence/data_cache/cache/tests.rs#L1747) · [复审 24](OPTIMIZATION_REVIEW.md#L24) |
| N003 | 限量扫描时，短原始键和合约零号键只返回一条 | 修正有序键比较，同一次扫描能按预期顺序读到两条。 | [旧版](#逐项复测观察) · [回归](../neo-storage/src/persistence/data_cache/cache/tests.rs#L1526) · [复审 24](OPTIMIZATION_REVIEW.md#L24) |
| N004 | 晚返回的旧读覆盖新一代缓存 | 命中、未命中和预热都复核缓存代次。 | [旧版](#逐项复测观察) · [前后](../neo-storage/src/persistence/data_cache/cache/tests.rs#L102) · [复审 25](OPTIMIZATION_REVIEW.md#L25) |
| N005 | 原生合约共享缓存跨快照串值 | 按存储与固定视图隔离价格、封禁和合约状态。 | [旧版](#逐项复测观察) · [前后](../neo-execution/src/application_engine/state/constructors.rs#L902) · [复审 26](OPTIMIZATION_REVIEW.md#L26) |
| N006 | 显式高度查询使用引擎的当前高度 | 按调用方请求的高度查询策略。 | [旧版](#逐项复测观察) · [前后](../neo-execution/src/application_engine/state/constructors.rs#L794) · [复审 26](OPTIMIZATION_REVIEW.md#L26) |
| N007 | 提交后读镜像与底层冻结视图不一致 | 区分保留镜像和待提交写入，避免继续复用旧视图。 | [旧版](#逐项复测观察) · [前后](../neo-storage/src/persistence/data_cache/cache/tests.rs#L821) · [复审 27](OPTIMIZATION_REVIEW.md#L27) |
| N009 | Huyao 已按配置激活但策略行滞后时，账本仍写入 NONE | 串行与并行写入均按执行块高度和配置判断，核对 HALT 和 FAULT。 | [旧版](#逐项复测观察) · [前后](../neo-system/src/neo_system/parallel_execution/tests.rs#L433) · [复审 142](OPTIMIZATION_REVIEW.md#L142) |

## 交易预检、交易池与重播

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N010 | 本机模拟超时被当成合约 FAULT | 单独标注执行超时，管理台提示结果未定。 | [前后](../neo-rpc-server/src/exchange_api.rs#L2415) · [复审 35](OPTIMIZATION_REVIEW.md#L35) |
| N011 | 管理台显示静态发送人上限，遗漏生效中的临时限额 | 显示实际生效的较小上限，撤销临时策略后恢复。 | [前后](../neo-rpc-server/src/admin/tests/mempool.rs#L46) · [复审 35](OPTIMIZATION_REVIEW.md#L35) |
| N012 | 预检忽略同一付款人在池内已预留的费用 | 用真实预留、替换和冲突状态做无副作用预检。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L2574) · [复审 37](OPTIMIZATION_REVIEW.md#L37) |
| N013 | 低系统费交易借用 RPC 执行额度显示 HALT | 按交易本身的预算试运行，同时保留 RPC 上限。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L2446) · [复审 38](OPTIMIZATION_REVIEW.md#L38) |
| N015 | 本地见证超时被缓存成交易无效 | 区分本机失败与确定无效，允许重新验证。 | [前后](../neo-execution/src/ledger/validation/transaction.rs#L897) · [复审 73](OPTIMIZATION_REVIEW.md#L73) |
| N016 | 共识提案选取时间不足却惩罚交易脚本 | 剩余本地预算不足时不误记脚本失败。 | [前后](../neo-node/src/consensus/proposal/tests.rs#L402) · [复审 74](OPTIMIZATION_REVIEW.md#L74) |
| N017 | 同一对等连接无法再公告或取回同一交易 | 修正旧发送记录对新请求的阻挡。 | [前后](../neo-p2p/src/p2p/remote_node/inventory/tests.rs#L441) · [复审 78](OPTIMIZATION_REVIEW.md#L78) |
| N018 | 过期提现仍显示待广播 | 按查询高度和交易有效期过滤。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L2638) · [复审 79](OPTIMIZATION_REVIEW.md#L79) |
| N019 | 重播总取队首，后续提现长期轮不到 | 按到期高度和哈希分批轮转。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L2817) · [复审 79](OPTIMIZATION_REVIEW.md#L79) |
| N020 | 暂扣或释放后页面仍显示旧结果 | 撤销旧结果并刷新交易池，管理员可重新查账。晚返回的旧请求不能回填。 | [前后](../scripts/test_admin_refresh.mjs#L3776) · [复审 262](OPTIMIZATION_REVIEW.md#L262) |

## 交易所收款、回执与日志

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N021 | 应用日志缺失时丢失账本已有的执行终态 | 优先使用账本证据，保留信息来源。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L2902) · [复审 39](OPTIMIZATION_REVIEW.md#L39) |
| N022 | 资产筛选空值或冲突别名可能扩展查询范围 | 空数组匹配零项，拒绝无效输入。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L1586) · [复审 40](OPTIMIZATION_REVIEW.md#L40) |
| N023 | 用其他高度的验证进度判断本块状态根 | 按目标高度读取已存的见证记录，查询不重新验签。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L3515) · [复审 41](OPTIMIZATION_REVIEW.md#L41) |
| N024 | 大返回栈占满日志预算，导致转账通知消失 | 优先按序保留通知，显式报告截断。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/application_logs/service/tests.rs#L1593) · [复审 57](OPTIMIZATION_REVIEW.md#L57) |
| N025 | 成功执行的转账通知缺失或截断仍能返回收款结果 | 通知不全或选定资产的参数不可解析时阻断整页。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L1662) · [复审 59](OPTIMIZATION_REVIEW.md#L59) |
| N026 | 账本 FAULT 与日志 HALT 冲突仍生成入账候选 | 冲突时保留账本终态并拒绝该页收款。合成用例曾误报 12,345 个 GAS 最小单位。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L3136) · [复审 63](OPTIMIZATION_REVIEW.md#L63) |
| N027 | 同笔交易有多条执行记录，可能同时出现 HALT 转入和 FAULT 计数 | 多条记录含成功时拒绝提取，重复失败只计一次。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L1725) · [复审 276](OPTIMIZATION_REVIEW.md#L276) |
| N028 | 收录高度错位产生错误确认数 | 核对链尖和交易所在高度，拒绝未来或错位记录。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L3360) · [复审 67](OPTIMIZATION_REVIEW.md#L67) |
| N029 | 交易体或所属区块与目标哈希不符仍被信任 | 交叉核验可用的交易体、区块哈希和交易列表。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L3360) · [复审 67](OPTIMIZATION_REVIEW.md#L67) |
| N030 | 确认读取失败或收录归属校验失败时过早清除提现重播登记 | 这些错误保留登记。Web 和 Agent 只读查询不修改跟踪。执行终态冲突另按 N026 处理。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/exchange_api.rs#L3360) · [复审 67](OPTIMIZATION_REVIEW.md#L67) |
| N031 | 逐笔客户端将链尖区块哈希误接受为更早高度的区块哈希 | 与批量查询一致，链尖哈希只能用于链尖高度。 | [前后](../scripts/test_agent_receipt.py#L161) · [复审 277](OPTIMIZATION_REVIEW.md#L277) |
| N032 | 客户端接受产生转入事件的不同交易数多于本块成功交易数 | 按不同交易哈希计数，允许同笔交易产生多次转入。 | [前后](../scripts/test_agent_receipt.py#L171) · [复审 277](OPTIMIZATION_REVIEW.md#L277) |
| N033 | 批量续扫将同笔转入合计超限的整页标成完成 | 同笔按整数累加，等于 2²⁵⁵ − 1 时允许通过，超限拒绝整页。早期逐笔客户端已正确拒绝。 | [前后](../scripts/test_agent_scan.py#L167) · [复审 277](OPTIMIZATION_REVIEW.md#L277) |
| N267 | 已入库的收款交易在新区块再次出现，若本次只涉及转出或同页另有异常交易，收件箱可能推进断点或仅提示另一笔异常 | 对照当前页两种标准的全部可见交易与本库已保存的收款。遇到位置冲突返回 duplicate_transaction，保留待收、已确认和原检查点。 | [前后](../scripts/test_agent_outbox.py#L175) |

## 代币索引和应用日志恢复

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N034 | NEP-11 与 NEP-17 部分提交就推进共同游标 | 整组提交成功后才发布进度。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/tokens_tracker/runtime.rs#L927) · [复审 42](OPTIMIZATION_REVIEW.md#L42) |
| N035 | 跳过一个区块后下一次成功让代币进度跨越缺口 | 保留最后连续高度，补齐之前不报告追平。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/tokens_tracker/runtime.rs#L1004) · [复审 42](OPTIMIZATION_REVIEW.md#L42) |
| N036 | 同高异链的代币索引无法区分 | 绑定网络、区块哈希和高度，旧库明确标记未核实。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L1044) · [复审 43](OPTIMIZATION_REVIEW.md#L43) |
| N037 | 元数据查询超时被当作资产不存在 | 逐账户返回超时，允许后续重查。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/rpc_server_tokens_tracker/tests.rs#L834) · [复审 44](OPTIMIZATION_REVIEW.md#L44) |
| N039 | 预检接受小写标准名，运行时漏开 NEP-17 | 交易所与归档角色统一标准名称和实际配置。 | [前后](../neo-node/src/startup/config/role/tests.rs#L158) · [复审 47](OPTIMIZATION_REVIEW.md#L47) |
| N040 | 重新启用代币标准后，未识别停用期间的余额或历史缺口 | 分别记录两种标准的历史和余额缺口。 | [旧版](#逐项复测观察) · [回归](../neo-rpc-server/src/tokens_tracker/runtime.rs#L1110) · [复审 48](OPTIMIZATION_REVIEW.md#L48) |
| N041 | 已有旧块时首次开空索引，漏掉起始区间 | 记录开始覆盖高度，不将后续连续写入当成全历史。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L930) · [复审 49](OPTIMIZATION_REVIEW.md#L49) |
| N042 | 首批仅写入一种标准，重启后丢失未完成状态 | 第一次部分写入即保留未完成标记。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/tokens_tracker/runtime.rs#L1184) · [复审 49](OPTIMIZATION_REVIEW.md#L49) |
| N043 | 余额刷新失败后仍返回旧金额，未提示该账户数据不完整 | 按账户标记不完整，直至重新核实。用例中旧金额为 42，未受影响账户单独判定。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/rpc_server_tokens_tracker/tests.rs#L563) · [复审 50](OPTIMIZATION_REVIEW.md#L50) |
| N044 | 导入转在线后停机，应用日志游标从 9 倒退到 8 | 清除过期导入进度，停机重开后核对已提交高度。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/application_logs/service/tests.rs#L716) · [复审 94](OPTIMIZATION_REVIEW.md#L94) |
| N045 | 中间一块日志写失败，重启却显示已追平 | 持久化缺口，保留最后连续水位。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/application_logs/service/tests.rs#L806) · [复审 95](OPTIMIZATION_REVIEW.md#L95) |
| N046 | 重导已存在区块跳过日志缺口，下一块使网关假就绪 | 追加和开放服务前复核链头及回执。 | [实测](#开发阶段实测) · [回归](../neo-node/src/sync/import_acc/tests/part_2.rs#L83) · [复审 96](OPTIMIZATION_REVIEW.md#L96) |
| N047 | 交易所或归档角色以空主库搭配旧索引时，创世写入覆盖原进度 | 新链写入前检查两个索引库。 | [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L1396) · [复审 97](OPTIMIZATION_REVIEW.md#L97) |
| N048 | 交易所或归档角色只有创世块时，再启用空代币索引缺少初始余额 | 隔离重演创世块，只补确认为空的索引。 | [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L1296) · [复审 98](OPTIMIZATION_REVIEW.md#L98) |
| N049 | 离线备份误接受与已有插件不匹配的空主库 | 先检查目标网络和创世块，异常时不改索引。 | [旧版](#逐项复测观察) · [定位](../neo-node/src/startup/run/maintenance.rs) · [复审 99](OPTIMIZATION_REVIEW.md#L99) |

## 区块同步与导入

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N050 | 乱序块被拒或批量入链后，中间高度的已验证副本未清理 | 按处理结果清理，成功时保留应保留的链尖副本。 | [旧版](#逐项复测观察) · [前后](../neo-system/src/blockchain/tests/part_2.rs#L627) · [复审 89](OPTIMIZATION_REVIEW.md#L89) |
| N051 | NCSP 再导出丢失仅有哈希的确认记录 | 保留哈希与收录高度，缺失的交易体保持未知。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L505) · [复审 92](OPTIMIZATION_REVIEW.md#L92) |
| N052 | 失败的 NCSP 导入重试时沿用旧索引 | 按未完成标记清理派生状态，保护正常非空链。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L1454) · [复审 92](OPTIMIZATION_REVIEW.md#L92) |
| N053 | NCSP 恢复省略验证脚本的区块头时，最后携带脚本的高度记录错误 | 按同一签名者回溯到窗口内可核实的脚本。用例从 H3 回到 H2。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L396) · [复审 145](OPTIMIZATION_REVIEW.md#L145) |
| N054 | NCSP 接受区块头版本回退 | 在头序列和尾部执行使用前序版本检查。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L354) · [复审 145](OPTIMIZATION_REVIEW.md#L145) |
| N055 | 最大高度下锚点窗口多保留一块 | 修正高度边界计算。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L293) · [复审 145](OPTIMIZATION_REVIEW.md#L145) |
| N056 | NCSP 接受与 Huyao 高度不符的交易状态 | 导入与导出逐高度检查终态。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/ncsp/tests.rs#L306) · [复审 145](OPTIMIZATION_REVIEW.md#L145) |
| N057 | 仅哈希交易记录带多余尾字节仍可通过 | 严格核对记录形状，区分冲突占位和真实收录。 | [前后](../neo-execution/src/native/ledger_contract/storage.rs#L1132) · [复审 145](OPTIMIZATION_REVIEW.md#L145) |
| N058 | 内存节点错误选中自动同步，启动被持久化要求阻断 | 内存后端跳过自动下载，显式快速同步仍要求持久存储。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/startup/run/bootstrap.rs#L338) · [复审 93](OPTIMIZATION_REVIEW.md#L93) |
| N059 | 新持久库指定 NeoFS 归档同步时同时选中自动快速同步 | 显式来源优先，只开启指定的 NeoFS 同步。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/startup/run/bootstrap.rs#L382) · [复审 93](OPTIMIZATION_REVIEW.md#L93) |
| N060 | 内存后端导入普通 ACC 直到需要持久化检查点才失败 | 预检在产生启动副作用之前拒绝。对应回归和所在的 7 项预检通过。 | [前后](../neo-node/tests/autoupgrade.rs#L353) |

## 共识、Oracle 与节点状态

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N061 | 重发换视图消息混用首票时间戳与后续见证 | 成对保存首票内容，七席共识服务的内存恢复包用例通过。 | [旧版](#逐项复测观察) · [回归](../neo-consensus/src/service/tests/change_view.rs#L52) · [复审 75](OPTIMIZATION_REVIEW.md#L75) |
| N062 | 定时器先观察到新视图时漏记切换次数 | 统一切换入口，保持已收到的提案并防止重复处理。 | [前后](../neo-node/src/consensus/tests.rs#L907) · [复审 76](OPTIMIZATION_REVIEW.md#L76) |
| N063 | Oracle 响应排队即被当成完成，本地超时后不再推进 | 按实际入池回执处理，仅对仍获授权且未完成的请求，在本机校验失败后重投一次。 | [前后](../neo-oracle/src/service/tests/part_2.rs#L214) · [复审 77](OPTIMIZATION_REVIEW.md#L77) |
| N064 | Oracle 获指定时因钱包读写锁重入而停滞 | 缩短读锁作用域，复验授权、撤销、恢复。 | [旧版](#逐项复测观察) · [定位](../neo-oracle/src/service/handlers.rs#L83) |
| N065 | 服务停掉后管理台仍显示旧轮次或签名状态 | 同次采样产生状态、签名高度与进度。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L481) · [复审 228](OPTIMIZATION_REVIEW.md#L228) |
| N066 | 诊断把错误签名高度的进度算入当前轮 | 核对 H+1 和数据类型，单独兼容缺字段旧版。 | [旧版](#逐项复测观察) · [回归](../neo-probe/src/ai_agent/runtime/status.rs#L389) · [复审 250](OPTIMIZATION_REVIEW.md#L250) |
| N067 | 旧式共识配置已在出块但持续显示等待轮次 | 启动与恢复后共用进度发布逻辑。 | [实测](#开发阶段实测) · [定位](../scripts/test_agent.py#L535) · [复审 273](OPTIMIZATION_REVIEW.md#L273) |
| N068 | 收到未来区块头或快速同步时沿用上一轮状态根投票就绪标记 | 新观测到达后撤销就绪。未据此推断发生过误签。 | [前后](../neo-node/src/state_validator/tests.rs#L271) · [复审 279](OPTIMIZATION_REVIEW.md#L279) |
| N069 | 角色高度落后于节点时，交易所的就绪检查仍然通过 | 要求角色、链头和两项索引高度一致。未断言真实流量曾被错误路由。 | [前后](../neo-node/src/ops/health.rs#L1470) · [复审 46](OPTIMIZATION_REVIEW.md#L46) |
| N070 | Prometheus 仍显示上一高度就绪，与健康检查矛盾 | 两处复用同一角色判断，过期样本隐藏任务计数。 | [前后](../neo-node/src/ops/health.rs#L1470) · [复审 118](OPTIMIZATION_REVIEW.md#L118) |
| N072 | 私网新回执短暂领先管理器采样，浏览器和 Agent 可能查询失败 | 等候有效检查点，复读回执并按采样高度重算确认数。 | [前后](../neo-node/src/ops/devnet/monitor/receipt_tests.rs#L25) · [复审 261](OPTIMIZATION_REVIEW.md#L261) |

## 管理台、签名及 Agent

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N073 | 本地交易哈希临时禁令解除后，下一块持久化之前仍被近期拒绝缓存拦截 | 释放临时限制即允许重新请求，普通验证规则继续适用。 | [前后](../neo-system/src/neo_system/core/tests.rs#L23) |
| N074 | 交易详情查询会提前清理已过期的隔离记录 | 只读查询不消费过期记录，维护逻辑单独处理。 | [前后](../neo-rpc-server/src/admin/tests/mempool.rs#L436) |
| N075 | --admin-signing 预检接受零费用限额等无效配置 | 要求有效限额、匹配的签名器、签名用途和公钥。 | [前后](../neo-node/src/admin/actions/wallet_tests.rs#L841) |
| N076 | 多账户钱包未明确选择时按遍历顺序保存账户 | 有歧义时拒绝，明确选择后复核完整脚本哈希。 | [前后](../neo-node/src/admin/actions/wallet_tests.rs#L18) · [复审 224](OPTIMIZATION_REVIEW.md#L224) |
| N077 | 钱包预览限 50 条，却把 51 个账户的总数也报成 50 | 总数与前 50 条预览独立计算。 | [前后](../neo-node/src/admin/actions/wallet_tests.rs#L178) · [复审 224](OPTIMIZATION_REVIEW.md#L224) |
| N078 | RPC 钱包已加载，管理台没有显示对应的公开账户信息 | 读取实际挂接状态，对照有钱包和无钱包两种启动。 | [实测](#开发阶段实测) · [定位](../scripts/test_admin_console.py#L383) |
| N079 | Neo3Scan 同编号的列表与详情哈希不同，页面仍能继续预览 | 同时核对提案编号与交易哈希，变化后停止使用旧选择。 | [前后](../scripts/test_admin_refresh.mjs#L2112) |
| N081 | 区块头领先两块时仍报告零滞后，阈值为一块的就绪检查通过 | 按可见区块头计算，超过阈值返回 503。 | [旧版](#逐项复测观察) · [回归](../neo-node/src/admin/snapshot.rs#L241) |
| N082 | H1 曾继承创世块时间，导致错误的块龄 | 时间与观测高度绑定，切换高度不沿用旧时间。 | [旧版](#逐项复测观察) · [回归](../neo-node/src/startup/health_metrics.rs#L776) |
| N083 | Agent 脚本只在请求开始确认采样年龄，输出时样本可能已过期 | 输出前重新计算采样年龄。 | [前后](../scripts/test_agent_monitor.py#L1127) · [复审 274](OPTIMIZATION_REVIEW.md#L274) |
| N084 | 候选人同高度开始签名时，监控合并了旧身份与新轮次 | 检测状态变化，报告 role_changed。 | [前后](../scripts/test_agent_monitor.py#L1113) · [复审 278](OPTIMIZATION_REVIEW.md#L278) |
| N085 | 未就绪席位仍有效的提交和换视图记录在诊断中消失 | 保留同轮诊断，停机决策仍不计入该席位。 | [前后](../scripts/test_agent_monitor.py#L1370) · [复审 278](OPTIMIZATION_REVIEW.md#L278) |
| N086 | 交易所 Agent 响应过大时被归为普通服务器错误 | 包括请求 ID 和协议元数据在内，完整响应等于 1 MiB 时照常交付。超限返回 -32050 和 result_too_large，客户端可缩小查询。 | [前后](../neo-rpc-server/src/agent_exchange/tests.rs#L431) |
| N087 | 私网估算可用票数时使用了成员上一高度的角色资格 | 核对每个成员本机高度 H 与签名目标 H+1，并检查是否已落后于法定高度。 | [前后](../neo-node/src/ops/devnet/monitor.rs#L1119) |
| N088 | Huyao 前交易行中非法的 VM 状态字节 3 曾被解作 NONE | 拒绝非法状态，查询返回错误并保留跟踪。避免按合法旧记录回退日志。 | [旧版](#逐项复测观察) · [定位](../neo-rpc-server/src/exchange_api.rs#L3431) |
| N263 | 读完就绪报告后系统时钟回拨或暂停，已做的输出时效检查仍可能让过期结果恢复有效 | 检查读取顺序，用单调时钟计入等待时间。已过期或时间倒退的样本不再确认就绪或签名状态。覆盖 5000 与 5001 毫秒。 | [前后](../scripts/test_agent_monitor.py#L222) |
| N272 | 本地 Agent 拒绝请求时，分两次写入请求头和正文的客户端偶发连接重置，收不到 HTTP 拒绝状态 | 决定拒绝后，在 250 毫秒内丢弃已声明且未超限的正文，保留原响应头和状态码。跳过等待继续的请求，保留超时和并发限制。 | [前后](../neo-node/src/ops/agent/protocol/denial_tests.rs#L67) |

## 升级、服务、容器及发布

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N089 | 环境变量值 0 反而打开 WebSocket 或允许私有地址通知 | 统一布尔解析，并将通知选项纳入预检。 | [旧版](#逐项复测观察) · [复审 52](OPTIMIZATION_REVIEW.md#L52) |
| N090 | Web、浏览器、探针或 P2P 使用冲突端口仍能通过启动检查 | 启动前交叉核对监听地址与端口。 | [旧版](#逐项复测观察) · [回归](../neo-node/src/ops/listeners.rs#L358) |
| N091 | 显式健康端口占用时节点仍成功启动 | 必需端口提前预留，冲突即退出。 | [旧版](#逐项复测观察) · [回归](../neo-node/src/ops/listeners.rs#L235) |
| N092 | 可选指标端口绑定失败仍显示已配置，与正常监听无法区分 | Web 和只读 Agent 在端口占用时报告 unavailable，在正常监听时报告 started，并保留端口号。 | [实测](#开发阶段实测) · [定位](../scripts/test_node_system.py#L343) |
| N093 | 自动升级接受不能重复执行的 NCSP 启动参数 | 识别文件别名和带查询串的下载地址。 | [实测](#开发阶段实测) · [回归](../neo-node/tests/autoupgrade.rs#L405) |
| N094 | 预发布版本 rc.10 与 rc.2 比较顺序错误 | 按语义版本比较。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade.rs#L1343) · [复审 100](OPTIMIZATION_REVIEW.md#L100) |
| N095 | 升级候选包校验失败破坏了旧计划引用的暂存程序 | 分离候选文件和生效文件，校验失败保留原文件与计划。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade.rs#L1360) · [复审 100](OPTIMIZATION_REVIEW.md#L100) |
| N096 | 节点排空期间已改期仍执行旧计划 | 替换前复查当前计划。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade.rs#L1437) · [复审 100](OPTIMIZATION_REVIEW.md#L100) |
| N097 | 备份轮换删除无关文件 | 清理仅匹配受管备份。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade.rs#L1393) · [复审 100](OPTIMIZATION_REVIEW.md#L100) |
| N098 | 远程 upgrade stage 接受仅适用于本地程序的 --sha256 却不使用 | 摘要参数必须与本地 --binary 一起提供。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/cli/tests.rs#L763) |
| N099 | 回退可能向另一安装的程序路径写入 | 按受管安装路径核对回退目标，拒绝无关目标。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade.rs#L1531) |
| N100 | 观察期已通过，取消后续计划却触发旧版本回退 | 每次退出先复核当前观察期。 | [旧版](#逐项复测观察) · [回归](../neo-node/src/ops/supervisor.rs#L811) · [复审 110](OPTIMIZATION_REVIEW.md#L110) |
| N101 | 重复安排相同摘要的程序可能造成额外重启 | 用实际二进制摘要判断，避免无效的重复替换。 | [旧版](#逐项复测观察) · [复审 111](OPTIMIZATION_REVIEW.md#L111) |
| N102 | 再次回退可能覆盖此前失败记录或新排定的计划 | 已恢复时拒绝重复回退并保留记录，缺失的程序仍允许从可用备份恢复。 | [前后](../neo-node/src/ops/upgrade/automatic/tests.rs#L260) · [复审 111](OPTIMIZATION_REVIEW.md#L111) |
| N103 | 普通文件被接受为升级目录 | 预检校验现有路径，不提前创建目录。 | [前后](../neo-node/tests/autoupgrade.rs#L314) · [复审 112](OPTIMIZATION_REVIEW.md#L112) |
| N104 | 共享安装下滚动升级的计划可能被监督进程提前执行 | 为每次滚动操作隔离计划目录。 | [旧版](#逐项复测观察) · [回归](../scripts/tests/test_rolling_upgrade.py#L176) · [复审 113](OPTIMIZATION_REVIEW.md#L113) |
| N105 | 滚动脚本未充分核实另一成员的健康状态和版本 | 分阶段复核就绪地址、响应和版本，拒绝重定向。 | [旧版](#逐项复测观察) · [回归](../scripts/tests/test_rolling_upgrade.py#L254) · [复审 113](OPTIMIZATION_REVIEW.md#L113) |
| N106 | 叠加多个 Compose 文件后滚动脚本定位错误的服务 | 保留完整 Compose 文件参数和项目名。 | [旧版](#逐项复测观察) · [回归](../scripts/tests/test_rolling_upgrade.py#L138) · [复审 113](OPTIMIZATION_REVIEW.md#L113) |
| N107 | 日志轮换移位失败后未归档内容可能被覆盖 | 保留暂存文件并优先恢复，遇到序号空位停止外移。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/logging.rs#L611) · [复审 117](OPTIMIZATION_REVIEW.md#L117) |
| N108 | 交易所容器缺少独立 TLS 配置，两台网关都无法启动 | 提供分开的证书和受保护挂载，验证可信 TLS 与认证 RPC。 | [旧版](#逐项复测观察) · [复审 119](OPTIMIZATION_REVIEW.md#L119) |
| N109 | 两套镜像的编译上下文缺少内嵌 NeoFS 模板 | 补齐两个 Dockerfile 的构建输入。 | [前后](../neo-node/src/config/tests/part_2.rs#L190) · [复审 120](OPTIMIZATION_REVIEW.md#L120) |
| N110 | 容器入口向私网和 NeoFS 错加普通 N3 参数 | 独立模式保留本身的启动语义。 | [实测](#开发阶段实测) · [回归](../scripts/tests/test_docker_entrypoint.py#L148) · [复审 121](OPTIMIZATION_REVIEW.md#L121) |
| N111 | 切换主网后仍可能打开测试网数据目录 | 统一网络选择、魔数与存储目录，冲突时提前退出。 | [旧版](#逐项复测观察) · [复审 121](OPTIMIZATION_REVIEW.md#L121) |
| N112 | 构建上下文默认未排除常见的本地管理凭据和测试钱包路径 | 补齐常见路径的排除规则并用临时文件核对。未据此推断真实凭据已入镜像。 | [旧版](#逐项复测观察) · [定位](../.dockerignore) · [复审 252](OPTIMIZATION_REVIEW.md#L252) |
| N113 | 原生包缺少文档所用的客户端、服务模板、恢复工具或重放配置 | 按公开文件清单打包，核对脚本入口、配置、配套说明和完整归档。排除本地令牌、钱包及部署密钥。 | [前后](../scripts/test_release_workflow.py#L115) · [复审 281](OPTIMIZATION_REVIEW.md#L281) |
| N114 | 以稳定版本标签手工补构建时也可能推送 latest | 仅允许稳定版本标签的推送事件更新 latest。 | [旧版](#逐项复测观察) · [前后](../scripts/test_release_workflow.py#L99) |

## 离线校验、差分与验收工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N115 | 从检查点继续时，第一块没有接上已有父区块仍可执行 | 核对创世块、下一高度和父哈希。 | [前后](../tools/neo-validator/src/executor/tests.rs#L17) · [复审 90](OPTIMIZATION_REVIEW.md#L90) |
| N116 | 持久化批处理中途失败时，审计文件已发布成功前缀 | --batch-durable 模式下延后发布，数据库仍可能领先文件，续跑时检查水位。 | [前后](../tools/state-root-diff/mainnet_state_verifier/tests.rs#L373) · [复审 91](OPTIMIZATION_REVIEW.md#L91) |
| N117 | 续跑向没有换行的旧审计尾行直接追加 | 拒绝未换行的旧尾记录，避免拼接损坏。 | [前后](../tools/state-root-diff/mainnet_state_verifier/tests.rs#L79) · [复审 91](OPTIMIZATION_REVIEW.md#L91) |
| N118 | 三方 v3116 套件可能零请求成功退出 | 修正后记录 40 次请求，31 项版本不支持、7 项一致、2 项仅 Go 不同。 | [旧版](#逐项复测观察) · [复审 188](OPTIMIZATION_REVIEW.md#L188) |
| N119 | system-blocks 差分工具把预期费用拒绝归为运行错误 | 将预期拒绝单列，核实 5 项预期拒绝。 | [旧版](#逐项复测观察) · [复审 188](OPTIMIZATION_REVIEW.md#L188) |
| N120 | Go 对照驱动的 exec_block 未指定时间时多加 15 秒 | 统一输入时间并保留显式时间增量。 | [旧版](#逐项复测观察) · [复审 197](OPTIMIZATION_REVIEW.md#L197) |
| N121 | Go 对照驱动的 exec_blocks 同时省略 include_mpt、with_mpt 时返回零根 | 恢复一致的默认根计算。 | [旧版](#逐项复测观察) · [复审 197](OPTIMIZATION_REVIEW.md#L197) |
| N122 | 少数席位已进入提交恢复时，验收仍强制要求换视图 | 夹具覆盖待提交和换视图，实际四席私网观察到换视图。 | [实测](#开发阶段实测) · [回归](../scripts/tests/test_devnet_progress.py#L120) · [复审 248](OPTIMIZATION_REVIEW.md#L248) |
| N123 | Notary 用例在一次本地截止超时后误报准入失败 | 注入本地超时复核重试，未将旧并行执行错误全部归因于此。 | [实测](#开发阶段实测) · [复审 83](OPTIMIZATION_REVIEW.md#L83) |
| N124 | 融合指令测试宣称覆盖 Huyao，实际未进入目标分支 | 显式设置执行块与激活前、当块、后块的条件。 | [前后](../neo-execution/src/application_engine/interop_host.rs#L1833) |

## 补查 · 执行、交易和索引

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N126 | Iara 的系统费超过上限且交易已过期时，账本与入池检查返回不同原因 | 按下一块激活状态先检查系统费上限，四条路径在边界处一致。 | [旧版](#逐项复测观察) · [前后](../neo-system/src/mempool/admission.rs#L510) |
| N127 | 父级回滚后，保留旧值的子视图仍复用底层快照标识 | 回滚时撤销关联，避免把已撤销内容当作已提交状态。 | [旧版](#逐项复测观察) · [前后](../neo-storage/src/persistence/data_cache/cache/tests.rs#L832) |
| N128 | 已持久化的区块头窗口被当成追块积压，阻碍交易池复验 | 区分已落盘的头与真正领先的区块头。 | [前后](../neo-system/src/blockchain/handlers.rs#L179) |
| N129 | 交易池快照的本地标记损坏，关联交易仍以普通记录恢复 | 拒绝关联的错误记录，同时检查交易体是否有多余尾字节。 | [前后](../neo-node/src/startup/mempool_store.rs#L544) |
| N130 | 费用策略值损坏时接口仍可能像缺省配置一样返回正常价格 | 只为缺失项使用默认值，格式不合法时报告读取错误。 | [前后](../neo-rpc-server/src/exchange_api.rs#L2538) |
| N131 | 池内复验遇到本机超时，移除通知仍报交易本身无效 | 按本机容量释放报告 CapacityExceeded，不再报告 NoLongerValid。初验拒绝缓存另见 N015。 | [前后](../neo-system/src/mempool/memory_pool/tests/part_2.rs#L93) |
| N132 | 一次 NEP-11 余额请求翻页时混用前后两次提交的值 | 要求各页属于同一视图，版本变化时提示重试。验证 65 条跨页记录。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/rpc_server_tokens_tracker/tests.rs#L1009) |
| N133 | NEP-17 余额行更新时间超前于索引检查点，对账仍报告余额完整 | 标记批次高度不一致以及受影响账户余额不完整，其他账户分别判断。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/rpc_server_tokens_tracker/tests.rs#L919) |
| N134 | 一个代币行写入被拒绝后，同批其他行仍可能提交 | 废弃故障批次，在干净的快照上重试。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/tokens_tracker/trackers/tracker_base/tests.rs#L103) |
| N135 | 回滚后仍保留尚未刷盘的转账批次和高度 | 同时丢弃未刷盘的数据和对应进度。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/tokens_tracker/runtime.rs#L686) |
| N136 | 串行 ACC 导入中，别的回调拒绝 H2 后，H1 账本仍可配上 H2 的代币索引 | 仅在区块提交成功后发布，覆盖立即和批量刷盘。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L1223) |
| N137 | 串行导入收尾时最后一次索引提交失败，调用方仍收到成功结果 | 要求最终提交成功，保留原有导入错误并退出导入模式。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L1170) |
| N138 | 仅有紧凑收录记录的历史交易在浏览器中因缺区块体报错 | 保留可证实的收录高度，执行结果和时间未知时留空。 | [前后](../neo-node/src/ops/explorer/ledger.rs#L390) |

## 补查 · 角色、选举和服务

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N139 | 尚未当选的候选人即使有已授权账户，也因未在验证人名单而无法待命 | 允许指定候选人待命，实际出块仍要求当选且签名账户匹配。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L127) |
| N140 | Oracle 启动预检放过被禁用的响应提交接口 | 启动前核对所需 RPC 方法。 | [前后](../neo-node/src/startup/config/role/tests.rs#L816) |
| N141 | 显式共识角色可关闭唯一自动启动入口却通过预检 | 拒绝无法启动共识的配置。 | [前后](../neo-node/src/startup/config/role/tests.rs#L286) |
| N142 | 损坏的 Oracle 指定记录被当成未指定任何节点 | 区分记录缺失和读取或解码失败。 | [前后](../neo-oracle/src/host_adapters.rs#L486) |
| N143 | 自动启动的 Oracle 暂时失去指定后进入手工停机状态，重新指定时未自动恢复 | 区分等待授权和操作员明确停机。 | [前后](../neo-oracle/src/service/tests/part_2.rs#L532) |
| N144 | 同一 URL 的请求在未查到对应请求或处理失败后，下一轮重试被占用标记阻塞 | 释放该 URL 的处理权，重试未完成的请求，跳过已成功的请求。 | [前后](../neo-oracle/src/service/tests/part_1.rs#L548) |
| N145 | Oracle 扫描失败时提前清除待处理状态 | 保留待办并退避重试，成功读到空集才清空。 | [前后](../neo-oracle/src/service/tests/part_1.rs#L558) |
| N146 | 服务停止后才返回的签名仍可被当成已完成的 Oracle 响应 | 丢弃旧任务结果，确认不会转发。 | [前后](../neo-oracle/src/service/tests/handover.rs#L173) |
| N147 | 自动启动的 Oracle 名单变化但本机仍在席时，沿用旧名单对应的响应交易 | 按已提交的完整名单重建任务和响应。 | [前后](../neo-oracle/src/service/tests/handover.rs#L24) |
| N148 | 最后一次快速同步提交后若无新块，Oracle 不能自动恢复 | 同步结束后重新核对钱包与授权，钱包已移除时保持停机。 | [前后](../neo-oracle/src/host/sync_tests.rs#L78) |
| N149 | 手工启动的 Oracle 运行中更换协作成员后，无法按新名单就绪 | 运行中按已提交的名单更新。服务 API 或兼容配置下手工停机仍有效。 | [前后](../neo-oracle/src/service/tests/handover.rs#L106) |
| N150 | 状态根投票服务停止后，仍上报当前已同步状态 | 撤销当前观测值，保留历史统计。 | [前后](../neo-node/src/state_validator/tests.rs#L97) |
| N151 | 私网中断后尚在追赶旧高度就误报产生新块 | 恢复首样本只设基线。后续需超过中断前法定高度和至少 f+1 席同链证据所见的高度。 | [前后](../neo-node/src/ops/devnet/monitor.rs#L1080) |
| N152 | 只有一席报告新鲜区块时间也被认定为全网持续出块 | 要求达到门槛的近期观测，避免以单席代替法定人数。 | [前后](../neo-node/src/ops/devnet/monitor.rs#L1226) |
| N153 | 成员端口已占用或与其他监听配置冲突时仍生成 chain 目录，新网络被固定在不可用端口 | 创建新链前先检查成员端口。父目录与锁仍可创建。 | [前后](../neo-node/src/ops/devnet.rs#L298) |

## 补查 · 启动配置与签名身份

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N154 | 只传测试网网络号时，角色可能选用主网默认端口和存储路径 | 用同一网络选择生成协议参数、端口和目录，检查分叉前后。 | [前后](../neo-node/src/startup/config/role/tests.rs#L479) |
| N155 | 自定义私网网络号沿用公共网络的初始委员会或种子节点 | 为私网采用独立默认值，保留显式指定的委员会。 | [前后](../neo-node/src/startup/config/role/tests.rs#L558) |
| N156 | 显式空种子列表仍被当作未配置并填入默认值 | 区分未指定与主动清空。 | [前后](../neo-node/src/startup/config/role/tests.rs#L459) |
| N157 | 缺应用日志、代币索引或转账历史的归档配置也能通过预检 | 检查所需插件、两种代币标准和历史模式。 | [前后](../neo-node/src/startup/config/role/tests.rs#L613) |
| N158 | run 后单独设置 --network-magic 会报未知参数 | 两侧均识别，同值兼容，冲突时报错。 | [前后](../neo-node/src/cli/tests.rs#L1267) |
| N159 | 旧版 [consensus] 配置的 dBFT 启用预览与实际加载结果不同 | 预览复用运行时启用逻辑，兼容旧段和 [dbft] 的优先级。 | [前后](../neo-node/src/startup/config/role/tests.rs#L433) |
| N160 | 账户绑定不支持直接签名的远程提供方时，默认本地提供方令预检误过 | 按选定账户所属的签名提供方核验。 | [前后](../neo-node/src/startup/config/role/tests.rs#L703) |
| N161 | 存在非默认本地签名提供方时，缺钱包配置仍通过预检 | 逐项核对启用的本地提供方所需的钱包。 | [前后](../neo-node/src/startup/config/role/tests.rs#L658) |
| N162 | 候选人尚未达到连接条件时，健康报告已显示就绪待命 | 区分等待轮次、旁观、待命与实际参与签名。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L481) |
| N163 | 未配置固定公钥的角色能保存与原有签名身份不匹配的钱包 | 更换钱包时检查从签名器推导的身份，不匹配时要求明确重新配置。 | [前后](../neo-node/src/admin/actions/wallet_tests.rs#L348) |
| N164 | 磁盘上的角色被移除后，Web 仍可接受其他改动并让身份在重启后发生变化 | 在 Web 保存前按 CLI 与文件的合并结果核对身份，不拦截用户直接编辑文件。 | [前后](../neo-node/src/admin/tests.rs#L141) |

## 补查 · 管理台和部署

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N165 | 系统时钟短暂回拨时，其他会话被错误清除 | 以墙钟饱和差和单调时长判断有效期，任一达到期限即过期。 | [前后](../neo-rpc-server/src/admin/access/tests.rs#L566) |
| N166 | 管理报告在部分地址字段中未隐藏内嵌的认证信息 | 统一处理 Web 可见的服务地址。验证使用合成字段。 | [前后](../neo-node/src/admin/tests.rs#L382) |
| N167 | 管理策略文件可与配置备份或钱包指向同一路径 | 管理台启动预检核对路径冲突，拒绝使用重合路径。 | [前后](../neo-node/src/admin/tests.rs#L432) |
| N168 | 编辑命名共识节点时产生两套互斥配置，导致加载器拒绝改动 | 直接在原配置段更新，用相同加载器复核。 | [前后](../neo-node/src/admin/tests.rs#L604) |
| N169 | 审计关闭时仍能将要求审计的诊断配置写入磁盘 | 写入前校验有效审计状态，失败保留原配置和备份。 | [前后](../neo-node/src/admin/tests.rs#L817) |
| N170 | 诊断预检放过证据队列容量为零或审计路径为空白的配置 | 用实际工作线程参数提前校验，失败不创建审计文件。 | [前后](../neo-node/src/admin/tests.rs#L842) |
| N171 | 编辑状态服务上限时，忽略角色隐式启用的服务而接受零上限 | 按生效网络、服务和存储设置验证，零拒绝、一允许。 | [前后](../neo-node/src/admin/tests.rs#L192) |
| N172 | 空签名服务可以覆盖尚可使用的旧配置 | 保存前拒绝空配置，不写入备份和配置文件。 | [前后](../neo-node/src/admin/tests.rs#L277) |
| N173 | 浮点配置接受了超出浏览器安全整数范围的值 | 限制整数绝对值不超过 2⁵³ − 1，保留浮点类型和注释。 | [前后](../neo-rpc-server/src/admin/config_api/tests.rs#L57) |
| N174 | 编辑已有 P2P 或 RPC 字段别名时配置解析失败 | 复用原有键名，仅替换目标值。 | [前后](../neo-node/src/admin/tests.rs#L577) |
| N175 | 主机既有采样间隔超出编辑范围时，移除模型也被输入框校验阻止 | 只在编辑间隔时应用限制，移除模型保留原值。 | [前后](../scripts/test_admin_refresh.mjs#L215) |
| N176 | 升级安装可把目录当作待替换程序 | 目录目标在替换前被拒绝。 | [前后](../neo-node/src/ops/upgrade.rs#L1520) |
| N177 | 升级预写状态文件失败后，实际程序已经被替换 | 升级或回退预写状态失败时保留原程序以便重试。测试以目录占位模拟失败。 | [前后](../neo-node/src/ops/upgrade.rs#L1487) |
| N178 | 新版 MCP SDK 无法读取缺少缓存范围和有效期的工具目录 | 声明私有且有效期为零，两版 SDK 的 HTTP 和 stdio 均通过。 | [实测](#开发阶段实测) · [复审 271](OPTIMIZATION_REVIEW.md#L271) |

## 补查 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N179 | 离线比对读取重复 JSON 字段时，只按最后一个值作判断 | 解析时拒绝重复字段，包括转义后同名的键。 | [前后](../scripts/tests/test_compare_offline_runs.py#L201) |
| N180 | 所核对的最后一条参考行超过 64 KiB 时，旧读取可能截掉同一行的后缀 | 要求所读参考行只包含一条完整记录，合法无末尾换行仍可用。 | [前后](../scripts/tests/test_compare_offline_runs.py#L216) |
| N181 | 离线校验将合法的 v0 到 v1 区块头升级判错 | 接受正向切换，拒绝回退。 | [前后](../scripts/tests/test_compare_offline_runs.py#L284) |
| N182 | 区块包校验未分别限制两个见证脚本的长度 | 按脚本分别检查 1,024 字节上限。 | [前后](../scripts/tests/test_compare_offline_runs.py#L300) |
| N183 | 区块包校验接受超出 16 位范围的交易数量 | 覆盖 65,535 与 65,536 的边界。 | [前后](../scripts/tests/test_compare_offline_runs.py#L309) |
| N184 | 独立运行分叉矩阵漏跑原分叉，并合并 gas_limit 不同的输入 | 按完整输入去重，同一夹具从 9 次补齐至预期的 20 次请求。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_parity_runners.py#L18) |
| N185 | 交叉验证只检查结果非空，未比对相应的存储值 | 核对单键及范围首尾的 Base64 值，包括合法空字符串。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_parity_runners.py#L267) |

## 后续复核 · 发行包

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N186 | 发布汇总接受错配或含多份记录的校验文件，自动升级器随后拒绝该包 | 核对唯一记录、平台文件名和实际 SHA-256，兼容 Git Bash 的星号标记。Windows、Linux 各 8 项离线发布测试通过。 | [前后](../scripts/test_release_workflow.py#L287) |

## 后续复核 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N187 | 三方校验工具将 neo-go 固定到某台 Windows 主机的 D 盘，Linux 无法解析依赖 | 移除绝对路径替换，沿用 v0.125.0 并记录模块和清单摘要。Windows 与 Linux 分别以只读模块模式验证。 | [旧版](#逐项复测观察) · [前后](../tools/parity-oracle/test_go_module.py#L17) |

## 补充隔离测试 · 健康检查与签名配置

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N188 | 索引已追平，但在等待对等连接信息时交易所仍暂时返回未就绪 | 先发布同一高度的索引和角色样本，过期或落后的观察仍返回 503。原用例在 Exchange 分支收到 503，修复后 Exchange、Archive 均通过。 | [前后](../neo-node/src/startup/health_metrics.rs#L840) |
| N189 | 签名日志位置填入目录仍通过配置校验，管理台可保存无效路径 | 验证日志文件及已有父路径。配置无效时保留原配置和备份，允许将来才创建的正常日志文件。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/admin/actions/wallet_tests.rs#L212) |
| N190 | 签名日志有效时，已有目录占据配套水位文件路径仍通过预检 | 同时检查防重复签名水位文件路径，预检不创建文件。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/keystore/signing_provider/tests.rs#L76) |
| N191 | 以 .lock 作为签名日志扩展名时，日志和自身的锁文件可指向同一位置 | 预检及打开存储时都拒绝同路径，允许锁与日志不同的正常配置。测试仅操作临时文件。 | [旧版](#逐项复测观察) · [前后](../neo-keystore/src/signing/durable_store.rs#L468) |

## 普通账户复测 · 主网校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N192 | 指定报告文件后仍创建缺省目录，导致报告丢失 | 优先使用 --report，只创建实际输出文件所需的目录。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L193) |
| N193 | 把报告写到同一文件会覆盖已有的校验断点 | 启动前拒绝相同路径、已存在的硬链接或解析后同址的路径，保留原断点。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L376) |
| N194 | 无效范围或参数被执行，负高度也会列进连续验证结论 | 限制高度为非负 32 位整数并检查顺序、并发数、重试次数、超时和进度间隔。配置错误退出码为 2。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L220) |
| N195 | 显式空参考列表会意外切回默认公网节点 | 仅省略 --reference 时沿用默认值，显式空列表在发请求前拒绝。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L232) |
| N196 | 同一 RPC 服务可用等价的本地地址给自身出具比对通过结果 | 拒绝相同端点和已知回环别名自比，统一处理缺省端口和根路径。未推断不同域名背后是否为同一节点。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L239) |
| N197 | 校验器丢失路径参数和查询串，两个不同 RPC 路由落到同一地址 | 发送完整路径和查询串，报告和断点地址以摘要区分不同查询。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L548) |
| N198 | 有重复字段或记录数矛盾的断点仍会跳过未核实高度 | 拒绝整个矛盾断点并重新获取，兼容旧版未提供 count 的合法记录。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L354) |
| N199 | 冲突或不属于当前请求的状态根回复可被采纳为有效结果 | 检查 JSON-RPC 版本、请求编号、结果与错误互斥、重复字段及根值别名。坏回复不能进入断点。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L397) |
| N200 | 校验器负对照取值与参考恰好相同时误报成功 | 参考等于预设标记时改用另一固定值，确保测试专用 --force-mismatch-at 如期失败。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L390) |
| N201 | 主网采样入口漏传步长，按逐块校验执行 | verify 和 all 默认每 100 个高度抽一次，允许设置更大步长，并发 1–40。启动导入前验证采样参数。直接调用 Python 的默认步长仍为 1。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_verify_wrapper.py#L78) |

## 主网验证集成 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N202 | 主网校验脚本默认引用的节点配置未随仓库提供 | 补入独立 MDBX、回环 RPC 和状态服务配置，固定插件开关。用真实节点重放至 H200 并核对 201 个根。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L24) |
| N203 | 指定数据目录只改变了导入标记位置，实际节点可能仍使用另一座库 | 导入和启动共用实际存储路径，显式 DATA_DIR 优先。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L100) |
| N204 | 参考文件完整，下载器给出的正式通过消息却被拒绝 | 识别实际下载器的完整通过行，拒绝相似前缀和冲突标记。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_gate_report.py#L81) |
| N205 | 逐块校验入口调用普通导入器，无法提供期望的逐高度验证证据 | 调用主网校验程序并开启规范执行，从创世开始比对，检查本次运行的总结、范围、引用文件和审计流。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L106) |
| N206 | 单独校验失败会清除普通导入的完成标记 | 独立创建校验工作目录、日志和标记，失败不改变普通账本的标记。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L125) |
| N207 | RPC 结果直接把区块数量当作最新高度，多报一块 | 按区块数减一换算，并核对数量类型与范围。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L164) |
| N208 | 切换到按需生成采样高度后，打印默认首条进度时校验中断 | 进度统计只使用已知总数及累计完成数，覆盖第 500 次和续跑。此项在本轮优化期间引入。 | [前后](../scripts/tests/test_mainnet_full_verify.py#L437) |
| N209 | 自动生成的同秒报告会互相覆盖，可能丢掉失败证据 | 未指定报告路径时创建独立文件，同秒运行保留各自结果。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L459) |
| N210 | 主网校验入口将 RPC 查询参数原样写到日志 | 移除端点明文，保留区间和采样参数。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_verify_wrapper.py#L154) |

## 归档导入上限

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N211 | 无效的停止高度会退化为无上限导入 | 命令入口、升级预检与脚本均拒绝空值、非数字及超出 32 位无符号范围的值。保留高度 0 和已达到上限的无操作路径。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L143) |

## 导入进度 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N212 | 限高后进度不可见，完整续跑后仍留下旧的部分标记 | 显示实际完成的部分高度，完整导入成功后移除过期的部分标记。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_campaign_wrapper.py#L152) |

## 交易所与升级联调

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N213 | 交易所事件回调含重复确认字段时，可能将含义不明的批次标成完成 | 拒绝重复 JSON 字段，保留待处理批次，支持正常重试。 | [前后](../scripts/test_agent_outbox.py#L266) |
| N214 | 交易所滚动升级可能接受 RPC 已关闭或角色不兼容的健康响应 | 核查返回的 RPC 状态、角色和类型，保留兼容的旧版响应。无法确认时不重启下一台网关。 | [前后](../scripts/tests/test_rolling_upgrade.py#L202) |

## 归档中断与恢复

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N215 | 归档缺少下一块且第一条超过上限时，批量路径接受缺口，逐块路径越界读取 | 未达到上限时先检查非空归档的声明起点，发现缺口在读取任何区块前停止。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L108) |
| N216 | 恢复索引无效时遗留快速同步标志和应用日志会话 | 先验证索引并定位，再切换运行状态。错误不改变账本和日志，同一节点可在更正索引后重试。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/sync/import_acc/tests/part_1.rs#L137) |

## 主网证据与断点 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N217 | 范围外记录数与失败原因相互矛盾时，参考文件仍可通过检查 | 要求所有计数完整，允许较长文件时只接受一条与计数相同的额外高度说明，校验前绑定范围与文件。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_gate_report.py#L129) |
| N218 | 旧式导入报告失败时，参考字段仍将请求区间标成已验证 | 只有完整成功才填入已验证区间，部分、分歧和中止均保持为空。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_gate_report.py#L147) |
| N219 | 更换区块包或配置后，旧标记仍会令新导入被跳过 | 标记绑定归档、实际库、配置和节点程序。替换或移走数据库需要再次核实，失败不能保留当前成功标记。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_import_wrapper.py#L76) |
| N220 | ZIP 内的区块包与已解压文件不符仍继续导入 | 复用前核对现有文件与归档内容，不一致时保留现有文件并停止。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_import_wrapper.py#L102) |
| N221 | ZIP 替换成相同大小的不同内容，旧缓存仍能跳过校验和检查 | 缓存与文件身份及修改时间绑定，文件改变后重新校验，用临时文件原子发布标记。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_import_wrapper.py#L113) |
| N222 | 本次导入没有输出高度，脚本仍可沿用历史日志中的高度宣布成功 | 只读本次子进程输出，并核对高度和数据库持久化结果。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_import_wrapper.py#L124) |
| N223 | 两个校验进程并发写同一断点，均成功退出却丢失部分已完成高度 | 从加载到最终写盘持有进程锁。争用时退出，不改文件，持锁进程关闭后可重试。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L323) |
| N224 | 遇到读取错误时，已有断点可能被当作空文件覆盖 | 区分文件不存在、无效内容和读取故障，无法读取时停止并保留原文件。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L304) |
| N225 | 等价的端点拼写会让旧断点无法复用 | 统一端口、主机与根路径写法，兼容旧查询标识。不同主机、路由或查询不共享断点。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_full_verify.py#L261) |

## 私网管理与 Agent

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N226 | 网络总体仍新鲜时，过期的共识票数和处理建议仍留在私网详情 | 管理进程、Web 和 Agent 分别累计采集、持有及本地等待时间。超过 5000 毫秒隐藏失效轮次，保留成员健康信息，不改变停机条件。 | [前后](../scripts/test_admin_refresh.mjs#L1135) |

## 校验终点 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N227 | 校验终点不是抽样高度时，组合命令能在本地节点仍落后时通过 | 组合命令采样前单独确认 RPC 高度已达到请求终点，采样保持原定步长。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_mainnet_verify_wrapper.py#L103) |

## 参考状态根预下载 · 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N228 | 显式 HTTPS 端点降为 HTTP 并丢失 RPC 路由 | 保留协议、路径、查询串和端口。支持方括号 IPv6。只有裸主机默认使用 10332。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L61) |
| N229 | 预下载器接受请求编号不符、冲突或类型错误的根回复 | 检查响应版本、编号、结果与错误互斥、重复字段与根值类型，冲突别名拒绝入库。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L102) |
| N230 | 预下载器把其他高度返回的根登记在当前高度下 | 校验 getstateroot 结果中的整数 index 与所请求的高度相同。无效结果进入重试流程。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L110) |
| N231 | 参考文件的通过判定和断点恢复认可 Rust 无法读取的记录 | 共用严格记录检查，约束整数高度、唯一字段、根值、UTF-8 和每行字节数。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L169) |
| N232 | 参考文件已有重复或范围外高度时仍继续追加 | 扫描发现重复、越界或损坏就终止写入，不调用下载线程。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L198) |
| N233 | 断点最后一条没有换行符时与新下载的第一条粘连 | 仅在需要追加时补齐行边界，保留原始字节。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L208) |
| N234 | 无效范围、并发或端点被当作正常预下载任务 | 在读取输出或调用节点前检查范围、工作线程数、时间参数和端点，参数错误返回 2。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L135) |
| N235 | 预下载失败日志和根文件同址时破坏输出语义 | 在写入前识别同一路径及已有的硬链接别名，拒绝混写。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L157) |
| N236 | 预下载落盘或线程失败后仍可能报告完整 | 校验写入字节数，汇总工作线程异常并确认批次及关闭时的同步结果。 | [旧版](#逐项复测观察) · [前后](../scripts/tests/test_download_reference_roots.py#L242) |

## 委员会审批和交接

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N237 | 浏览器拒绝写剪贴板时，签名人无法取出上下文或签后交易 | 可展开只读 JSON 或 Base64 并全选。收起清空文本框，关闭清除结果。验证手动和 Neo3Scan 这两种来源的部分签名和完整交易。 | [前后](../scripts/test_admin_refresh.mjs#L2147) |
| N238 | 治理解读期间节点状态失效，窗口一直显示分析中或点击无反应 | 同一会话的当前窗口提示刷新，清空分析验证码并停用提交。关闭、注销和交易离池保留各自处理。 | [前后](../scripts/test_admin_refresh.mjs#L1667) |

## NeoFS 服务配置

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N239 | 未提供原生配置路径时，服务计划仍可通过 | 计划和安装复用启动时的路径选择规则，支持 TOML 和显式覆盖。--show-role 可独立预览。 | [前后](../neo-node/src/ops/service/tests.rs#L502) |
| N240 | 只读的 NeoFS Agent 误配控制令牌后仍可注册服务 | 注册前拒绝控制令牌，保留独立只读 Agent。无需以安装者身份调用外部程序。 | [前后](../neo-node/src/ops/service/tests.rs#L531) |
| N241 | NeoFS 服务计划忽略已启用的错误 Web 监听地址 | 共用实际启动的监听地址和端口解析。未启用 --web 时不会创建监听。 | [前后](../neo-node/src/ops/service/tests.rs#L557) |
| N242 | NeoFS 服务计划接受 Web 和 Agent 的重叠监听地址 | 同时打开两个入口时检查地址和端口冲突。不同回环地址族沿用原本规则。 | [前后](../neo-node/src/ops/service/tests.rs#L576) |

## 服务计划和启动参数

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N243 | 测试网注册前遗漏浏览器与成员监听端口冲突 | 用实际端口表检查 1、4、7 节点及自选目录中的已有网络。单设端口不启用服务。 | [前后](../neo-node/src/ops/service/tests.rs#L430) |
| N244 | 改变已有私网的成员数、基础端口或出块间隔，服务计划仍可通过 | 从工作目录解析公开网络清单，沿用启动时的链参数检查，不写入锁或钱包。独立命令行复测覆盖三项参数。 | [前后](../neo-node/src/ops/service/tests.rs#L458) |
| N245 | N3 的服务计划未用最终生效的监听参数检查冲突 | 注册前合并配置文件、角色和命令行参数，核对健康检查、RPC、Web 和浏览器等入口。允许命令行将原端口移开。 | [前后](../neo-node/src/ops/service/tests.rs#L363) |
| N246 | 交易所服务选用互斥的 RPC 策略仍能登记 | 执行与实际启动相同的策略合并检查，拒绝互斥配置并保留正常角色默认值。 | [前后](../neo-node/src/ops/service/tests.rs#L391) |
| N247 | 普通 N3 服务接受仅适用于 NeoFS 存储节点的配置节 | 解析角色后统一检查原生存储设置，避免注册成功后在节点启动时退出。 | [前后](../neo-node/src/ops/service/tests.rs#L407) |
| N266 | 服务预览可能接受缺少固定令牌、HTTPS 来源的 Web 代理，或接受当前角色及 RPC 模式不支持的手动签名，实际启动失败 | 计划与启动共用代理、来源、签名身份和 RPC 模式校验，按实际角色和配置判断。预览不读取令牌或钱包，未开启 Web 时忽略代理设置。 | [前后](../neo-node/src/ops/service/tests.rs#L352) |

## RPC 诊断回执

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N248 | Windows 上丢弃未渲染的深层调用快照时线程栈溢出 | 改用迭代释放，完整及已标记截断的 16,384 层快照均在默认线程栈测试。复现限所列构建和测试，未证实在线上节点发生。 | [前后](../neo-rpc-server/src/diagnostic/tests.rs#L34) |
| N249 | 64 层诊断调用生成的 JSON 无法由默认 serde_json 客户端读回 | JSON 两个视图最多展示 24 层，给嵌套 VM 参数与外层回执留出空间。根和被截断处显式标记，保留同级分支和内部快照。 | [旧版](#逐项复测观察) · [前后](../neo-rpc-server/src/diagnostic/tests.rs#L78) |

## 私网监控

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N250 | 快速出块时私网健康采样跨过落盘，管理进程可能持续看不到已恢复的出块 | 仅受管成员在落盘后合并唤醒，并从当前账本重新采样。覆盖等待时和采样期间的新区块，保留原有签名门槛、进度和停机检查。 | [前后](../neo-node/src/startup/health_metrics.rs#L732) |
| N255 | 成员在选举采样之后开始签名，同一高度的探针还返回 503 | 仅在受管成员的选举高度和健康高度一致且样本新鲜时，结合实时轮次判定就绪。保持原采样时间和门槛。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L187) |
| N256 | 同一高度下签名任务已停，私网成员探针仍把该席报为可验证 | 读取实时签名任务和同一轮投票，已停止时撤销签名高度与就绪。查询不改写缓存的选举样本。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L192) |

## 管理台

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N251 | 未绑定固定公钥的共识节点已经参与 H+1，集成页仍显示等待下一轮 | 按有效采样显示共识任务正在签名的高度，不推断个人席位。候选人、明确落选、停签、过期或高度不齐仍隐藏。 | [前后](../scripts/test_admin_refresh.mjs#L775) |

## 服务监督

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N252 | 升级排空期间主动停机，父进程把内部换代退出码 75 当作服务失败返回 | 停止请求优先于本次换代。将内部 75 归为正常退出，保留其他错误。实测手工计划仅增加已校验子进程的确认字段。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/supervisor.rs#L747) |
| N253 | 监督器收到停止请求后，子进程被强制结束仍返回成功 | 区分正常转发信号与异常终止。Linux 下 SIGKILL 映射为 137，保留非零退出码。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/supervisor.rs#L758) |
| N254 | 升级回滚后服务已就绪，systemd 最后收到的状态仍是正在升级 | 监督器在同一条就绪通知中更新运行状态。用本地通知套接字和回滚子进程验证。 | [前后](../neo-node/src/ops/supervisor/notify.rs#L153) |

## 校验工具

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N257 | Go 对照程序把跳过高度 0 头部校验当作成功，造成三方误报 | 明确报告未执行的校验。三方解码和哈希、C# 与 Rust 校验结果仍须一致。冲突时对照失败。 | [旧版](#逐项复测观察) · [前后](../tools/parity-oracle/go-oracle/verify_ops_test.go#L11) |
| N262 | 服务验收探测在客户端端口恰好等于已释放的目标端口时，把 TCP 自连接当成节点正在监听 | 核对连接的本地端点。Windows、Linux 各用实际套接字复现，保留能识别真实监听的对照。最初偶发失败没有记录本地端口，未归因。 | [前后](../scripts/tests/test_listener_probe.py#L34) |

## 升级与恢复

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N258 | 低空间换代后，监督器回滚时还要另写一份旧程序，可能无法重启 | 替换前在安装卷准备可恢复文件。允许时复用受监督的旧文件，另存独立长期备份。恢复时校验原记录和备份。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade/automatic/tests.rs#L220) |
| N259 | 程序或状态写入失败后留下未被引用的整份备份，重试会继续占用空间 | 先准备状态和候选文件。若替换被撤销，只在核对旧程序完好后处理这次未使用的备份。 | [旧版](#逐项复测观察) · [前后](../neo-node/src/ops/upgrade/automatic/tests.rs#L195) |
| N260 | 候选程序退出 78 且自动回滚失败，监督器仍记录正常退出 | 明确报告配置错误和人工复核入口，保留 78。用独立程序在停服状态下恢复并核验旧文件。 | [旧版](#逐项复测观察) · [定位](../scripts/test_autoupgrade.py#L312) |

## 管理台与回滚

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N261 | 成功回滚后文件仍在，Web 却把没有其他版本的候选显示为回滚文件不可用 | 区分找到其他摘要的候选、未找到候选、未确认。中英文均提示检查文件和空间。 | [前后](../scripts/test_admin_refresh.mjs#L622) |

## 共识与监控

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N264 | 同一高度启停签名，普通共识及候选节点的就绪探针与成员指标仍按缓存报告 | 同一高度的新鲜样本在锁外核对实时签名状态。探针与指标共用判断，保留选举采样、索引门槛和公开端点的字段限制。 | [前后](../neo-node/src/startup/services/startup_validation_tests.rs#L197) |
| N265 | 独立运行的候选或共识节点重启后仅恢复一个回环锚点，无法靠其余已配置端口重新达到初始签名门槛 | 补连明确配置的回环端口，保留邻居地址过滤、退避和原共识门槛。Web 与 Agent 根据同一高度的实际采样解释等待原因。 | [旧版](#逐项复测观察) · [前后](../neo-p2p/src/p2p/local_node/actor/tests.rs#L21) |

## 校验工具：系统验收

| 编号 | 故障现象 | 修复与验证范围 | 证据 |
| --- | --- | --- | --- |
| N268 | 系统联测没有沿用 Agent 的显式配置参数，健康端口占用用例在启动节点前就异常退出 | 共用带配置文件的参数构造入口。默认节点和占用端口的 MDBX 实例各选一份配置，连续调用保留原始命令行。 | [前后](../scripts/tests/test_listener_probe.py#L16) |
| N269 | 在文档支持的 Python 3.8 中，旧版无角色共识验收和原生包校验调用尚不可用的 removeprefix，测试提前退出 | 从同一份模板生成两种共识配置，精确识别两种校验文件名。两个入口均以 Python 3.8.20 实测。 | [前后](../scripts/test_release_workflow.py#L115) |
| N270 | 指定 --prepared 后，Rust 仍可能使用构建目录里的旧节点，Python 则使用交付目录里的节点 | 运行前检查两份程序，统一传递所选节点的绝对路径。保留直接使用 Cargo 时的默认入口。 | [前后](../scripts/tests/test_role_entrypoints.py#L20) |
| N271 | 独立运行 SDK 和升级验收时，开启 Python 优化会跳过断言，未核对结果仍可能打印通过 | 缺少断言时两个入口提前退出。回归覆盖优化模式和缺失程序，私网工作流也运行进度、监听及入口回归。 | [前后](../scripts/tests/test_role_entrypoints.py#L69) |

## 不计入缺陷的原编号

| 编号 | 项目 | 不计数的原因 | 证据 |
| --- | --- | --- | --- |
| N008 | MDBX 同一只读事务内直接读取状态及证明 | 原 RPC 已有快照回退路径。新接口优化读取并验证旧视图隔离，不计故障。 | [前后](../neo-storage/src/persistence/providers/mdbx/tests.rs#L1730) · [复审 28](OPTIMIZATION_REVIEW.md#L28) |
| N014 | 补充可选的 experimental_validaterawtransaction 方法 | 基线已有 REST 预检和策略名。新增 JSON-RPC 注册，必须显式启用实验接口。 | [复审 51](OPTIMIZATION_REVIEW.md#L51) |
| N038 | 快照补种来源和覆盖信息 | 额外给出已验证行数和提示数。零提示时空余额仍可能被标记为当前索引读取完整，不能证明历史完整。 | [前后](../neo-rpc-server/src/rpc_server_tokens_tracker/tests.rs#L720) · [复审 45](OPTIMIZATION_REVIEW.md#L45) |
| N071 | 新增网关角色告警 | 网关仍可抓取但角色缺失或持续未就绪时，按网关告警。已与抓取失败分开测试。 | [定位](../deployment/exchange/monitoring/alerts.test.yml#L43) · [复审 118](OPTIMIZATION_REVIEW.md#L118) |
| N080 | 足签委员会交易的只读复核 | 支持已达到门槛的二进制、JSON 和签名上下文，拒绝再追加签名。按扩展输入能力单列。 | [前后](../neo-rpc-server/src/rpc_server_wallet/context_signing/council/packet/complete_tests.rs#L88) |
| N125 | 归档测试按实际打包输入快照进行校验 | 防止后续工作树变动污染比较。未找到旧判断的独立失败记录，按测试加固单列。 | [定位](../scripts/test_release_workflow.py#L160) |

## 开发阶段实测

旧快照是本轮尚未发布的开发版本。N020 在 `receipt-ui-lin1` 复现暂扣后仍残留旧状态。N031、N032、N083、N084 在 `quarantine-read-green1` 复现，N033 在 `matrix20` 复现，N085 在 `matrix22` 复现。快照名是当时的测试批次标识，不能用来推断其他测试的结果。原始测试状态只记录实际触发的结果。例如 N020 在暂扣分支已停止，当前版本也验证了释放分支。

下列记录补充同名测试以外的联调前后对照，不重复计数。日志名以 `@` 开头表示 Linux 记录，`@runs/` 表示本轮 Linux 测试根目录。

| 编号 | 观察结果 | 失败记录 | 修复记录 |
| --- | --- | --- | --- |
| **N046** | 开发快照 linux-nf-boot1 中，交易所和归档角色重开 MDBX 后缺 1 或 3 块日志，重导跳过缺口，H2→H3 或 H4→H5 后误报就绪。linux-roles4 与当前代码都阻止追加，两个无缺口对照正常。 | `@runs/functional-baseline/n046/linux-nf-boot1-1` | `@runs/functional-baseline/n046/linux-roles4-1`、`@runs/functional-baseline/n046/current-1` |
| **N067** | 旧式共识已从高度 1 出块到 12，采样仍显示等待轮次。修复后在 Web 与 Agent 核对下一签名高度。 | `actor-legacy-red1` | `archive-process-win1`、`@archive-process-lin1` |
| **N078** | 相同的钱包在只供 RPC 使用时，管理台未报告已加载的钱包。修复后还核对了未被任何服务加载的对照。 | `rpc-console-red2` | `archive-process-win1`、`@archive-process-lin1` |
| **N092** | 指标端口占用时，开发版 E 的 Web 和只读 Agent 与正常监听时同报 configured。当前版本分别报告 unavailable 和 started，释放端口后读取到真实指标。 | `metricschecks/metrics-before` | `metricschecks/metrics-current` |
| **N093** | 只做配置预检。agent1 接受自动升级与本地 NCSP 或带查询串的 NCSP 地址组合，两种组合在当前 Windows 归档程序都被拒绝。普通升级预检通过。 | `phase-ncsp-agent1` | `phase-ncsp-current` |
| **N110** | 使用 matrix6 阶段的镜像配置和入口记录传给程序的参数。devnet 和 --role neofs 被额外加入 N3 参数。正式基线无对应独立模式。 | `functional-baseline/stage-shell-matrix6` | `functional-baseline/stage-shell-current` |
| **N122** | 四席停两席的合成快照中，两席均有 2/3 提交且没有换视图请求。matrix8 验收逻辑在模拟 120.4 秒后超时，当前 6.3 秒识别出等待提交恢复。单帧或仅有一个观察者仍超时。 | `progresschecks/matrix8` | `progresschecks/current` |
| **N123** | 各注入一次非标准见证本机超时。池与 RPC 旧回归失败，增加副作用检查和有限重试后通过。只确认了注入场景。 | `@runs/notary-pool-red1`、`@runs/notary-inject-red1` | `@runs/notary-pool-green1`、`@runs/notary-inject-green2` |
| **N178** | MCP SDK 2.4.1 在 stdio 和 HTTP 读取工具列表均报告缺少两项缓存字段。修复后两种传输和两版 SDK 验证通过。 | `agent-sdk-real1` | `agent-sdk-check11` |

## 逐项复测观察

下表中各项在审计起点复现，在本地修复版本通过。短横线表示没有相同场景的有效对照。表中的金额和高度来自局部测试。

| 缺陷 | v1.2.0 | 282163d84 | 审计起点的观察 |
| --- | --- | --- | --- |
| **N001** | 复现 | — | 点读是 4 行，正向扫描只得到 3 行。其中一项的值为 20，点读为 22。 |
| **N002** | 复现 | — | 删除后写回 7，随后点读仍为空。 |
| **N003** | 复现 | — | 两个不同的键请求最多两行。旧版有序集合中有两项，限量扫描只返回一项。 |
| **N004** | 复现 | — | 两档热缓存与四种读取方式组合，八种组合都留下过时值。 |
| **N005** | 复现 | — | 切回旧快照后仍返回新价格 54,321 和系数 60，预期为 12,345 和 30。另一组核对合约和账户状态。 |
| **N006** | 复现 | — | Huyao 和 Iara 的高度序列包含前一块、当块、后一块及回读。旧版在显式查询高度 2 时已有差异。 |
| **N007** | 复现 | — | 内存与 MDBX 中的保留镜像均可读到 2，却复用了只包含 1 的冻结视图标记。 |
| **N009** | 复现 | — | 合成激活高度是 2，策略记录为 100。高度 2 的写入正确。高度 3 在四种执行组合下，账本均为三个 NONE，回执为 HALT、FAULT、HALT。 |
| **N012** | — | 复现 | 付款人的一笔费用已由交易池预留，另一笔仍被预检为 Succeed，正确结果为 InsufficientFunds。 |
| **N013** | — | 复现 | 系统费预算为 1,000,000 个最小单位时，模拟返回 HALT，按交易费用执行应为 FAULT。 |
| **N018** | — | 复现 | 交易有效期和查询高度均为 1，仍报告可重播。 |
| **N019** | — | 复现 | 三笔有效提现每批拿两笔，连续两次只覆盖两笔。 |
| **N021** | — | 复现 | 两个缺日志的收录记录分别含 FAULT 和 HALT。查询均给出空终态。 |
| **N022** | — | 复现 | 空资产数组返回了一条转入记录，同时未拒绝无效筛选。 |
| **N023** | — | 复现 | 从真实的两块内存状态恢复，只给高度 2 保存测试见证。单块与范围查询都把高度 1 也报为已验证。此测试不验证见证签名本身。 |
| **N024** | — | 复现 | 返回栈占用日志空间后，两条转账通知均未保留下来。 |
| **N025** | — | 复现 | 合成转账通知不完整时，查询依然生成收款结果。 |
| **N026** | — | 复现 | 合成账本 FAULT 与日志 HALT 冲突时，交易被报告为 HALT，单块与范围扫描各自返回同一笔 12,345 个最小单位的入账。 |
| **N027** | — | 复现 | 一份日志含多条执行时，同一笔被同时算作转入一次和 FAULT 一次。 |
| **N028** | — | 复现 | 本应只有一次确认。收录高度错位后显示两次确认。 |
| **N029** | — | 复现 | 目标哈希下换成另一笔交易体，查询仍报告 confirmed。 |
| **N030** | — | 复现 | 区块成员核对未通过，原有的本地重播跟踪已经被移除。 |
| **N034** | — | 复现 | 高度 13 仅一个标准提交成功，旧版把共同进度提前更新到 13。 |
| **N035** | — | 复现 | 中间高度 2 漏写后，进度从 1 跳到了 3。 |
| **N036** | — | 复现 | 同为创世高度但区块哈希不一致，仍报告 height_consistent 为真。 |
| **N037** | — | 复现 | 测试只在合成代币元数据的第一次存储读取上增加一次延迟。原实例重试余额仍为空，新实例能读到 12,345。 |
| **N040** | — | — | 区块高度 4 时原生 GAS 余额为 42。连续跟踪对照返回 42，禁用后恢复的索引只返回 9，且无缺口提示。 |
| **N041** | — | — | 同一高度和原生余额，连续跟踪返回 42。从高度 3 才启用，旧索引到高度 4 时漏掉余额且未提示数据不完整。 |
| **N042** | — | — | 同一高度和原生余额，第一次跟踪部分提交后重开，余额行缺失且未报告缺口。连续跟踪的对照返回 42。 |
| **N043** | — | 复现 | 余额刷新失败后仍给出旧金额 42，缺少账户不完整提示。字段在旧版缺失。 |
| **N044** | 复现 | — | 导入高度 8 后在线记录高度 9。关闭重开后两块日志都能读取，索引水位却退回 8。 |
| **N045** | 复现 | — | 高度 8 成功，9 写入失败，10 成功。重开仍缺 9，旧版却把连续水位记到 10。 |
| **N049** | 复现 | — | 三个 MDBX 库在高度 7 正常备份。换成空主库后仍通过高度 0 的备份校验，原日志游标从 7 降至 0，高度 7 的日志仍在，代币行没变。 |
| **N050** | 复现 | — | 逆序收到四个块再批量入链后，已验证缓存还保留四项，预期仅保留链尖的一项。 |
| **N051** | — | — | 高度 60 首次导入仍可确认高度 10 的交易。二次导出再导入后，无法确认同一笔交易。 |
| **N052** | — | — | 从高度 30 重新导入截止高度 15 的包，仍能查到原先尾部交易的日志。 |
| **N053** | — | — | 版本 1 的区块头省略脚本时，最后携带脚本的高度被记成 3，预期为 2。 |
| **N054** | — | — | 先有版本 1 的区块头，后继版本退到 0 仍获接受。 |
| **N055** | — | — | 链尖为 4,294,967,295，窗口长度为 1，起点提前了一块。 |
| **N056** | — | — | 合成 Huyao 高度为 2，导入时误接受高度 1 的 VM 状态 1。 |
| **N058** | 复现 | — | 内存后端且未请求快速同步，启动模式判定却因缺少持久化后端报错。 |
| **N059** | 复现 | — | 新 MDBX 目录手动选择 NeoFS 后，两种下载模式同时开启。 |
| **N061** | 复现 | — | 七席模拟中同一席重试换视图。落后席接收恢复包后仍在视图 0，预期为 1。 |
| **N064** | 复现 | — | 候选预言机刚获指定，真实提交回调即将重新绑定钱包时，写锁不可用。通过同线程非阻塞检查确认。修复版本能进入运行状态并正常停止。 |
| **N066** | 复现 | — | 当前高度 10，签名高度为 10、12、字符串 11 或 null 时，诊断都读到了第 2 视图的 4/7 进度。数值 11 和旧格式缺字段为正常对照。 |
| **N081** | 复现 | — | 落后阈值为一块，缓冲两块区块头时内存 HTTP 路由返回 200，修复后为 503。 |
| **N082** | — | — | 创世块时间为 1468595301000。切到高度 1 而新时间未知，旧接口继续返回创世时间。 |
| **N088** | — | 复现 | 历史状态字节是 3，旧版查询采用应用日志并报告 HALT。 |
| **N089** | 复现 | — | 四组 0/1 组合下，旧版 WebSocket 和私有地址通知选项始终为真。测试只解析目标，不发送通知。 |
| **N090** | 复现 | — | 默认指标端口已分配给 P2P，旧版启动预检仍通过。另测相邻端口和关闭指标。 |
| **N091** | 复现 | — | 在本地占用所配健康端口。旧版启动步骤向调用方报告成功，修复后报告失败。独立复测仅覆盖该步骤。 |
| **N094** | — | — | rc.10 和 rc.2 双向对比均报告没有更新。 |
| **N095** | — | — | 临时目录中预检失败的 5 字节输入覆盖了既有计划引用的候选文件。 |
| **N096** | — | — | 安装前将高度从 100 调到 200，旧版仍把初读计划写到临时目标。测试只触发计划执行函数。 |
| **N097** | — | — | 清理合成备份后，临时目录中的 README.txt 一并消失。 |
| **N098** | — | — | 两个缺少本地程序的 stage 命令均通过参数解析。测试只调用解析器。 |
| **N099** | — | — | 在两个临时文件中演练回退，另一个文件的内容被替换成原安装字节。 |
| **N100** | — | — | 在临时目录运行测试程序副本。候选观察期内退出 78 按预期回退。观察期后取消计划再退出 78，旧版仍回退到先前程序。 |
| **N101** | — | — | 不同摘要的高度 0 计划按预期请求排空。相同摘要也触发请求且保留计划，修复后消耗计划并继续运行。此处验证触发切换的判断。 |
| **N104** | — | — | 离线命令桩在准备步骤结束后能在监督进程的共享目录看到升级计划。仅检查可见性，未运行监督进程。 |
| **N105** | — | — | 模拟对端离线、版本变化、重定向和未就绪四种情况。旧脚本均执行两次重启并以成功退出。 |
| **N106** | — | — | 传入两个 Compose 配置。拉取与两次重启均只保留最后一个文件。 |
| **N107** | 部分复现 | — | 模拟轮换路径被占用后再重试，前两行丢失。另用归档编号存在空档和暂存文件场景核对。 |
| **N108** | — | — | 渲染默认 Compose 配置并记录入口参数。两个启用认证的外部 RPC 都缺少必需的 TLS 挂载。此处核对部署配置，修复后另通过双网关联调。 |
| **N111** | 复现 | — | 使用未声明网络和存储的配置文件，显式选主网却传入 /data/testnet。显式选测试网也会带入主网目录。只记录交给节点的参数。 |
| **N112** | 复现 | — | 用本机 BuildKit 在空白镜像上复制六个合成空文件，两个旧版都保留 6 个，修复版本保留 0 个。正常模板继续可用。未使用实际凭据。 |
| **N114** | 复现 | — | 同一稳定版本手工补构建也生成 latest 标签。只运行标签计算步骤，没有推送镜像。 |
| **N118** | 复现 | — | 真实 Python 调度器配本地记录桩。opcodes 对照分派 1 例，v3116 却成功退出、分派 0/40 例。修复后分派 40 例。 |
| **N119** | 复现 | — | 离线桩按五种预期方式拒绝请求，运行器把五次都当成工具错误。修复后五次识别正确，另将一次换成数据库错误时能返回失败。 |
| **N120** | 复现 | — | Go 驱动的合成区块省略时间，GetTime 返回 1700000015000，修复后为 1700000000000。显式时间的控制组一致。v1.2.0 对照沿用旧源码和当前依赖清单。 |
| **N121** | 复现 | — | Go 驱动的连续三块和 seeded_batch 省略开关时，非零根均为 0/3。修复后均为 3/3 且等于显式开启结果。v1.2.0 对照沿用旧源码和当前依赖清单。 |
| **N126** | 复现 | — | 高度 100 且费用比上限多一单位。直接和缓存路径为 Invalid，入池路径为 Expired。 |
| **N127** | 复现 | — | 父缓存回滚后，子缓存仍能读到新值 2，却继续使用原始视图的身份标记。 |
| **N132** | 通过 | 复现 | 一次读 65 条余额，首条金额为 1，末条为 2。v1.2.0 正常，282163d84 和 606b3b284 均复现。父提交完整构建需额外的费用类型适配。 |
| **N133** | — | 复现 | 余额行来自高度 1，检查点还在高度 0，旧接口报告高度一致。 |
| **N134** | 复现 | 复现 | 同批一行写入失败，另一行旧值仍被替换，批次提交返回成功。 |
| **N135** | — | 复现 | 回滚后结束批次，旧的高度 42 再次出现。 |
| **N136** | 复现 | — | 第二块回调拒绝提交后，账本停在高度 1，对应余额行仍是高度 2。 |
| **N137** | 复现 | — | 只在最后一次提交代币批次时返回错误，导入仍报告成功。 |
| **N184** | 复现 | — | 合成矩阵应有 20 个不同请求，旧版只执行了 9 项，遗漏原分叉和第二档 GAS。 |
| **N185** | 复现 | — | 用合成 RPC 返回值对照，旧版漏报六次不一致。新旧版均接受合法空值。 |
| **N187** | 复现 | — | 在没有该 Windows 目录的 Linux 主机用 go list -mod=readonly 解析配置包。两个旧版均报告替换目录不存在，修复后使用锁定的 v0.125.0 模块通过。 |
| **N189** | 复现 | — | 可创建的普通日志路径对照通过，改为现有目录后旧预检仍通过。独立测试不创建钱包文件。 |
| **N190** | 复现 | — | 同一份签名配置预检通过后，在配套水位路径创建目录，旧预检仍通过。主日志保持未创建。 |
| **N191** | 复现 | — | 临时路径 state.lock 与派生锁文件重合，两旧版均允许预检及打开。修复后两处均拒绝。正常日志与锁文件分开的控制组通过。 |
| **N192** | 复现 | — | 指定可写文件、用普通文件占据 --report-dir 后，原校验器触发 FileExistsError。实测根一致和不一致时都没有生成报告。 |
| **N193** | 复现 | — | 复用同一路径时旧进程成功退出，断点被报告覆盖。当前程序在请求前以配置错误退出，文件字节保持不变。 |
| **N194** | 复现 | — | 合成源收到高度 −1 和 0 的请求，旧报告声称该段已连续验证。越界最大高度也被接受。并发为零令线程池抛错。 |
| **N195** | 复现 | — | 用空字符串和逗号传入参考列表时，旧程序均选用五个默认端点。使用本地假传输记录路由，未向公网发出请求。 |
| **N196** | 复现 | — | 加上路径末尾的斜杠后，同一地址在高度 7 先后被当作本机和参考，两次查询都命中本机，报告验证通过。 |
| **N197** | 复现 | — | 两条带分号和不同网络参数的路径都变成 /rpc。原程序据此报告相同，保留路由后读取到预设的两个不同根值。 |
| **N198** | 复现 | — | 高度 7 的合成节点本应返回不同值。重复高度键、重复参考或声明数量与内容矛盾后，旧程序零次查询就宣称通过。 |
| **N199** | 复现 | — | 重复同名字段或给两个别名提供不同根时旧程序仍返回匹配，下一次从断点跳过。独立用例也复现了接收错误的响应编号。 |
| **N200** | 复现 | — | 高度 7 的合成参考值设为测试标记。两端原值不同时，开启人为不一致测试反而由失败变成成功。仅涉及校验测试。 |
| **N201** | 复现 | — | 拦截传给 Python 的实参，默认与自定义 125 均没有 --stride。all 在步长 99 或并发 41 时仍先调用了测试导入器。 |
| **N202** | 复现 | — | 默认命令指向 config/mainnet-full-validation.toml。两个旧版的 Git 内容均没有提供这份文件。修复后解析配置并核对存储、监听范围和状态服务。 |
| **N203** | 复现 | — | 给出包含空格的 DATA_DIR，旧入口传给导入器的参数中没有 --storage，标记却写到指定目录。修复后两端指向相同路径。 |
| **N204** | 复现 | — | 直接取下载器对三条完整根输出的正式成功消息，两版旧报告解析器都判失败。测试也核对了伪前缀和重复结果。 |
| **N205** | 复现 | — | 用不同程序记录离线逐块校验和普通导入调用。旧版只调用普通导入器。修复后检查执行模式、根文件、实际高度、独立工作路径与报告参数。 |
| **N206** | 复现 | — | 保留普通导入成功标记后让参考预检拒绝，两个旧版都移除了标记。修复版也覆盖重放返回 17 的情况。 |
| **N207** | 复现 | — | 假 RPC 返回 201 个区块。旧入口报告最高块为 201。当前值为 200，并覆盖创世高度和数量上界。 |
| **N209** | 复现 | — | 在同一秒先产生失败再产生成功。旧版只剩后一次结果，修复版保留两份独立报告。 |
| **N210** | 复现 | — | 本机与参考端点均含测试用查询参数，旧 shell 的日志出现了本机测试值。修复后仍将完整地址传给验证器，日志中不含这两个测试值。 |
| **N211** | 复现 | — | 向旧脚本传入 −1 后实际启动了导入器。另用临时数据库复核，负上限导致旧程序导入至切片末端。修复后在任何导入前拒绝无效值。 |
| **N212** | 复现 | — | H100 暂停后已有部分标记，旧版 height 仍报告没有进度。修复后显示 H100，完整续跑至 H200 后清除部分标记。 |
| **N215** | 复现 | — | 本地为 H0，归档声明从 H2 开始，上限 H1。旧单块路径读取首条记录并报短读，批量路径直接返回成功。修复后均在读取前报告缺 H1。 |
| **N216** | 复现 | — | H1 续跑前给出截断索引。两版旧代码均遗留 fast_sync=true 和 logs_active=true。修复后状态与原账本不变，移除坏索引即可在原实例到 H2。 |
| **N217** | 复现 | — | 用 8 份不一致的计数与结论组合测试。旧版均错误放行，包括写明 5 个范围外高度却仅解释 4 个，或同时存在失败记录。 |
| **N218** | 复现 | — | 三份旧式日志分别缺少完成证据、非零退出、缺少末端覆盖。报告虽然失败，reference.verified_range 仍返回 [0,2]。修复后均为空。 |
| **N219** | 复现 | — | 两次普通导入间将区块包从 H100 换成 H101，旧版仍只导入至 H100。另一个用例切换 TOML 存储路径，旧版完全跳过第二个库。 |
| **N220** | 复现 | — | 旧 ACC 与 ZIP 内新内容长度相同，末端高度不同。旧入口跳过核对。修复后拒绝且旧文件字节不变，另选目标可正常解压。 |
| **N221** | 复现 | — | 先核对旧 ZIP，再写入等长但内容不同的新 ZIP，仍使用旧摘要。旧入口跳过核对并成功退出，修复后拒绝。 |
| **N222** | 复现 | — | 先在 H70 暂停，第二次导入进程成功退出但未输出高度。两个旧版依据前次日志写入完成标记。修复后拒绝并保留部分记录。 |
| **N223** | 复现 | — | 第一进程已读取进度但未提交时，第二进程写入同一断点。旧版允许第二个进程成功。修复后争用退出，在第一进程结束后可继续。 |
| **N224** | 复现 | — | 模拟读取已有断点失败。旧版继续写入并成功返回。修复版不调用 RPC，保持文件不变。 |
| **N225** | 复现 | — | 只改变主机大小写、缺省端口、根路径拼写及参考顺序，旧版复用 0 项，修复后复用 1 项。另以隔离回环复核同一参考 2 个高度。 |
| **N227** | 复现 | — | 末端 H401，按 100 的间隔只抽样至 H400。本机仅有 H400 时，旧组合命令仍调用采样器并成功。修复后在开始采样前拒绝。 |
| **N228** | 复现 | — | 指定 HTTPS 和自定义路径后，旧预下载器未创建任何 TLS 连接。修复后模拟客户端收到 443 端口和原始路径、查询串。 |
| **N229** | 复现 | — | 原预下载器放行 8 个响应包络反例和 4 个根值反例。修复后均未写入根，失败记录保留请求高度。 |
| **N230** | 复现 | — | 请求 H1 时旧版接受了缺少 index、返回 H0 或 index 类型不正确的 6 个样本。修复后拒绝这 6 个结果。 |
| **N231** | 复现 | — | 旧版允许布尔高度、重复字段等通过，或把没有根的行计作已完成。13 个子样本在修复后均被拒绝，原文件保留。 |
| **N232** | 复现 | — | H1 重复和多出 H3 两个样本都只需覆盖 H1 至 H2。旧版先追加 H2 再报错，修复后两个文件内容不变。 |
| **N233** | 复现 | — | 从没有末行换行的 H2 续取 H1，旧版产生无法读取的组合行。修复后分两行保留，完整性检查通过。 |
| **N234** | 复现 | — | 旧版把 17 组配置错误作为运行失败处理。修复后给出用法错误，未写入任何文件或调用节点。 |
| **N235** | 复现 | — | 同名输出在旧版进入运行阶段并留下文件。新版本返回参数错误，并覆盖了同一文件的硬链接测试。 |
| **N236** | 复现 | — | 模拟每条同步和关闭时同步失败。两种场景旧版都返回成功，修复后均退出失败。另验短写和写线程异常。 |
| **N249** | 复现 | — | 64 层调用的 traces 在第 8,739 列触及默认 JSON 客户端的解析深度上限。同一输入的 invokedcontracts 可以解析。修复后两个视图都可读。 |
| **N252** | — | — | 审计起点的监督进程收到 SIGTERM，测试子进程在收到转发信号后退出 75，父进程错误透传 75。修复后为 0。 |
| **N253** | — | — | 同样转发 SIGTERM 后，测试子进程自行以 SIGKILL 结束，监督器原来报 0，修复后报 137。未实际等待生产超时。 |
| **N257** | 复现 | — | 在已含创世块的内存链上输入高度 0，旧 Go 驱动对跳过的校验返回 verify_ok=true。三版固定使用 neo-go v0.125.0。 |
| **N258** | — | — | Linux 测试进程在原程序仍被映射时触发退出 78。旧版重新复制，修复版在支持硬链接的同卷复用原文件，且长期备份与运行文件相互独立。另用低空间私有 systemd 复测。 |
| **N259** | — | — | 只限制测试子进程的新文件长度。写入 256 KiB 候选时两版均返回文件过大，旧版额外留下 1 份备份，修复版为 0，原程序和计划均未改变。 |
| **N260** | — | — | 用临时测试进程模拟候选退出 78 且备份校验失败。两版均保留失败码，旧版额外记录正常退出，修复版不再误报。 |
| **N265** | 复现 | — | 已有一个入站同伴时，两个明确配置且可用的回环端口在旧版本均未排队，修复后 IPv4 和 IPv6 端口均排队。保留 GetAddr，排除自身、已连、连接中和退避端点。另在四席独立服务验证，单锚重启后恢复 3 个同伴和 H+1 签名轮次。 |

## 尚未计入修复数字的限制和待查差异

- 主网历史的状态根、逐笔回执、双上游验证是不同检查项，进度和字段范围见[离线重放](OPTIMIZATION_REVIEW.md#L151)。本次历史包未到 Huyao 主网激活点，相关边界使用合成链验证。
- Go 额外开启强制逐笔验证后在高度 5,209 停止。[三端核对](OPTIMIZATION_REVIEW.md#L184)确认前 6,001 块中同四笔交易不符合独立准入，历史导入照常执行。其他三方差异尚未全部归因，不能按差异行数计为 neo-rs 缺陷。
- NeoFS 已在隔离 Linux 环境验证双副本和重启。Windows 原生文件同步仍有限制。Linux 使用隔离的真实用户级 systemd 验证服务启停与回滚。未注册宿主机常驻服务或在真实 Windows SCM、macOS launchd 中启停。
- Neo3Scan 只读核对公开提案。签名、二次验证和提交格式使用隔离私网或模拟端点验证，未向生产网络提交交易。
