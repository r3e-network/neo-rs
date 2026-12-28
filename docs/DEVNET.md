# 一键启动 Neo N3 私有测试网

使用[原生发布包](https://github.com/r3e-network/neo-rs/releases)时，进入解压后同时含节点程序和 `scripts/` 的子目录即可，无需 Rust。以下命令假定 `neo-node` 已加入 `PATH`。直接运行包内程序时，Linux 用 `./neo-node`，Windows PowerShell 用 `.\neo-node.exe`。请在可写的本地目录中运行，或用 `--directory` 指定可写的私网目录。

若从源码构建，按源码中的 `docs/TOOLCHAIN.md` 准备 Rust 工具链，在仓库根目录运行 `cargo build --release --locked -p neo-node`。默认的 MDBX 后端需要 C 编译器和 libclang。Windows 上若构建提示找不到 libclang，请将 `LIBCLANG_PATH` 指向包含 `libclang.dll` 的目录。构建后使用 `./target/release/neo-node` 或 `.\target\release\neo-node.exe`。

任选一条命令在前台启动。

```sh
neo-node devnet --nodes 1
neo-node devnet --nodes 4 --web --explorer
neo-node devnet --nodes 7 --web --explorer
```

`devnet` 也可写作 `localnet`。省略 `--nodes` 时启动一个验证人。这是有独立创世块、测试密钥和真实 dBFT 出块的本机私链。连接 Neo 公共测试网用 `neo-node --network testnet`。只需内存开发节点时见 [角色说明](NODE_ROLES.md)。

| 开关 | 服务 | 默认地址 |
| --- | --- | --- |
| 不加开关 | 验证人、每个节点的本地 RPC 和健康检查 | 见端口表 |
| `--web` | 需要登录的网络管理控制台 | <http://127.0.0.1:49340/> |
| `--explorer` | 独立、只读、无需登录的区块浏览器 | <http://127.0.0.1:49341/> |
| `--agent --agent-token-file PATH` | 独立认证的 [MCP 接口](AGENT_GUIDE.md)，用于网络监控与交易查询 | `http://127.0.0.1:49342/mcp` |

三个入口可同时启用，也可单独启用。例如 `neo-node devnet --nodes 4 --explorer` 只开放浏览器和成员服务。只指定 `--admin-port`、`NEO_ADMIN_PORT`、`--explorer-port` 或 `--agent-port` 不会开启对应服务。普通 N3 节点也支持这三个开关。同时启动 `--web --explorer` 后，可在网络信息中点击 **查看共同区块**。链接固定为该网络魔数和共同区块哈希。如果端口已切到另一张网，浏览器会清空原记录并提示核对。经远程主机访问时，请为独立浏览器端口另设本地转发。管理控制台需要 `admin` 编译功能，私网需要 `mdbx`，独立 Agent 服务需要 `admin,mcp`，默认构建包含三项。

`devnet` 自行生成网络和验证人配置，命令行不能同时指定 `--network`、`--config`、`--role` 或 `--wallet`。调整私网出块间隔用 `--block-time-ms`。普通节点的 `--block-time`、`--admin-signing` 和 `--admin-backup-root` 不适用于私网管理进程。

`--agent` 只在管理进程开启，不能与 `--init-only` 组合。准备[私有令牌并设置 `keys` 变量](AGENT_GUIDE.md#agent-keys)后，可用 `neo-node devnet --nodes 4 --agent --agent-token-file "$keys/read.token"` 启动。若已经启动这张网络，请先按 Ctrl+C 停止再带上新参数重启。

用[只读监控脚本](AGENT_GUIDE.md#agent-devnet)的 `--devnet` 模式连接管理进程打印的 Agent 端口。下表中的成员 RPC 和健康检查端口不提供此接口。`neo_get_devnet_status` 可查看所有成员的进度，`neo_get_transaction_status` 可查所选本机成员的交易。另行配置 `--agent-control-token-file` 可以用 `neo_devnet_validator` 启停或重启单个成员。操作与 Web 共享版本和队列，不能强制跌破共识门槛。

## 端口与持久化

| 验证人 | 出块所需签名 | 默认目录 | P2P | JSON-RPC | 健康检查 |
| --- | --- | --- | --- | --- | --- |
| 1 | 1 | `.neo-devnet/1` | 24101 | 24111 | 24121 |
| 4 | 3 | `.neo-devnet/4` | 24401–24404 | 24411–24414 | 24421–24424 |
| 7 | 5 | `.neo-devnet/7` | 24701–24707 | 24711–24717 | 24721–24727 |

每个验证人是独立进程，P2P、RPC 和健康服务绑定 `127.0.0.1`。编号 `i` 从 1 开始，端口分别为 `base+i`、`base+10+i`、`base+20+i`。默认 `base = 24000 + 100 × 节点数`。同一台机器上的其他用户也可能访问回环服务，请在可信的开发机器上运行。

同时运行多张私网时，各网需要独立目录和互不重叠的端口。**同规模私网仅更换目录仍会占用相同的成员端口**，请在初始化时另设 `--base-port`。它只影响成员端口。Web、浏览器和 Agent 各自需要空闲端口。若同时登录同一主机上的多个控制台，请使用不同的浏览器配置文件，避免跨端口共用会话 Cookie。下面两条命令依次初始化、启动同一张网络。

```sh
neo-node devnet --nodes 4 --directory ./lab-a --base-port 31000 --block-time-ms 3000 --init-only
neo-node devnet --nodes 4 --directory ./lab-a --web --admin-port 49440 --explorer --explorer-port 49441
```

- `--directory` 指向 `chain` 的上一级目录。相对路径从启动命令的工作目录算起。运行中的网络会锁定该目录，第二个进程即使指定 `--init-only` 也不能复用。
- `--init-only` 只创建或核对目录，输出的是计划端口。它不检查端口是否空闲，也不启动验证人、Web 或浏览器。首次初始化生成随机网络号、委员会公钥、逐节点的加密 NEP-6 钱包和本地解锁文件。复用目录时会核对钱包的公开身份，真正解锁要等成员启动。`--base-port` 可选 1024 到 65508，`--block-time-ms` 可选 1000 到 60000 毫秒，默认为 2000 毫秒。
- 新建并直接启动时，成员端口被占用会在生成钱包前报错，可在同一目录调整 `--base-port`。一旦生成 `chain/network.json`，下次启动应保持相同的 `--nodes`。省略端口基数与出块间隔即可沿用保存值。若只有管理进程的端口被占用，按需调整 `--admin-port`、`--explorer-port` 或 `--agent-port`，无需改动成员端口。
- `chain/network.json` 保存网络参数，`chain/node-i/` 包含 `node.toml`、`wallet.json` 和 `wallet.password`。启动成员时才会生成 `node.log` 和各自的账本及恢复记录。密码与钱包存放在同一测试目录。Unix 下新建的成员目录权限为 `0700`，Windows 下请用文件系统 ACL 限制目录访问。严禁把这些身份用于公共网络、提交到 Git 或分发包含密钥的备份。
- 按 Ctrl+C 请求关闭管理服务和验证人。同批成员并行退出，每个成员最多获得 120 秒用于关闭服务和写入账本，超时后管理进程会强制终止该成员并报告失败。再次指定相同规模与目录会复用网络。自动化测试可传 `--stop-on-eof` 并保持父进程的输入管道打开。已有目录加锁，参数不匹配、节点模板被改动或钱包身份不符都会拒绝启动。要重建请改用新目录。
- 创世资产由该私网的委员会多签控制。普通钱包地址初始没有这笔余额。源码中的 `neo-node/tests/devnet_smoke.rs` 是私网验收入口，`neo-node/tests/devnet/` 下的签名、转账和投票示例只使用临时生成的测试身份。

## 观察和控制网络

使用 `--web` 后按终端提示登录。默认回环地址下，交互终端只显示一次临时管理令牌，本次运行期间可重复使用。重定向标准错误时，程序会输出临时令牌文件的路径。也可以传入 `--admin-token-file`。本网络的访问策略默认位于 `chain/network.admin.json`。详见 [访问与双因素验证](admin-console.md)。

网络页给出当前网络号、出块间隔、各节点高度、连接数、是否在验证、共同高度和该高度的区块哈希。管理进程约每秒采样。`running` 只说明进程存在。`validating` 只统计正在验证、通过同链检查且健康采样报告 `healthy=true` 的节点。

受管成员在区块落盘后会提前刷新本机高度，短时间内连续落盘会合并采样。管理进程请求 `/healthz` 时，成员只在选举样本新鲜、观测高度和本机采样高度相同时复核当前的 dBFT 轮次。这样能看到两次采样之间新开始或已停止的签名任务。投票明细只用于诊断，不能单独证明网络可出块。普通节点保持原采样周期。

`ready` 要求近期观察到足够多的验证人确认了更高区块，且区块时间足够新。单、四、七节点网络的门槛分别为 **1、3、5**。首次达到门槛时先记下高度，随后观察到高度增加才报告出块。

`--block-time-ms` 设置初始间隔。委员会通过 `Policy.setMillisecondsPerBlock` 调整出块间隔后，请保留 `chain/network.json` 的原值。管理进程只采纳正在验证、通过同链检查且有区块时间的成员报告。多节点网络还要求成员有对等连接。以四节点为例，先找出至少三个成员已到达的最高区块，再检查处于该高度或更高位置的成员。只有至少三个成员的 `getversion` 返回相同的 `protocol.msperblock`，才采用这个间隔。

`GET /api/network` 中，`configured_block_time_ms` 是初值，`observed_block_time_ms` 是本次确认值。无法确认时后者为 `null`，网络页和 `block_time_ms` 回退显示初值。

`quorum_eligible` 是评估停机影响时可计入的节点数，成员详情提供对应的布尔值。只计入有区块时间的 `validating` 节点，多节点网络还要求有对等连接。成员必须运行 dBFT、没有待追的区块头，且在本地高度 H 观测到对 H+1 的签名身份。切换区块时，健康探针可能仍然正常，旧一轮的身份不再用于发起停机。已有法定人数到达同一高度时，更落后的成员也不计入。例如四个成员高度为 8、8、8、7，停止前三个中的任意一个都要按可能停网处理。区块时间与本机相差 6 个出块间隔或以上时排除该节点。缩短间隔立即收紧时限。放宽时限则需要确认间隔，并观察到足够多的验证人已推进到更高区块。这样即使采样缺失或间隔变长，也不会把停滞误判为出块。该估计无法保证剩余成员彼此连通。

同一管理进程内暂停再恢复时，还会参考中断前已知的高度。单、四、七节点网络分别有至少 1、2、3 个验证人通过哈希核对、具备区块时间并到达某高度或更高时，该高度可作为恢复基准。多节点网络还要求这些成员有对等连接。仅追平这个高度不会被算作新出块。该基准不改变签名门槛。

共同高度取自有新鲜状态的成员中最低的已提交高度。除了显示该高度的哈希，系统还会在每个成员自己的高度与最高成员逐一对照，避免落后成员掩盖较新位置的分歧。当只有一个节点或证据不全时，一致性可显示未知。出现哈希分歧时停止从成员读取浏览器数据，先核对日志和网络号。

点击节点的「详情」，可查看它距最高已观测节点的区块数、区块头领先本地账本的数量、交易池用量与容量、已验证和待复验的交易数。弹窗跟随网络页刷新。网络未确认出块时，先看签名门槛，再根据提示核对各节点的连接、同步进度、区块时间和日志。交易池已满本身不能说明出块中断的原因。

不用开启 Web 也能在本机查看单个成员的[同步进度](fast-sync.md#observe-sync-progress)。成员首次启动并创建账本目录后，在另一个终端运行以下命令。示例使用默认四节点网络的第一席。若使用上面的 `--directory ./lab-a`，请把目录换成 `./lab-a/chain/node-1/data`。

```sh
neo-node sync-status --storage ./.neo-devnet/4/chain/node-1/data --follow --json
```

在 `kind=p2p` 的样本中，`done` 是本机已提交高度。`catching_up` 表示已观察到更高的目标，`following` 表示已连接同伴且暂未发现更高目标。单席没有同伴时，即使正在出块也可能显示 `connecting`。判断能否出块还要看高度变化和共识状态。正常停机后可看到 `state=stopped`，同目录重启后继续更新。若 `stale=true`，请核对进程和系统时钟。按 Ctrl+C 只退出当前查看命令。

<a id="round-progress"></a>
### 首次启动时显示「等待连接」

展开成员详情查看首次 dBFT 同步的实测连接数与所需数量。四席网络中，若第三、第四席启动失败，前两席可能各自显示 `1 / 2`。此时尚未开始签名，无法靠换视图恢复。先看失败席的 `node-i/node.log` 和端口、存储配置，排除启动错误后逐席启动。每次操作后刷新，待 `revision` 更新再操作下一席。三席持续出块后可以恢复第四席。无需重建网络或改动签名门槛。

Web 和 Agent 使用同一份 `nodes[].initial_sync` 观察，按 `initial_sync_peers / min_sync_peers` 显示最近一次检查的结果。独立采样的 P2P 连接总数可能已经变化。参与签名、切换成员或观察超过 5 秒后，原提示失效。若没有此字段，应结合日志和同步进度判断。可用 [Agent 监控脚本](AGENT_GUIDE.md#agent-devnet) 的 `--devnet --consensus` 读取逐席状态。

### 出块停滞时如何看票数

从「详情」查看该节点正在签名的高度、当前视图 V、主节点序号和本机序号。共识席位按公钥排序、从 0 计数，和从 1 开始的进程名 `node-i` 含义不同。只在相同高度、相同视图下比较各节点的观察，不要把各节点收到的票数相加。

| 观察 | 解释与处理 |
| --- | --- |
| 等待提案 | 核对本轮主节点、对等连接和区块头进度。若主节点离线，等待换视图 |
| 提案待取交易 | 大于零时检查交易同步。尚无提案或尚未确定数量时显示短横线，不能据此认定交易已齐 |
| 准备票 | 每席最多一票，只算匹配提案的响应，主节点的提案本身也占一票 |
| 本轮提交票 | 已知提案后统计当前视图的提交。更早视图或待核验的记录可影响恢复决策，单列为本高度记录 |
| 换视图 | 显示支持至少进入下一视图的席位数和本机请求的目标视图。请求达到签名门槛后才能切换视图 |

若准备和提交长期达不到门槛，同时看到一部分节点请求换视图、另一部分节点已有提交记录，先核对各成员账本高度、时间、P2P 连接与恢复日志，再恢复离线的原验证人。不要清空签名记录、复制同一身份并行运行或调低门槛。七席混合私网的一次延迟入场演练中，四席请求换视图，一席已提交。恢复一席后仍未出块，恢复全部原成员后继续出块。这是特定时序下的观察，不能据此保证任意停滞都能用重启解决。

每个成员的轮次单独计时，只显示匹配该成员下一签名高度且年龄不超过 5 秒的进度。管理进程在 `nodes[].consensus.sample_age_ms` 中保守计入整轮并行采集和快照缓存时间。无法确认年龄、轮次过期或正在切换进程时，`consensus` 可为 `null`。Web 还会计入请求与页面等待时间。即使暂停自动刷新，详情中的票数和对应的换视图提示也会到期消失。控制请求耗时较长时，请刷新后再看轮次。

若节点显示「等待共识」却仍有投票记录，先看详情中的健康状态、连接数和最近出块时间。健康状态为「未就绪」时，仍在有效期内的投票记录可用于诊断，该节点不计入停机评估的 `quorum_eligible`。

只有受管私网成员会在本机 `/healthz` 的有效采样中附带 `mempool`。管理进程复用该采样，`/api/network` 的 `nodes[].mempool` 含 `verified`、`unverified`、`capacity`。交易池读锁忙、节点已停或成员采样失效时该字段为 `null`，详情显示「未知」。已知空池才显示零。

- 可启动、停止、重启指定成员，也可以暂停整个网络或恢复所有已停止的成员。操作在管理进程内串行处理。暂停全网仍保留管理服务。预计会跌破签名门槛时必须再次确认。重启前会核对成员配置和钱包的公开信息，通过确认后再打开新进程的日志。配置校验失败或 `node-i/node.log` 无法写入时，原进程继续运行。启动或重启成功仅表示已创建进程，成员仍需自行解锁钱包、同步并参与共识。请等待节点就绪并核对出块进度。
- `GET /api/network` 提供快照。`POST /api/network/control` 需要浏览器登录会话、匹配的 `Origin`、CSRF 和当前 `revision`。已绑定验证码应用时还要提供新的动态验证码。`start`、`stop`、`restart` 必须指定 `id`，`start_all`、`stop_all` 应省略 `id`。确认接受可能停网的影响后再传 `"confirm_halt": true`。过期版本会被拒绝，管理进程重启后请重新获取版本。
- 控制请求等待管理进程回复最多 65 秒，超时不会取消已开始的操作。请刷新状态，等待 `busy` 和 `stale` 都为 `false`，核对成员状态和新版本后再决定是否重试。
- 如果「全部启动」遇到成员端口占用，管理进程会在拉起这一批成员前报告成员编号与端口，已运行的成员继续服务。释放端口后先刷新状态，再重试。失败的操作也可能改变 `revision`。
- 控制台只管理本次启动的子进程。它不会接收主机命令、外部 PID 或任意配置文件。节点配置、密钥和交易池审核使用独立 N3 节点的 `--web` 模式。
- 启动时启用 `--web`，或配置了控制令牌且当时的策略允许 Agent 控制时，意外退出的成员会留在列表中供重启。仅开启只读 Agent 或 `--explorer` 时，成员异常退出会关闭其余节点，避免遗留进程。

使用默认端口的四节点私网可按以下方式检查。若尚未启动，运行 `neo-node devnet --nodes 4 --explorer`。等待终端提示 `Devnet is producing blocks` 后，在另一个终端执行以下命令。间隔数秒重复第一条查询可观察区块数增长。最后两条查询需要 `--explorer`。

```sh
curl -sS http://127.0.0.1:24411/ -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'
curl -sS http://127.0.0.1:24421/healthz
curl -sS http://127.0.0.1:49341/chain/blocks/latest
curl -sS http://127.0.0.1:49341/chain/lookup/0
```

PowerShell 可直接使用以下命令。

```powershell
Invoke-RestMethod -Uri http://127.0.0.1:24411/ -Method Post -ContentType 'application/json' -Body '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'
Invoke-RestMethod -Uri http://127.0.0.1:24421/healthz
Invoke-RestMethod -Uri http://127.0.0.1:49341/chain/blocks/latest
Invoke-RestMethod -Uri http://127.0.0.1:49341/chain/lookup/0
```

## 区块浏览器

`--explorer` 只监听 `127.0.0.1`。首页每页最多展示 8 个区块。可按高度、区块哈希或交易哈希查询，查看区块和已上链交易、费用、确认数及前一区块。如果本机只保留交易索引，浏览器可能仍能核对收录区块和确认数，但无法显示发送方或费用。未确认交易请到普通节点的管理控制台查看。

交易详情分开显示收录情况、执行结果和执行证据。`vmstate` 为 `HALT` 表示应用执行正常结束，`FAULT` 表示执行出错。判断资产到账还应核对合约、转账事件和收款方。

普通节点和私网成员共用[交易回执](EXCHANGE_DEPLOYMENT.md)的账本核对逻辑。私网只读取固定的本机路径，回执响应上限为 8 KiB。完整记录包含终态时可直接显示账本结果。对于 Huyao 前没有终态的旧交易和只保留交易哈希的记录，只有能确认唯一应用执行结果的日志才可补充终态。没有终态时 `vmstate` 为 `null`。只有历史索引时仍会显示收录高度和确认数，无区块哈希时禁用对应的跳转。

`execution_evidence` 说明两处记录是否一致。`consistent` 表示账本和日志一致，`ledger_only` 或 `log_only` 表示只有一处提供终态，`unknown` 表示两处均无结果。遇到 `conflict`、`invalid_ledger` 或 `ambiguous_log` 时，页面提示复核，即使有 `HALT` 也不宜据此入账。页面刷新时会更新补齐的日志和证据，同一高度也会更新。

普通节点从本机账本读取，无需对外开放 RPC。私网从已核对网络号、共同高度哈希且处于最高观测高度的成员中选择数据源。每次读取都会复核采样高度对应的哈希，区块列表和交易确认数以同一次采样为准。刚上链的记录可能要等下一次采样才会显示。没有可用成员、采样过期或读取期间发生成员切换时，可能返回服务不可用，稍后可重新查询。浏览器没有代理任意 RPC、钱包、签名或管理员接口，单进程限制同时 4 次查询，每秒最多 16 次。

在私网管理端，`/readyz` 反映能否确认出块。普通 N3 节点管理端的同一路径只检查采样是否新鲜。四节点只剩两个成员时无法继续出块，有可核对的成员仍可浏览已提交历史。全部停止后浏览器首页仍能打开，数据查询返回 HTTP 503。恢复后可在原页面继续查看。前台页面在每次读取完成约 5 秒后重新查询当前页，暂停或切到后台时停止自动刷新。同一端口换成其他网络后，即使高度相同也会更新网络号和记录。

| 查询 | 返回结果 |
| --- | --- |
| `/chain/blocks/{height}` | 从指定高度与本次观测链尖中较低者往回取最多 8 块。下一页使用末条记录的高度减一，到 0 停止 |
| `/chain/blocks/latest` | 返回最新一页。响应的 `height` 是本次查询采用的链尖高度 |
| `/chain/lookup/{id}` | 按高度或 64 个十六进制字符的哈希查询。哈希可带 `0x` 或 `0X`。返回 `block`、`transaction` 或 `missing`，在本次账本视图中未找到时 `data` 为 `null` |
| HTTP 400、429、503 | 分别表示查询格式错误、查询繁忙和账本暂不可用。429 可按 `Retry-After` 重试，503 时先核对成员状态 |

查询刚入块的交易时，子节点的回执可能领先私网管理器一到两次采样。浏览器和 `neo_get_transaction_status` 会等候最多三秒，再按新的已核对高度复读一次。交易收录在第 8 块、管理器从第 7 块更新到第 9 块时，返回两次确认，即使子节点已经到第 10 块。管理进程修订号变化、回执冲突或无法核对区块哈希时，浏览器返回 503，Agent 报告 `unavailable`。请先核对私网状态，避免重复发送交易。

## 重跑验收

以下验收脚本、测试夹具和工作流仅随源码提供。请使用与节点版本匹配的源码，以下路径均相对仓库根目录。准备好 Rust、MDBX 的构建依赖和 Python 3.11 及以上版本后，任选一条命令。无需安装 Python 第三方包。

```powershell
./scripts/verify-local.ps1 roles
```

```sh
bash scripts/verify-local.sh roles
```

两个入口共用 `scripts/verify_roles.py`，也可直接运行 `python3 scripts/verify_roles.py`。使用 `verify-local` 时请确认输出中有 `roles passed`。缺少工具时入口可能显示 `skipped` 并正常退出，此时验收尚未运行。

请保持 Python 断言开启。在 Linux 上分步验收时，先执行 `python3 -B scripts/verify_roles.py --stage /tmp/neo-programs`。脚本会新建该目录并复制 `neo-node` 和 `devnet_smoke`，请选用尚不存在的目录。再运行 `python3 -B scripts/verify_roles.py --prepared /tmp/neo-programs --group network`。也可将两个程序一起移到其他目录，保留执行权限并相应调整 `--prepared` 路径。

脚本使用锁定依赖和 `mdbx,admin,ai-diagnostics,mcp` 编译一次，从 Cargo 输出定位本次的节点与测试程序。首次准备工具链和依赖可能需要联网。依赖已缓存时可设 `CARGO_NET_OFFLINE=true`，需要限制编译并发时可设 `CARGO_BUILD_JOBS=4`。

脚本先核对 `neo-node/tests/devnet_smoke.rs` 注册的 15 项 Rust 私网测试与分组清单，再串行运行所选测试。下表前三组包含这些 Rust 测试，`recovery` 由 Python 单独驱动。手动审批测试会等待真实动态验证码周期。

- `neo-node/tests/devnet/committee.rs` 让一名留任验证人离线，另外三人必须全部签名。投票和撤票后逐块核对 `NextConsensus` 与见证，确认换届块仍由上届验证人签名，新一届从下一块起接手。两次交接结束后离线成员重新加入。
- `neo-node/tests/devnet/interval.rs` 用四席委员会的三方签名把间隔从 2 秒调到 20 秒。在共同区块年龄超过原来的 12 秒窗口后，核对四个成员报告的间隔、管理台状态和 `/readyz`，再调回 2 秒并确认继续出块。
- `neo-node/tests/devnet/exchange/indexed.rs` 用签名的 NCSP v4 快照恢复归档和交易所节点。关闭出块和状态根签名节点后，离线重启接收端，复核交易回执、余额、历史记录及归档状态证明。
- `neo-node/tests/devnet/exchange/indexed/stage.rs` 是同一测试的一部分。它用 `ncsp stage` 将快照预装到共识节点的空库，核对落盘记录，确认没有启动签名或监听，并检查摘要错误、历史要求不满足、目标占用和重复预装时的拒绝行为。
- `neo-node/tests/devnet/operator.rs` 使用本机模拟服务，核对模型建议授权前后和撤销后的行为，无需配置模型或 API 密钥。
- `scripts/test_node_system.py` 检查服务计划与运行中的系统集成报告，不注册系统服务。`scripts/test_agent.py` 使用临时令牌核对独立监听、HTTP 与 stdio 调用、就绪探针暂停和恢复、Web 侧撤销与重新授权。
- `scripts/test_autoupgrade.py` 使用节点程序的临时副本，核对手动升级计划优先于自动检查。Linux 还检查新版本启动失败时的回滚和 systemd 通知转发。测试不下载发布包。
- `scripts/test_admin_console.py` 覆盖 Web 和浏览器开关的四种组合、登录、访问策略和签名账户选择。加 `--check-busy-ports` 后还会用临时 MDBX 目录检查 `sync-status`，确认端口占用导致启动失败、释放端口后重启、正常退出分别报告 `failed`、`running`、`stopped`。
- `scripts/test_devnet_explorer.py` 停掉四席中的两席，核对同高度、同视图的两份本地进度。至少一席报告本机换视图请求及对应票数即可。若两席均未请求换视图，则要求双方都持续观察到本高度的未决提交记录，时间至少六秒且不少于两个出块间隔，监控采样时钟也必须推进。测试还会恢复成员并复核原有历史。

也可直接使用本文开头构建的 `target/release/neo-node` 运行两项监听检查。若只运行过 `verify-local` 的 `roles` 验收，默认构建目录为 `target/debug`。Windows 请使用对应的 `neo-node.exe` 路径，并按安装方式将 `python3` 换为 `python` 或 `py -3`。

第一项检查普通节点。第二项复用同一张临时四节点私网，依次验证两个开关均关闭、仅启用 `--web`、同时启用、仅启用 `--explorer`，并核对成员切换、跨页哈希、端口占用、低于门槛时的历史查询和恢复后的只读访问。

```sh
python3 -B scripts/test_admin_console.py target/release/neo-node --check-busy-ports
python3 -B scripts/test_devnet_explorer.py target/release/neo-node --agent
```

本地 `roles` 验收不自动运行页面测试。可使用 Node.js 内置测试运行器（已在 Node.js 24 验证），在内存中检查管理台切页时的编辑保护、会话变化，以及浏览器同端口换网和前后台切换。无需安装 npm 包。

```sh
node --test scripts/test_admin_refresh.mjs scripts/test_explorer_refresh.mjs
```

GitHub Actions 的 `Private network acceptance` 工作流由 `.github/workflows/private-network.yml` 定义，只接受手动调度。构建作业先检查页面刷新、私网进度、监听端口、Agent、升级和 Docker 入口，再编译两份程序、验证生成的 systemd 服务计划，并保留程序一天。随后在只允许回环通信的独立容器内并行验收以下四组，组内各私网按顺序运行。这四项作业各限时 15 分钟。测试只使用临时生成的身份，不读取线上密钥或上传测试数据。该流程不覆盖公共网络或真实模型。

| 分组 | Rust 集成测试数 | 验收范围 |
| --- | ---: | --- |
| `network` | 3 | 单、四、七节点出块，委员会调整及恢复出块间隔，成员切换，独立候选人从单个锚点重连，浏览器分页及失败恢复 |
| `roles` | 6 | 单席和四席候选人交接、Oracle 指定和回调、状态根签名与多签门槛 |
| `operations` | 6 | 交易所重启与重播、快照预装与恢复、Webhook 通知、交易审核、人工转账审批、多账户绑定、Agent、升级、系统集成与独立服务开关 |
| `recovery` | 0 | 两个 Python 驱动的 Rust 节点进程演练，覆盖单席自动拉起、四席失去法定人数及重入 |

本地默认串行运行全部四组。单独复核时可运行 `python3 scripts/verify_roles.py --group network` 等命令。

同一工作流还并行执行[独立的 NeoFS 存储验收](NODE_ROLES.md#neofs-storage)，限时 35 分钟。作业对照[官方 v0.59.0 发布清单](https://github.com/nspcc-dev/neofs-node/releases/expanded_assets/v0.59.0)中固定的四个 SHA-256 值核对程序，再在无外网的容器中创建临时 FS 链，分别测试不开管理入口的单节点、只开 Agent 的单节点，以及 Web 和 Agent 同时启用的双副本存储。

### 自动拉起和共识恢复

`recovery` 组运行两项真实进程演练。在 Linux 上需要支持 pidfd，在 Windows 上需要对自己启动的进程有查询和停止权限。使用独立临时网络和测试密钥，无需指定数据目录。单席演练会核对进程身份后中断测试子进程，检查重启次数、原链区块和签名水位。四席演练按 4、3、2、3、4 席在线的顺序停机和重入，验证只有两席时无法出块，恢复到三席后继续在同一条链上出块。`--prepared-minority` 要求确实观察到两份准备、零提交和两张换视图票。全量 `verify_roles.py` 也会运行恢复组，其他平台的进程中断测试可能跳过。

```sh
python3 -B scripts/test_consensus_recovery.py --binary target/release/neo-node --require-injection
python3 -B scripts/test_consensus_quorum.py --binary target/release/neo-node --prepared-minority
```

### 与官方 C# 验证人共同出块

本地跨客户端验收需要 .NET 10 SDK 和从源码构建的 Neo v3.11.6 参考程序。构建和运行命令见源码 `tools/parity-oracle/README.md` 的「Live dBFT interoperability」一节。`scripts/verify_roles.py` 不依赖 .NET，也不运行这组测试。

默认模式在临时私网上只生成 v0 区块。四席运行两名 Rust 验证人与一名 C# 验证人，七席运行四名 Rust 验证人与一名 C# 验证人，恰好达到签名门槛。验收核对完整区块、主节点轮换、测试 GAS 转账执行结果与余额。

手动工作流的 `mixed` 作业将以下两种模式分开并行验收。每种模式限时 30 分钟，在禁用外部网络的容器中依次运行四席和七席测试。两个选项只供 C# 验收程序使用。

- `--rejoin` 保持 C# 的 P2P 连接，推迟启动其共识插件。Rust 成员先进入视图 1，再退出一席。剩余成员缺一票、没有提交，且都要求换视图。C# 启动签名后必须复核 Rust 返回的换视图证据，首块只能在视图 2 或更高视图提交。随后核对四席链前 5 块和七席链前 8 块，确认第一笔转账只执行一次。
- `--iara` 用委员会多签安排升级。程序检查激活前一块、首个 v1 区块以及后续省略验证脚本的区块。重启一名 Rust 成员后，程序核对原有区块哈希，提交第二笔测试转账，并在所有在线成员比对交易结果和最终余额。
