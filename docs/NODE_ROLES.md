# Neo N3 节点角色与 NeoFS 存储节点

`neo-node roles` 列出 11 种角色。`validator` 和 `committee` 是别名，`devnet`（别名 `localnet`）是独立命令。每次启动选择一种身份，节点据此设置服务默认值、校验配置，并跟踪相应的链上状态。选择角色本身不会注册候选人、投票、指定 Oracle、加入公网上的验证组或发送资金。

```sh
cargo build --release --locked -p neo-node
# 将 target/release 放进 PATH 后执行
neo-node roles
neo-node --role exchange --network testnet --show-role
neo-node init --role exchange --output ./exchange.toml
neo-node --config ./exchange.toml --network testnet --rpc-user scanner --rpc-pass-file ./rpc.password --check-config
```

`--show-role` 可在准备密钥前预览端口、存储、索引、身份公钥和服务开关。`--check-config` 做启动前的配置检查。二者都不能证明钱包可解锁、身份已当选或服务正在出块。最后一条命令需要预先准备独立的 RPC 密码文件，通过预检后移除 `--check-config` 即可启动。

| 角色 | 默认行为 | 需要准备或注意 |
| --- | --- | --- |
| `full` | 一般 N3 节点，启用当前状态服务 | 由网络选择 P2P、RPC 和数据目录 |
| `rpc` | 只读网关，启用认证并限制请求速率 | 设置 RPC 用户及口令，不加载钱包，不提供签名或交易广播 |
| `exchange` | 默认启用应用日志、NEP-11/17 历史索引、交易预检与已签名交易转发 | 必须启用 RPC 认证和 NEP-17 索引，禁止加载钱包及签名服务。首次同步前按所需历史范围选择启动方式，见[交易所部署](EXCHANGE_DEPLOYMENT.md) |
| `archive` | 保留历史状态、应用日志和两种代币索引，默认关闭自动快速同步 | 如需完整历史，从创世重放，确保没有裁剪旧数据 |
| `candidate` | 默认观察选举，关闭 RPC。绑定公钥并显式启用 dBFT 后可待命 | 仅当下一高度具备共识资格时签名 |
| `council` | 观察当前 N3 委员会，默认关闭 RPC，禁止自动签名 | `committee` 是别名。绑定委员公钥后可[人工补签委员会多签交易](COUNCIL.md) |
| `consensus` | 自动运行 dBFT，默认关闭 RPC | 使用匹配的验证人密钥和持久化恢复记录。`validator` 是别名 |
| `oracle` | 运行 Oracle 服务，开启用于协调响应的 RPC | 需要解锁钱包、授权签名器及链上指定。按实际部署填写协作地址 |
| `state-validator` | 生成本地状态根、交换投票、聚合多签并提交已验证的状态根 | 需要解锁钱包、授权签名器及链上指定，默认关闭 RPC |
| `dev` | 内存数据库、回环 P2P、默认无种子 | 适合本机调试。要自动出块，用 [`devnet`](DEVNET.md) |
| `neofs` | 启动本机官方 `neofs-node`，以存储身份加入 NeoFS | 独立的 FS 链、网络地址、钱包、分片和持久状态，见[下文](#neofs-storage) |

## 配置与运行

- `neo-node --role …` 和 `neo-node run --role …` 都可用。也可在 TOML 顶层指定 `role = "exchange"`，或使用 `NEO_ROLE`。`init` 生成带角色标记的配置，保留已有文件且拒绝覆盖目标。[原生服务](SYSTEM_INTEGRATION.md)的计划和安装预检不继承终端的 `NEO_ROLE`，请在配置文件中声明身份，或将 `--role` 放在服务命令的 `--` 之后。不要在配置文件、服务单元和启动命令中指定冲突的身份或网络。
- 角色默认值只补充省略项。必需服务被显式关闭、同一签名身份不匹配或私网协议缺少委员会时，预检会指出原因。未指定身份的旧配置继续走原有路径。单独使用 `--rpc-exchange` 会启用 RPC 限制并拒绝加载钱包。要启用交易所索引和角色就绪检查，请使用 `--role exchange`。
- `exchange` 和 `archive` 的就绪检查要求日志和代币索引与已提交高度一致。就绪不能证明历史记录完整。交易所节点使用空持久化目录首次接入主网时默认自动导入快照。需要从创世开始重放时，在首次启动前设置 `[fast_sync]` 下的 `auto = false`，并使用独立的空账本与索引目录。对账时核对 `tracker_binding_verified`、`height_consistent`、各账户的 `balances_complete` 和 `ncsp_balance_seed` 来源信息。
- N3 默认选择主网，`--network testnet` 连接公共测试网。内存节点仍沿用所选协议参数。不要混用不同网络、签名身份、账户、状态目录和恢复记录。`--storage` 还会影响未另行指定的交易所 `mempool.bin` 及共识 `ConsensusState` 路径。
- 外部 Agent 使用 `--agent --agent-token-file PATH`，独立监听 `127.0.0.1:49342/mcp`。交易所可按同一账本快照查询多笔交易、核对转账与索引。共识节点即使关闭 RPC 和 Web 也能检查 H+1 名单、签名高度、轮次、票数和换届。单独授予的控制权限在普通节点上只涵盖交易池复验、限时处置与就绪维护，不包含签名或服务重启。私网管理进程可以操作单个测试验证人。NeoFS 存储进程只允许查询状态。详见[接入与授权](AGENT_GUIDE.md)。
- `--autoupgrade` 让运行中的 N3 节点受监督并自动检查、安装兼容的官方稳定版，重启期间服务会短暂中断。签名节点会错开首次检查，无法保证集群不会同时重启。生产网络建议先确认法定票数和维护时机，按[升级指南](UPGRADE_GUIDE.md)逐个节点切换。
- 管理控制台只由 `--web` 启用，默认 `http://127.0.0.1:49340/`。只读浏览器由 `--explorer` 独立启用，默认 `http://127.0.0.1:49341/`。设置端口不能开启服务。管理登录、IP 限制、会话、签名审批、交易池操作与 AI 开关见[控制台指南](admin-console.md)。
- 使用 `--config` 指定配置文件后，控制台支持预览、校验、备份再保存允许修改的字段。预检会计入当前启动参数的覆盖值，不会解锁钱包或确认链上资格。重启后再核对运行状态。进程角色、受保护的启动参数、凭据文件及系统 SSH 服务仍由部署者管理。没有指定配置文件时，控制台不会擅自创建启动配置。
- 健康服务的 `/healthz` 在 `role_status` 中记录角色状态和角色级 `ready`。使用该服务的 `/readyz` 探测节点整体就绪。`--health-min-peers`、`--health-max-block-age-secs` 默认均为 0，表示不按同伴数和最新块龄拦截，部署时按需要设置。这些选项不改变角色自身的签名条件。监控中的区块头高度包含已接收、尚未取得对应块体的区块头。`--health-max-header-lag` 设为正数时，差距大于上限才触发该项告警，设为 0 关闭这项检查。新区块时间未知时保留为空，启用块龄限制的节点需等到时间可用后才就绪。
- `--health-port` 可单独开启探测。`exchange`、`archive`、`rpc`、`candidate`、`council`、`consensus`、`oracle` 和 `state-validator` 还默认启用 `127.0.0.1:9090` 的指标服务。同机多实例须分别配置或关闭 `[telemetry.metrics]`，仅改探测端口可能仍有端口冲突。显式 `--health-port` 无法绑定时启动失败。仅由配置启用的独立指标端口不可用时，节点会记录警告，系统集成页会标记为不可用。探测与指标都不依赖 `--web`。管理台端口上的 `/readyz` 另有用途，普通节点用它检查监控采样是否新鲜。
- 同机测试可用 `neo-node devnet --nodes 1`、`neo-node devnet --nodes 4 --web` 或 `neo-node devnet --nodes 7 --web --explorer`。私网各验证人有独立钱包与账本，管理进程负责启停成员、检查出块和比对区块哈希。见[私网手册](DEVNET.md)。

## 委员会观察与人工审批

```sh
neo-node init --role council --output ./council.toml
neo-node --config ./council.toml --check-config
neo-node --config ./council.toml --web --health-port 9091
```

`committee` 是 `council` 的别名。默认观察本机账本已提交高度 `observed_height` 的 NEO 委员会，关闭 RPC。未指定公钥时，`role_status.committee` 为 `null`，`committee_count` 表示当前委员会人数。要观察具体成员，可在启动时追加 `--role-public-key "$COUNCIL_PUBLIC_KEY"`，或在 TOML 第一张表之前设置 `role_public_key`。使用以 `02` 或 `03` 开头的 66 位十六进制公钥。

`/healthz` 返回 `committee_member` 表示在该快照中当选，`observer` 表示未绑定公钥或未入选。`ready` 表示本地观察可用，不能用它判断席位。应同时核对 `role_sample_current` 与同步进度。新一届名单以本地账本落盘为准。委员会包含不负责出块的成员。即使公钥也有验证人席位，`council` 也不会启动 dBFT、Oracle 或状态根签名。

可用 `--wallet` 或 `[unlock_wallet]` 指向现有 NEP-6 文件，启动时只加载锁定钱包，无需提供启动密码。不要把密码写入配置。单独启用 `--web` 可查看账户和配置签名器。治理签名需明确绑定 `role_public_key`，配置唯一匹配的 `transaction` 专用 NEP-6 账户和正数费用上限，重启时同时传入 `--web --admin-signing`。登录后启用验证器和签名权限，逐笔核对本地委员会、交易内容、已有签名和模拟执行结果。审批时需要新的验证码和钱包密码。

没有钱包也可以在[委员会治理](COUNCIL.md)页粘贴交易体、核对实际参数和执行本机试运行。启用受控的 AI 解读后，模型可给出优先核对建议。`--agent` 也可独立提供[本机审阅工具](AGENT_GUIDE.md#council-review)。签名人员可在 Web 补签后复制交易或签名上下文。也可主动从 Neo3Scan 加载提案，补签后另行确认是否向该站点提交本人的签名。两条路径都不会广播交易。该角色不提供个人转账或钱包 RPC 签名。

[已入池治理交易的核对](COUNCIL.md#mempool-review)也适用于普通、交易所及共识节点。Web 和独立 Agent 共用本地模拟名额，允许读交易池不会带来上传任意治理交易或签名的权限。

## 候选人何时开始签名

Neo N3 用链上投票选出委员会，委员会与下一块的验证人集合分别判断。参见 [Neo 治理](https://developers.neo.org/zh/docs/n3/foundation/governance)、[治理 API](https://developers.neo.org/docs/n3/reference/governance_api/index) 和 [dBFT](https://developers.neo.org/docs/n3/foundation/consensus/dbft)。

```sh
neo-node init --role candidate --output ./candidate.toml
neo-node --config ./candidate.toml --role-public-key "$CANDIDATE_PUBLIC_KEY" --web
```

先把 `CANDIDATE_PUBLIC_KEY` 设为以 `02` 或 `03` 开头的 66 位十六进制公钥，也可直接设置顶层 `role_public_key`。未指定公钥的观察节点可以就绪，但个人注册、票数及席位为空。指定公钥后可看注册情况、票数、委员会席位、下一块验证人身份。观察节点当选后仍为 `elected_observer`，不会自行解锁签名。

要自动接班，须选定公钥、准备对应签名器并开启待命模式。可以在控制台绑定匹配的钱包，或修改生成的模板。手动修改时保持公钥位于第一张 TOML 表之前，取消模板中的 `[dbft]` 和相应选项注释。

```toml
[dbft]
enabled = true
auto_start = true
min_sync_peers = 3
ignore_recovery_logs = false
```

```sh
neo-node --config ./candidate.toml --wallet ./candidate.json --wallet-password-file ./wallet.password --web
```

1. `consensus` 和启用 dBFT 待命的 `candidate` 都要求 `auto_start = true`，这两种身份关闭了远程 `startconsensus`。dBFT 启动时检查初始同步进度。`dbft.min_sync_peers` 在主网和公共测试网默认 3，必须大于 0。私网单验证人默认 0，多验证人默认 1。该值不能超过显式配置的 `p2p.max_connections`。启用同伴检查时，连接数须达到下限，且报告高度不高于本地的同伴须严格超过三分之二。
2. 对于已提交高度 `h`，从同一账本快照读取委员会和下一块验证人，要求其多签地址与区块头 `NextConsensus` 一致。只有当前身份属于该集合，才参与 `h+1`。委员会换届块内计算的新集合决定后续区块的签名者。同步中、区块头领先或本轮已过期时暂停签名。
3. 初次同步未完成时显示 `waiting_for_round`。已指定公钥的节点未当选时进入 `standby`，此时 `consensus` 的角色 `ready=false`，`candidate` 的角色 `ready=true`。指定的本地签名账户不可用时显示 `signer_unavailable`，清空 `signing_height` 并取消就绪。恢复后即使高度不变也会重新判断。
4. `validating` 和 `signing_height` 表示已进入相应高度的共识。已绑定身份的节点失去资格后回到待命，再次当选后自动参与。候选人切回观察模式时，须同时撤销启动参数中的钱包覆盖。详见[控制台的共识身份管理](admin-console.md#consensus-wallet)。

   `/api/roles` 返回的选举信息属于 `observed_height`。管理台读取时会重新核对共识任务与签名高度。暂停共识、开始追块或轮次与观察高度不符时，清空旧签名高度与票数。刚进入新轮次且尚未采到票数时，仍可看到有效的签名高度。健康检查与指标按各自采样时刻报告。
5. 用独立目录持久保存签名记录与共识恢复信息。不要在两台实例同时启用同一身份。出现旧的独占锁时先核实原进程、数据完整性与恢复点，不要把删除锁写入自动启动脚本。

重启后若一直等待轮次，先检查 `role_status.initial_sync_peers` 和 `role_status.min_sync_peers`。只有共识任务在该高度实际看到的同伴数低于启动门槛，才会同时显示这两个数。例如四席开发网要求 2 个同伴，七席要求 4 个。健康端点的 `peer_count` 可以来自另一次采样。达到门槛后仍须通过高度检查，已进入共识的任务不会仅因临时减少一个同伴就重新进入这一步。

同机独立运行的成员重启后可能只恢复一个锚点。节点在连接不足且待连接队列为空时，会继续请求邻居地址并补连 `p2p.seed_nodes` 中显式配置的回环 IP 和端口。原有的自身端点、重复连接、封禁、重试和连接上限仍生效。请核对其余端口可用，主动连接目标 `p2p.min_desired_connections` 足以支持启动，不要为恢复服务而降低共识门槛。

建议为 `--role consensus` 显式指定 `role_public_key`，这样可以从尚未当选的历史高度追块。未指定时，签名器必须在启动时匹配当前验证人。节点优先使用专用远程签名器，其次是获共识授权的统一签名器，最后才用普通钱包。未绑定公钥时按验证人名单顺序选取首个可签名账户，钱包默认账户不决定席位。失去所有可用席位时可见 `waiting_for_round`。

<a id="consensus-recovery"></a>
### 共识节点如何值守和恢复

建议把节点交给一个服务管理器托管。先用实际的服务账户、配置和工作目录运行一次 `--check-config`。以下命令假定已在配置中绑定签名服务，目录由当前账户独占。

```sh
neo-node --role consensus --config ./validator.toml --supervise --check-config
neo-node --role consensus --config ./validator.toml --supervise
```

- **进程退出**。`--supervise` 等待旧的子进程退出后再启动下一代，默认最多重启 10 次，退避 1、2、4、8、16、30 秒，随后每次 30 秒。可以用 `--max-crash-restarts` 调整，0 表示不重启。单次运行满 120 秒或 15 分钟窗口结束后，普通崩溃重新计数。正常停机不会自动拉起。连续失败达到上限时父进程返回 78，核对日志中的原始退出状态和最近的重启记录。使用外层服务时确认其尊重停止码。详见[系统集成](SYSTEM_INTEGRATION.md)。
- **网络断开**。启用 dBFT 的 `consensus` 或 `candidate` 默认启用 `[dbft] auto_recover = true`。心跳正常且已知同伴数低于 `min_sync_peers` 满 5 秒时，最多每 30 秒尝试补连一次。若链高停住但任务仍在工作，先对照其他独立节点的高度、区块哈希和区块时间。连接数、初始同步条件与出块签名门槛各自独立。
- **共识没进展**。当前席位正在验证、位于已同步链尖、同伴充足且本机没有已发或待核的提交时，停高达到 3 个当前出块周期且至少 30 秒后，节点错开 0 至 6 秒发送标准 `RecoveryRequest`。同一高度最多尝试 3 次，间隔至少 60 秒。单验证人私网等 `min_sync_peers = 0` 的配置跳过看门狗的补连和请求。普通 dBFT 定时器继续工作。已经提交的备节点重开本轮恢复记录后，首个重发计时使用一个出块周期，复用原来的提交。
- **缺少提案交易**。恢复记录能带回已有提交，但未必有完整交易体。节点按仍缺的交易哈希分组，每组最多 500 个。每轮每个哈希最多尝试 4 次，队列拒绝时依次等待 1、2、4 秒，入队后至少等 61 秒再尝试。已收到的部分不会重复拉取。本机无法据此确认对端收到了请求。
- **共识任务失去响应**。心跳超过 5 秒后不再显示上一次的有效签名席位。满 30 秒先请求结束旧任务，等它退出后才重建。15 分钟内最多重建 3 次，分别退避 2、4、8 秒。如果再等 10 秒仍未退出，已由本机 `--supervise` 监管并确认身份的子进程可以报错退出，父进程回收旧进程后才重启。这类进程重启另有限制，15 分钟最多 3 次。没有监管父进程时，旧任务未结束就不会再开一个。仅掉线或停高不会触发强制退出。
- **重建次数耗尽**。`exhausted` 表示当前共识任务已停止自动重建。15 分钟是重试计数窗口。窗口过去后，节点仍需人工处理。先核对任务退出原因、存储和签名服务，确认旧实例已退出并保留最新签名记录，再按运维流程重启节点。
- **日常检查**。`--web` 打开后在「角色与服务」查看共识恢复。授权 Agent 也能读取 `consensus_recovery`。设置 `auto_recover = false` 并重启可只保留监控和原有 dBFT 行为。该选项不控制外层服务或 `--supervise`。关机排空期间不做看门狗恢复。

[Neo dBFT 的签名规则](https://developers.neo.org/docs/n3/foundation/consensus/consensus_algorithm)要求四席至少三席、七席至少五席。恢复消息补齐已有证据，无法替代缺席成员投票。机器恢复后请检查新高度、同高度区块哈希和实际签名席位。迁移前先隔离旧主机及其自动启动项，保留最新签名水位。切勿用旧链库覆盖较新的投票记录。参见[备份恢复](DEPLOYMENT.md#restore-from-backup)。

备机可先用 [`neo-node ncsp stage`](fast-sync.md#stage-a-cold-replacement) 安装已签名且核准文件摘要的 v4 快照，无需启用钱包。快照不含签名水位或 dBFT 恢复记录。`.neo-rs-writer.lock` 只协调本机数据库写入，不能隔离两台主机上的同一签名身份。

<a id="proposal-witness"></a>
### 主节点如何处理提案中的慢交易

本机对见证执行设置了单笔 15 毫秒的本地预算。Neo 的交易哈希不包含见证，节点以交易哈希和整组见证的摘要识别同一签名版本。仅超时不能判定交易无效或发送人有恶意。

| 发生阶段 | 本机处置 |
| --- | --- |
| 入池 | 首次超时后，原任务结束即可重试。同一签名版本在 60 秒内再次超时，本机隔离 60 秒。原任务持续占用线程也会触发隔离，详见下文。验证成功清除第一次记录 |
| 交易池复验、备节点补验未验证的提案交易 | 用完整预算仍超时则隔离该版本并释放相应池位。备节点将其作为缺失数据处理，不据此宣判提案无效 |
| 主节点选取交易 | 每轮选取预算为 400 毫秒。公开池中的自定义见证及未经公开池验证的 TEE 候选均受剩余预算约束。完整 15 毫秒仍超时则隔离，轮末剩余不足 15 毫秒时超时只跳过本轮 |

匹配的重试不会延长隔离。每台节点最多记录 1,024 个隔离版本，每笔交易最多 4 个，容量满时淘汰自动隔离记录。同哈希的其他见证仍要正常验证。管理员可在[见证超时列表](admin-console.md#witness-timeouts)核对阶段、命中数、摘要，解除或人工延长一次。确认上链、到期或重启会结束本机隔离。解除不会自动广播或绕过复验。普通超时和命中已有规则都不计脚本异常。若复验确实判定见证无效，原有的脚本异常计数策略仍生效。

若在读取交易池快照时进程崩溃，下次启动会隔离遗留的恢复文件。崩溃记录明确指向正在恢复的具体交易时，针对该交易哈希临时拦截 15 分钟，不连带拦截复用相同脚本的其他交易或只读调用。该规则与按签名版本判断的短时超时隔离分开。

节点使用固定读视图验证未确认交易的自定义见证。每个进程最多有 4 个独立验证线程。同一存储中的同一签名版本只能占一个位置。等待超时后，原任务继续占用它的线程和读视图，直到本机调用返回。迟到结果不能写入交易池。复验若遇到线程忙会保留原交易，并允许后面的候选先处理。备节点在下一次检查中补验，已拿到的交易不会因为线程忙而重复拉取。

维护任务每 5 秒检查一次。若入池等待结束后至少 5 秒，原任务仍在占用线程，本机隔离该签名版本 60 秒。线程启动偏晚而返回繁忙时，只有实际开始执行的任务才受此检查。单次繁忙不计入连续超时。没有可用线程、尚未启动或重复提交都不会创建新的观察记录。持续占用按单调时钟计算，观察最多保留 60 秒，隔离从发现时起算。系统时间回拨会中断两次超时的累计，已在执行的同一任务继续观察。原任务结束、已确认上链或记录已过期时不会补发隔离。手动解除也不会杀掉原任务或重复启动相同检查。可在 Web 交易池、Agent 的 `neo_get_mempool` 或 [Prometheus](METRICS.md) 查看负载。单项超期满 30 秒时，`WitnessWorkerOverdue` 提醒检查本机 CPU、数据库读资源及磁盘延迟。

对于专用线程内的本机只读验证和可丢弃模拟，若任务异常且 Rust 能展开栈，节点会丢弃结果、释放槽位，并按线程限频记录错误。任务异常本身不作为恶意交易证据，也不会把整机设为致命故障。节点的其他故障标记和崩溃档案不受影响。直接中止进程、系统断电等情况仍需依靠进程监管和离线恢复。

这些时限不能抢占本机调用，也不保证整个提案一定在 400 毫秒内完成。四个线程若全部占用，新来的自定义见证会暂缓。标准签名仍走原路径。库调用方传入带未提交修改或读监听器的视图时，仍由当前线程做 VM 协作式超时检查。区块验证、历史重放和链上费用规则不受这些本机策略影响。

### 区块执行长时间没有返回

共识、候选和交易所节点在启动服务时开启区块应用 VM 监控。其他角色启动健康或指标监听、Web 管理台或 Agent 也会开启。每个节点最多跟踪 128 次并发执行。容量不足时继续正常执行，并增加 `neo_block_vm_untracked_total`。本机统计包含推测、重算和重放，一笔交易可能被观察多次。

正在执行的最慢一项达到 30 秒时，可从[管理台](admin-console.md#block-vm-activity)或[Agent](AGENT_GUIDE.md#block-vm-activity)读取高度和交易 ID。公开指标只报告数量和耗时。先核对其他节点的高度和区块哈希，再检查本机磁盘、CPU 和日志。单凭耗时无法证明交易恶意或已确认。不能用本机隔离规则跳过区块内交易，也不要据此重启或重新签名。参见[告警说明](METRICS.md#block-application-vm-activity)。

## Oracle、状态验证人与签名器

先用 `init --role oracle` 或 `init --role state-validator` 生成模板。两个角色均需在节点上配置相应钱包和统一签名服务。只有一个合适的服务密钥时可以自动识别公钥。多个候选密钥时必须显式指定 `role_public_key`。配置身份、钱包账户和签名用途必须相符。

以下为实验环境的 NEP-6 配置片段，附在 `state-validator` 模板末尾。替换两个占位符，并为每个节点提供独立的状态文件。`account` 为标准单签合约对应的 `0x` 加 40 位十六进制脚本哈希。Oracle 节点应使用自己的钱包，并将两处 `state_root` 同时替换为 `oracle_response`。

```toml
[signer_service]
enabled = true
state_path = "./signer.json"
quota_limit_units = 1000
quota_window_ms = 60000

[[signer_service.providers]]
id = "local"
type = "nep6"
enabled = true
default = true
security_level = "software"
purposes = ["state_root"]
canonical_encodings = ["neo-n3-sign-data-v1"]
algorithms = ["ecdsa-p256-sha256"]

[[signer_service.providers.keys]]
key_id = "service"
version = 1
account = "<单签脚本哈希>"
public_key_hex = "<压缩公钥>"
purposes = ["state_root"]
```

```sh
neo-node --config ./service.toml --wallet ./service.json --wallet-password-file ./wallet.password --check-config
neo-node --config ./service.toml --wallet ./service.json --wallet-password-file ./wallet.password --web
```

- Oracle 按已提交高度 `h` 查询 `h+1` 生效的指定名单，激活、暂停或恢复响应服务。命名角色要求 RPC 开启 `submitoracleresponse` 来接收入站签名。`[oracle_service].nodes` 配置主动发送签名的目标。留空时可以接收签名，但不会主动向其他节点发送。多签部署至少要有能汇聚到门槛数量的协作路径。分别设置可信协作端点和访问控制。保留 `allow_private_host = false`。
- [Prometheus 指标](METRICS.md#node-and-chain)中的 `neo_node_role_sample_current` 为 1 时，角色采样与当前采集的区块高度一致且未过期。需要结合 `neo_node_role_ready` 和 `/readyz` 判断本地角色和整台节点的状态。角色的任务进度在采样过期或高度不同时省略，缺失时不能按零处理。
- `role_status.ready` 表示该身份已获指定且本地服务正在运行。`required_signatures` 是门槛，`oracle.endpoints` 是已配置的出站地址个数。`in_flight` 取本机去重记录中的在途请求数，`pending` 表示待处理响应数。`submissions_received` 是已接收的入站提交，`peer_acks` 只统计返回匹配本次请求 ID 的成功 RPC 响应，`peer_failures` 也计入返回 HTTP 200 但含 RPC 错误的调用。
- `relay_queued` 表示已提交本地预检队列，`relay_errors` 表示入队失败。对已入队的提交，`admitted` 表示通过本地验证，`already_known` 表示账本或交易池中已有，`not_admitted` 表示本地未接纳，`last_rejection` 记录最近一次拒收的校验结果，不关联具体请求。`unconfirmed` 表示还没有收到回执，包含统计队列满时丢弃的回执。计数包含重试，进程重启后清零。核对最终结果时，请检查上链交易及其应用日志。
- 如果本机首次入池时非标准见证执行超时，Oracle 最多重试一次原签名交易。`retries_queued` 只统计重试入队成功的次数。节点最多保留 64 笔候选响应，每次成功扫描最多取 4 笔，超过或等于 30 秒就放弃。重试前复核运行身份、指定名单、请求及交易有效期，仍经过普通预检和交易池策略。不会重新获取 URL 或再次签名。缺少回执、策略拒绝、签名无效或停止服务均不会触发重试。
- 在公共主网和测试网，`state-validator` 需连接至少 3 个同伴，且本地高度不落后于严格超过三分之二的已连接同伴。请确保 `p2p.max_connections` 允许达到此门槛。私网可以在没有同伴时投票，但仍须通过本机区块头和账本同步检查。
- 状态验证人对已提交的 `h` 查询该高度的指定名单。同步完成后，仅对本地持久化状态根投票，校验每个投票者的身份、签名、网络和高度。达到 `n − floor((n − 1) / 3)` 份不同签名后，由本轮发送者提交多签状态根。等待期、投票窗口和轮换逻辑参考 [StateService 投票服务](https://github.com/neo-project/neo-node/blob/v3.11.6/plugins/StateService/Verification/VerificationService.cs) 和[验证上下文](https://github.com/neo-project/neo-node/blob/v3.11.6/plugins/StateService/Verification/VerificationContext.cs)。
- 控制台中 `voting.local_root` 表示当前指定名单和投票窗口内可用的本地根高度。`last_vote` 表示本地投票已获节点接收，`last_announcement` 表示本地提交聚合消息，两者在服务暂停时保留最近一次记录。`last_validated` 才是状态库的验证进度。已验证到本地高度时，`pending` 可以为零且服务仍然就绪。投票数不足不影响普通区块继续出块。未获指定时显示 `waiting_for_designation`。普通状态服务可以接收验证结果，只有显式选择 `state-validator` 才启动此投票任务。
- 共识签名器依次使用专用 `[dbft.remote_signer]`、有 `consensus` 授权的统一签名器或本地钱包。已选签名器无效时拒绝启动。命名共识和状态验证角色的统一签名路径要求能直接处理 `neo-n3-sign-data-v1`。通用 `remote`、`remote_tee`、`remote_tss` 提供方使用不同的请求格式，此路径不接受它们。HSM、TEE 或 Windows TPM 需匹配功能、设备和安全级别。预检通过不能代替实际硬件签名验收。
- 管理员人工转账审批使用隔离的签名节点，详见[人工转账授权](admin-console.md#manual-transfer-approval)。人工审批开关与 TOTP 不拦截 dBFT、Oracle 或状态根的协议签名。应分别保管自动签名与人工转账身份。

<a id="neofs-storage"></a>
## 作为 NeoFS 存储节点运行

此模式由 `neo-node` 选择、检查本机的[官方 NeoFS 存储运行时](https://github.com/nspcc-dev/neofs-node/releases/tag/v0.59.0)及配置，实际服务由 `neofs-node` 提供。未启用 `--web` 和 `--agent` 时，Unix 上它接替前台进程，Windows 上启动子进程并等待退出。N3 的 `--neofs-sync` 和快照下载只读取区块或快照。`--role neofs` 使用独立的存储节点身份，并要求关闭纯中继模式。

1. 准备 Linux 主机、专用存储目录、NeoFS 身份钱包、可达的 FS 链 WebSocket 端点和对外公布的 gRPC 地址。将匹配的 `neofs-node` 放在 `neo-node` 旁边，或用 `--neofs-binary` 指向本机的程序。
2. 执行 `neo-node init --role neofs --output ./storage/node.toml`。编辑同目录的 [`neofs-storage.toml`](../deployment/neofs/neofs-storage.toml)。替换 `.invalid` 示例域名，配置钱包、价格、属性、分片和持久状态。根据部署环境配置 gRPC 及 TLS。原生相对路径以原生配置所在目录为准。
3. 用权限受限的独立密码文件预检，再启动服务。也可向存储进程提供 `NEOFS_NODE_WALLET_PASSWORD`。

```sh
neo-node --config ./storage/node.toml --neofs-wallet-pass-file ./storage/wallet.password --check-config
neo-node --config ./storage/node.toml --neofs-wallet-pass-file ./storage/wallet.password
```

`--neofs-config` 可直接指定原生 TOML。预检会运行官方程序的 `--check`。成功启动仍须通过实际钱包解锁、FS 链连接、网络准入及 Netmap 状态检查。正式提供服务前，确认 ONLINE，并从独立客户端写入和读回测试对象。此身份不启动 N3 账本、RPC 或区块浏览器。

加入现有网络前，请向该网络确认准入条件、钱包所需余额和费用。成员表可能要到后续周期才会更新。下方的隔离验收会在自己的 FS 链上为测试账户分配 GAS 和推进周期，这些步骤只适用于临时网络。

本次在 Windows 上通过了官方配置检查，首次创建 FSTree 分片时却遇到 `sync objects: Access is denied`。v0.59.0 会在[新建描述文件后同步目录](https://github.com/nspcc-dev/neofs-node/blob/v0.59.0/pkg/local_object_storage/blobstor/fstree/control.go)。存储验收使用 Linux，包含 Windows 主机上的 WSL 2 环境。使用 WSL 时请在 Linux 文件系统内放置钱包、账本和分片，并运行 Linux 版本的 `neo-node` 和原生工具。

### 存储节点监控

```sh
neo-node --config ./storage/node.toml --neofs-wallet-pass-file ./storage/wallet.password --web
```

启用 `--web` 或 `--agent` 后，`neo-node` 在前台管理存储子进程，退出时等待它关闭。使用 `--agent --agent-token-file PATH` 时，通过 `neo_get_neofs_status` 查询本机存储与入网状态。Agent 入口拒绝控制令牌，不开放 Web 页面。管理端口沿用身份认证、来源限制、限流和二次验证。页面只提供存储监控与访问安全。存储钱包、分片配置、节点启停仍由宿主机管理。

- `GET /api/neofs` 需要认证。它只读本机原生服务。模板的 Prometheus 地址为 `127.0.0.1:9191`。本地健康码、全部已配置分片和可写状态共同决定 `service_ready`。请求计数在存储进程重启后重新累计。缺少的指标显示为未知。
- 管理进程通过本机明文 gRPC 的 `LocalNodeInfo`、`NetmapSnapshot` 和 `NetworkInfo` 按公钥匹配成员并核对成员表版本。`network_epoch` 是网络当前周期。有 Prometheus 周期读数时，两者必须一致。缺少指标时，新鲜且完整的 gRPC 结果仍可确认成员在线，`service_ready` 和 `/readyz` 会报告服务未就绪。`netmap_epoch` 是成员表的生成周期，成员不变时可早于当前周期，`netmap_version` 仍须与网络报告的版本相同。参见 [NeoFS v0.59.0 更新成员表的条件](https://github.com/nspcc-dev/neofs-node/blob/v0.59.0/cmd/neofs-node/netmap.go)。
- 只探测本机回环 IP，通配监听地址转为同地址族的回环 IP。只有远端或 TLS 监听时不会请求降级，成员状态显示为未知。可以单独配置一个仅回环可见的 gRPC 监听器。
- 监控使用明确的数值 IP。建议分别配置 `127.0.0.1` 上的明文 gRPC 和 Prometheus 监听，外部 gRPC 继续使用 TLS。缺少任一探测结果会使 `/readyz` 返回 503。启用 `--web` 时，预检还会核对管理端与全部 gRPC（含 TLS）、控制端、已启用的 Prometheus 和 pprof 的监听冲突。预检不查询 DNS，域名实际解析和端口占用仍需在启动时确认。
- `not_listed` 表示尚未进入当前成员列表。`online`、`maintenance` 和 `offline` 分别表示在线、维护和离线。缺测或周期冲突时不会沿用之前的在线结果。`/readyz` 需要新鲜采样、本地服务就绪且成员在线。此处反映本机的网络视图，不能代替外部读写验收。

在隔离的 Linux 环境下，从对应版本的源码根目录运行存储节点验收。`scripts/test_neofs_storage.py` 仅随源码提供。准备 Python 3.11 或更高版本和 v0.59.0 配套的 `neofs-adm`、`neofs-ir`、`neofs-node` 和 `neofs-cli`，只使用脚本临时创建的 FS 链、钱包和存储。

```sh
python3 scripts/test_neofs_storage.py ./target/release/neo-node ./neofs-bin
python3 scripts/test_neofs_storage.py ./target/release/neo-node ./neofs-bin --web
python3 scripts/test_neofs_storage.py ./target/release/neo-node ./neofs-bin --agent
python3 scripts/test_neofs_storage.py ./target/release/neo-node ./neofs-bin --replicas 2 --web --agent
```

默认验收单个存储节点。`--replicas 2` 创建两套独立的存储身份、端口和分片，核对双方成员表的公钥和地址。
测试以 `REP 2` 写入私有容器。关闭第一台后从第二台读取，再关闭第二台并重启第一台读取，分别校验全部字节。
`--web` 仅为第一台开启管理台。两个实例同机运行，仍需另行检验跨主机故障与修复期间的冗余。

## 回归检查

从仓库根目录运行 `./scripts/verify-local.ps1 roles` 或 `bash scripts/verify-local.sh roles`。该流程构建带 MDBX、Web 和 AI 诊断能力的测试程序，使用临时私链、临时钱包和本地模型桩。它覆盖 1、4、7 验证人出块、候选人交接、指定角色、交易所、交易审核、签名审批和独立监听开关。NeoFS 另需上述官方工具。
