# 共识恢复与交易隔离复核

这轮从首轮清单的提交 `dfce67f049` 之后开始，核对到 `877025bfb9`。**新增确认并修复 62 项**，含运行、接口和部署 59 项，测试工具 3 项。与[首轮 266 项](BUGFIX_LEDGER.md)合计 328 项，其中运行、客户端和部署 262 项，工具与测试 66 项。

按能分别复现的错误行为计数。同一问题涉及多个操作系统、节点角色或仪表盘时只计一次。包括联调中出现并修正的回归，不能由此推断审计起点就存在全部问题。没有把新开关、指标、看板、演练、其他协作者合入的调度优化单独计成缺陷。

## 共识节点值班要点

1. **怀疑一笔交易卡住入池**。在 [Web 见证超时列表](admin-console.md#witness-timeouts)核对签名版本、发生阶段和剩余时间。交易 ID 不包含见证。同一笔支付换了见证后，仍可独立接受验证。一次普通超时、线程忙或脚本相同都不足以认定发送人恶意。
2. **当前轮次无进展**。先比较同网其他节点的链高和同高度哈希，再检查席位、心跳、缺失交易体、对等连接和本机存储。最近一次本机消息入队无法证明对端收到，也无法证明仍在签名。参见[共识恢复](NODE_ROLES.md#consensus-recovery)和[监控指标](METRICS.md)。
3. **准备切换主机或恢复备份**。先停止并隔离旧签名实例，包括它的自动启动入口。保留最新水位，按[恢复流程](DEPLOYMENT.md#restore-from-backup)核实目标和摘要。单机同路径租约无法隔离另一台机器上的签名器。多库回滚覆盖程序检测到的发布失败，不能保证中途断电后跨盘原子恢复。
4. **慢的是区块执行**。从[管理台](admin-console.md#block-vm-activity)或[授权 Agent](AGENT_GUIDE.md#block-vm-activity)核对运行中的调用、区块高度和交易 ID。观察到执行并不代表已确认。不能跳过区块里的交易，也不能仅凭耗时重签或强制重启。

[Neo dBFT 的投票规则](https://developers.neo.org/docs/n3/foundation/consensus/consensus_algorithm)要求四席至少三席、七席至少五席。恢复只使用已有的[共识消息和证明](https://developers.neo.org/docs/n3/foundation/consensus/consensus_protocol)。停机后重连、缺交易补拉和进程监管都无法代替缺席验证人的签名。

## 清单怎么读

每行给出一个本地修复提交和可检查的测试入口。编号 C001–C062 与首轮 N 编号分开。链接指向这一版的回归测试或夹具。早期失败记录可能使用不同的测试名称或更少的断言。对照实验和共享用例见文末。

## 签名和恢复

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C001 | 本机签名进程异常退出后，遗留标记挡住同一路径的重启 | 仅在取得独占租约且日志与新版标记完整匹配时恢复。保留不明标记，交给管理员核实 | `3cd9e9241` · [测试](../neo-keystore/src/signing/durable_store.rs#L759) |
| C002 | 日志外层对象释放后，仍在工作的签名器或同一水位可被再次打开 | 持有租约到最后一个使用者退出，压缩水位文件也不提前解锁 | `3cd9e9241` · [测试 1](../neo-keystore/src/signing/durable_store.rs#L646) · [测试 2](../neo-keystore/src/signing/watermark.rs#L714) · [测试 3](../neo-node/src/keystore/signing_provider/tests.rs#L490) |
| C003 | 恢复备份时可能覆盖仍有写入者的水位 | 恢复前尝试独占打开，停机后保留原签名水位 | `b4c0a73c4` · [测试](../neo-node/src/sync/backup/signing_tests.rs#L56) |
| C004 | 恢复流程接受快照携带的本机租约或不可移植的签名状态 | 预检拒绝此类输入和缺失的配套水位 | `b4c0a73c4` · [测试 1](../neo-node/src/sync/backup/signing_tests.rs#L101) · [测试 2](../neo-node/src/sync/backup/signing_tests.rs#L76) |
| C005 | 重叠目标或落在快照内的路径也能开始恢复 | 先核对完整恢复计划，再建立暂存目录 | `b4c0a73c4` · [测试 1](../neo-node/src/sync/backup/signing_tests.rs#L149) · [测试 2](../neo-node/src/sync/backup/signing_tests.rs#L236) |
| C006 | 主库和默认内嵌的共识库按不同顺序恢复，结果不同 | 合并嵌套目标并在同一暂存区准备，覆盖两种清单顺序 | `b4c0a73c4` · [测试](../neo-node/src/sync/backup/signing_tests.rs#L173) |
| C007 | 第二个库发布失败时，第一个库仍保留部分恢复结果 | 按逆序还原已发布的目录，分别覆盖原来有库和没有库 | `b4c0a73c4` · [测试](../neo-node/src/sync/backup/signing_tests.rs#L124) |
| C008 | 回滚时目标目录已被外部替换，恢复程序仍尝试移走它 | 核对发布目录身份，遇到意外替换停止并保留对象 | `b4c0a73c4` · [测试](../neo-node/src/sync/backup/restore.rs#L345) |
| C009 | Bash 恢复脚本缺少摘要或验证工具时仍可能继续复制 | 逐库核对摘要和校验工具，校验无法完成就停在发布前 | `b4c0a73c4` · [测试](../scripts/tests/test_restore_backup.py#L136) |
| C010 | Bash 恢复脚本允许快照里的链接进入复制流程 | 复制前拒绝作为库目录的符号链接及库内符号链接 | `b4c0a73c4` · [测试](../scripts/tests/test_restore_backup.py#L126) |

## 运行和共识

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C011 | 外层服务可在监督器已要求人工接管后再次启动节点 | 显式监督的服务模板区分可重启故障、正常退出和人工接管 | `fbdfee498` · [测试 1](../neo-node/src/ops/service/unit.rs#L328) · [测试 2](../scripts/tests/test_service_restarts.py#L16) |
| C012 | 子进程已退出、监督器正在退避时关闭服务输入，旧监督器仍会启动下一代 | 在父进程持续接收停止信号。开启 `--stop-on-eof` 后，退避期间收到 EOF 也立即结束 | `1a5c8f5b2` · [测试](../neo-node/src/ops/supervisor.rs#L731) |
| C013 | 普通崩溃耗尽启动预算仍透传子进程错误码（本例为 1），单次预检也进入监督流程 | 耗尽预算返回 78，单次配置预检直接退出。以真实子进程验证预算 0 和 1 | `4009b3b72` · [测试](../scripts/test_consensus_recovery.py#L260) |
| C014 | 同视图重连成员可能根据已放弃的少数准备票发出孤立提交 | 回复恢复请求时保留换视图证据，满足限定条件才省略未成形的准备票 | `edb46338f` · [测试](../neo-consensus/src/service/tests/recovery/rejoin.rs#L100) |
| C015 | 落后一个视图的成员仍会对已放弃的中间提案提交 | 对来自更早视图的恢复请求采用相同证据条件 | `d91f092cf` · [测试](../neo-consensus/src/service/tests/recovery/rejoin.rs#L263) |
| C016 | 恢复已提交的备节点时仍等待换视图的指数退避 | 已知本机提交按一个出块间隔重发恢复材料，未提交保留原退避 | `0771e915f` · [测试](../neo-consensus/src/service/tests/recovery/part_2.rs#L243) |
| C017 | 共识已完成，持久化授权短暂失败会丢失最终事件 | 只重试同一份最终事件的存储授权，不重新签名 | `c95aa4c45` · [测试](../neo-node/src/consensus/actor/recovery_tests.rs#L68) |
| C018 | 超过 500 个缺失交易哈希仍被打成一包，调试构建触发库存上限断言 | 分批请求，各批独立记录发送状态 | `c00b60a40` · [测试](../neo-node/src/consensus/actor/recovery_tests/missing.rs#L102) |
| C019 | 补交易请求未进队或等待超时后不再拉取 | 区分入队失败和等待超时，按哈希限次、按轮清空 | `c00b60a40` · [测试 1](../neo-node/src/consensus/actor/recovery_tests/missing.rs#L80) · [测试 2](../neo-node/src/consensus/actor/recovery_tests/missing.rs#L55) |
| C020 | 处于本地拦截状态的交易也进入补拉列表 | 入队前复查本池、哈希规则和本机隔离，不按单个见证封整笔交易 | `c00b60a40` · [测试](../neo-node/src/consensus/actor/recovery_tests/missing.rs#L133) |
| C021 | 换高后选举样本较新，但已停签的成员仍报告就绪 | 相邻高度也要核验当前签名任务。覆盖共识和当选的候选节点 | `d368e42ff` · [测试 1](../neo-node/src/startup/services/startup_validation_tests.rs#L207) · [测试 2](../neo-node/src/startup/services/startup_validation_tests.rs#L212) |
| C022 | 可丢弃的模拟任务已捕获异常，节点仍被标为致命故障 | 仅限专用线程内可捕获的任务异常，其他故障保留原报告与停机路径 | `19f1925c7` · [测试](../neo-node/src/ops/crash_recovery.rs#L459) |
| C023 | 常规心跳会提前消耗 25 毫秒的快照重试机会 | 保留到期时刻，换视图仍立即取消。模拟第 5 毫秒心跳、第 20 毫秒恢复，按时只发一次提案 | `c3eb774cc` · [测试](../neo-node/src/consensus/proposal/tests.rs#L771) |

## 交易和接口

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C024 | 交替提交两个签名版本时，各已超时两次却都没有独立隔离 | 按未签名交易 ID 和见证向量摘要计数，确认后清理相关记录 | `fe72ee891` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L1174) |
| C025 | 人工策略可能因来源文本而被当成临时见证超时 | 使用规则类型区分拒绝和稍后重试 | `fe72ee891` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L1217) |
| C026 | 首验延后尚未入池时，同一连接收到修正版仍被接收去重拦截 | 释放两处去重状态，允许新的见证正常复验 | `4f41c6d0b` · [测试](../neo-p2p/src/p2p/remote_node/inventory/tests.rs#L229) |
| C027 | 已入池版本因见证超时逐出后，接收端仍把该哈希当作已接收 | 仅对确实移除的版本清理本机库存去重，保留新版本和已上链状态 | `07a5a06f8` · [测试](../neo-system/src/neo_system/mempool.rs#L120) |
| C028 | 重启前的旧管理页可能误解除新隔离 | 审核记录使用跨重启不同的 ID，并核对交易哈希 | `426f864a3` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L691) |
| C029 | 系统时钟回拨可让已复用的人工延长名额重新生效 | 占用名额时同步回收已过期的旧记录，保持每笔最多 3 个延长版本 | `474e2b856` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L784) |
| C030 | 达到延长限额被当成记录失效，影响继续解除该记录 | 保留原记录、原到期时间和解除操作，只提示当前限额 | `7d335153e` · [测试](../neo-rpc-server/src/admin/tests/mempool/witness_bans.rs#L390) |
| C031 | 恢复交易池快照崩溃后，同脚本的其他支付和只读调用受到牵连 | 只对有明确异常记录的交易哈希作 15 分钟本地拦截 | `ece77dcbf` · [测试](../neo-node/src/ops/crash_recovery.rs#L558) |
| C032 | 已隔离版本仍被预检判为可用，发送和转发返回了错误原因 | 按当前隔离记录返回可重试状态，已确认的交易仍优先报告链上结果 | `be15ef3df` · [测试 1](../neo-rpc-server/src/rpc_server_node/tests/part_2.rs#L672) · [测试 2](../neo-rpc-server/src/exchange_api.rs#L2003) |
| C033 | 恰好触发隔离的那次发送只得到内部异常 | 当次也返回 -500 和重试时间，查询原因不重复计入命中数 | `42e5a9bbd` · [测试](../neo-rpc-server/src/rpc_server_node/tests/part_2.rs#L590) |
| C034 | 只读预检的见证已超时，仍会进入应用执行 | 立即停止本次预检。只读超时不写正式入池黑名单 | `ecae95624` · [测试](../neo-rpc-server/src/exchange_api.rs#L2152) |
| C035 | 见证线程忙仍会启动交易模拟 | 返回短时重试提示，区分繁忙和执行超时 | `ce0a163be` · [测试](../neo-rpc-server/src/exchange_api.rs#L2105) |
| C036 | 同一笔超时模拟可因输入尾部差异而反复执行 | 按账本高度和规范化的完整签名版本缓存 5 秒，命中不续期 | `ecae95624` · [测试](../neo-rpc-server/src/exchange_api.rs#L2208) |
| C037 | 超出调用方时限的模拟仍可能返回可通过 | 独立模拟线程只在有效时限内交付，迟到的成功不能作为许可 | `4cb941a0b` · [测试](../neo-rpc-server/src/exchange_api.rs#L2290) |
| C038 | 同版本的上一次应用模拟尚未结束，重复请求仍能进入执行 | 相同存储与签名版本只占一个模拟位置，重复请求返回繁忙 | `4cb941a0b` · [测试](../neo-rpc-server/src/exchange_api.rs#L2344) |
| C039 | 复验遇到本地验证线程忙，待验证项被提前移除 | 保留原交易并给后续候选处理机会 | `6ad906874` · [测试](../neo-system/src/mempool/memory_pool/tests/part_2.rs#L32) |
| C040 | 首次入池超时后原任务一直占用线程，未再次提交就不会进入隔离名单 | 维护任务核对原工作项，持续占用至少 5 秒才触发一次 60 秒隔离 | `8a0c9ef95` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L974) |
| C041 | 工作线程启动偏晚，虽已实际执行且持续占用，维护轮询仍未隔离 | 核对签名版本、提交线程、存储和该次时限。持续占用独立观察，普通暂缓不增加连续超时次数 | `d0de95942` · [测试](../neo-system/src/blockchain/tests/read_pressure.rs#L173) |
| C042 | 机器时钟回拨时，清理流程把仍在执行的入池任务当作过期 | 持续占用用单调时钟计算，回拨不中断观察，也不能让两个独立超时凑成一次隔离 | `b84b0965d` · [测试](../neo-system/src/mempool/tx_firewall/witness.rs#L1036) |
| C043 | 线程已读取时钟但尚未领取任务，恢复运行时仍可执行调用方已放弃的工作 | 调用方超时与线程领取互斥。尚未领取的任务取消，正在执行的任务继续占用原位置直至返回 | `d2f61c3d7` · [测试](../neo-execution/src/ledger/validation/transaction_workers.rs#L520) |

## 提案和私密交易

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C044 | MDBX 读槽耗尽时提案读取触发异常 | 暂缓当前轮，读槽恢复后重试，不用空提案替代读失败 | `05821631e` · [测试](../neo-node/src/consensus/proposal/tests.rs#L668) |
| C045 | 主节点选取或备节点补验把本机繁忙误当交易无效 | 主节点跳过繁忙候选并保留原交易，不缓存缺项的预选。备节点等待补验，避免重复拉取或直接否决 | `05821631e` · [测试 1](../neo-node/src/consensus/proposal/tests.rs#L625) · [测试 2](../neo-node/src/consensus/proposal/tests.rs#L557) |
| C046 | 父块已不同，缓存的主节点模板或备节点核验仍可能使用错误视图 | 缓存命中也固定核对父块高度和哈希，无法核实就不投票、不判交易无效 | `398299458` · [测试 1](../neo-node/src/consensus/proposal/tests.rs#L924) · [测试 2](../neo-node/src/consensus/proposal/tests.rs#L951) · [测试 3](../neo-node/src/consensus/proposal/tests.rs#L832) |
| C047 | 满额预选只比较交易 ID，替换见证后仍可能选取旧版本 | 复用前同时比较优先级前缀和真实见证 | `e97634e1c` · [测试](../neo-node/src/consensus/proposal/tests.rs#L874) |
| C048 | 选中提案后新生效的隔离不能阻止对外公告或发送 | 公布交易体和库存前复核当前哈希及对应见证的限制 | `398299458` · [测试 1](../neo-node/src/consensus/proposal/tests.rs#L1135) · [测试 2](../neo-node/src/consensus/proposal/tests.rs#L1156) |
| C049 | 发送提案时补回公开池可能使用不匹配的父块视图 | 只在匹配原父块时回填，继续核对所选交易体 | `398299458` · [测试](../neo-node/src/consensus/proposal/tests.rs#L1110) |
| C050 | 旧的私密交易解析结果可覆盖同哈希下新到的信封 | 按原队列序号匹配完成结果 | `1b0e4fbb7` · [测试](../neo-keystore/src/tee_mempool/pool/decrypt.rs#L191) |
| C051 | 公开版本被逐出时，同哈希的独立私密交易也被删除 | 公开池逐出只影响公开镜像，保留待解析和已解析的独立私密版本 | `d3f3ad8b5` · [测试](../neo-node/src/startup/services/tee/tests.rs#L145) |
| C052 | 已确认上链的交易在私密池中仍有残留 | 按真实落账批次回收对应哈希，包括从未进过公开池的版本 | `d3f3ad8b5` · [测试 1](../neo-node/src/startup/services/tee/tests.rs#L201) · [测试 2](../neo-node/src/startup/services/tee/tests.rs#L176) |
| C053 | 人工暂扣已结束但自动隔离仍有效时，主节点会选中同哈希的私密版本 | 选取与发送共用生效中的隔离判断，解除前保留原件且不入选 | `be432a467` · [测试](../neo-node/src/consensus/proposal/tests/read_delay.rs#L303) |
| C054 | 一笔已被记入超时隔离，后续账本读取失败导致它仍占据已验证池 | 放弃整轮选择并清空缓存，只完成已生效的对应版本隔离，不增加命中或脚本分 | `e2cf5248f` · [测试](../neo-node/src/consensus/proposal/tests.rs#L493) |

## 部署和告警

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C055 | 容器默认停止等待时间未覆盖节点排空与落盘预算 | 各 Compose 节点服务和 Kubernetes 基础模板均留出 180 秒。自定义更长的排空时间时仍应相应调整 | `78780f6a8` · [测试 1](../scripts/tests/test_docker_entrypoint.py#L22) · [测试 2](../scripts/tests/test_kubernetes.py#L28) |
| C056 | 基础 StatefulSet 在长时间导入期间就启用存活检查 | 给监听器启动预留 12 小时，单节点覆盖配置继续检查本机回环端口 | `78780f6a8` · [测试](../scripts/tests/test_kubernetes.py#L28) |
| C057 | 区块高度回退被当成计数器重置，漏报净进度停滞 | 连续 5 分钟比对同一在线节点 10 分钟前的高度，两套规则都在第 15 分钟报出回退样本 | `d657044a9` · [测试](../scripts/tests/fixtures/consensus-recovery.test.yml#L138) |
| C058 | 已经离线的节点仍被报为在线同步停滞 | 要求抓取成功，同一批离线样本在两套规则中均不再产生停滞告警 | `d657044a9` · [测试](../scripts/tests/fixtures/consensus-recovery.test.yml#L138) |
| C059 | 共识指标将最近一次本机事件标为当前轮次，可能把旧高度当成当前席位 | 将高度和视图作为一对发布。说明本机消息入队和换视图只代表最近事件，不能据此确认对端收到或区块落账 | `7f70b2250` · [测试](../neo-node/src/ops/metrics/telemetry.rs#L595) |

## 测试工具

| 编号 | 修复前 | 修复后 | 本地提交与测试 |
| --- | --- | --- | --- |
| C060 | 启动测试在工作目录留下共识签名状态 | 为测试单独分配水位路径，用隔离工作目录检查结束后的文件清单 | `383388551` · [测试](../neo-node/src/startup/services/startup_validation_tests.rs#L98) |
| C061 | 新检出仓库没有节点数据目录，离线区块提取测试无法启动 | 仅使用测试自己的临时目录。无数据目录也能验证索引复用、变更和截断 | `4e963fae2` · [测试 1](../scripts/test_extract_acc_range.py#L56) · [测试 2](../scripts/test_extract_acc_range.py#L47) · [测试 3](../scripts/test_extract_acc_range.py#L63) |
| C062 | 超时测试使用固定的模拟时间检查后续交易，可能误把下一笔也隔离 | 只让首笔使用模拟过期时钟，后续调用恢复实时取样。未放宽生产时限 | `d9c36d489` · [测试 1](../neo-node/src/consensus/proposal/tests.rs#L461) · [测试 2](../neo-node/src/consensus/proposal/tests.rs#L493) |

## 对照范围与限制

- **签名和服务**。C001–C004 分别覆盖失主重开、最后一个工作者、恢复时仍有写入者和不可移植的签名状态。首轮 N189–N191 的路径预检未重复计入。C012 比较旧程序和当前监督器，使用错误临时配置进入退避后关闭输入。C013 把同一启动夹具发现的预算退出码和一次性预检合并记录。
- **共识**。C014、C015 分别从相同视图和更早视图重入。保留已有提交、足额准备和换视图条件。C021 复现选举已到下一高度、健康采样仍在前一高度时的旧就绪结果。首轮 N264 覆盖的是同一高度。
- **交易**。C026、C027 都是接收端的缓存问题，分别发生在入池前和入池后。首轮 N017 涉及发送端重公告。C037 的旧回归名以 `or_consume_a_witness_slot` 结尾，当前测试以 `or_clear_the_delay` 结尾。C045 合并本机繁忙对主节点和备节点的影响。
- **线程调度**。C041 在隔离副本中把提交时间提前 4 毫秒，保持 15 毫秒时限，要求确实进入一次挂起的读取。C042 用观测到的 3,942 毫秒时钟回拨核对提前 1 纳秒、到达 5 秒和观察过期的结果。C043 在隔离副本中让线程读完时钟后暂停 350 毫秒，调用方等待 200 毫秒。修复前任务仍被执行，修复后任务未执行。临时控制代码没有进入发布程序。
- **压力复查**。单逻辑 CPU 上同时跑三个测试进程，修复前 2,400 轮中有 8 次在原任务仍运行时丢失观察，另有 15 轮未及时启动读取或另一笔自定义验证也耗尽预算。修复后的 2,400 轮均通过。测试允许未领取的工作按规则重试，要求真正挂起一次读取、普通支付首次成功、只隔离对应版本并在解除后重新验证。这组数值描述用例结果，不能用作吞吐量比较。
- **部署与告警**。C055、C056 对同一生命周期夹具分别检查关机等待时间和启动探针。C057、C058 使用两套 Prometheus 规则和同一组时间序列。第 15 分钟应告警的是平高和回退节点，旧规则报的是平高和离线节点。未在生产集群上执行重启或故障切换。C059 的对照证明旧指标说明失实，高度与视图合并发布属于同次修复。
- **工具**。C060 通过启动测试结束后的工作目录清单发现，原测试本身成功。C061 使用没有 `data` 目录的新检出。C062 的旧测试时钟还会影响下一笔交易，用受控的 15 毫秒偏移复现。它与 C054 的生产逻辑缺陷分别检查。

这些机制只干预本机未确认交易、可丢弃的模拟、进程管理和恢复请求。挂起的本机调用无法被强行安全中断，原线程会被占用到返回。验证和模拟各有独立的四个位置，同类位置全部被占用时新请求可能暂缓。自动隔离只保留在本机内存，不传播到网络。区块执行、历史重放和硬分叉规则保持原有判定。
