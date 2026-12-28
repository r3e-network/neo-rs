# Web admin console

[English overview](#overview) · [Access policy](#access-policy-and-two-step-verification)
· [Configuration](#configuration-editing) · [Signing](#manual-transfer-approval) · [Council](#council-governance)
· [Mempool](#mempool-review) · [Backup](#storage-backup)
· [Devnet](#devnet-supervision) · [NeoFS](#neofs-monitoring) · [API](#api)

## 中文上手

**管理节点用 `--web`，浏览区块用 `--explorer`，外部程序用 [`--agent`](AGENT_GUIDE.md)。** N3 节点和本机私网可分别或同时启用这三项。Agent 须提供专用的 `--agent-token-file`，可以独立于 Web 运行。
NeoFS 存储节点的 [Web 页](#neofs-monitoring)仅提供存储监控和访问安全，Agent 只提供状态查询，不支持区块浏览器。
只填端口、令牌、环境变量或节点配置，都不会自动开启这三个监听。

启动 N3 节点并开启 `--web` 后，导入期间也可以登录。概览会显示同步类型、下载量、当前校验或恢复阶段、速度和可估计的剩余时间。此时只有登录、退出和只读进度可用，Web 端口的 `/readyz` 返回 503。节点初始化后会自动进入完整管理台，登录会话仍有效。没开 Web 时用 [`neo-node sync-status`](fast-sync.md#observe-sync-progress) 或终端日志查看进度。

在仓库根目录构建后，将 `target/release` 加入 `PATH`，或使用二进制的完整路径。
Windows 使用 `neo-node.exe`。先用独立的开发目录试用，避免覆盖现有配置。

```sh
cargo build --release --locked -p neo-node
neo-node init --role dev --output lab/node.toml
neo-node --config lab/node.toml --web --check-config
neo-node --config lab/node.toml --web
```

默认构建包含 `mdbx`、`admin` 和 `mcp`。如果 `neo-node --help` 没有 `--web`，请检查正在执行的二进制和构建选项。
`--check-config` 会退出，最后一条命令才启动服务。以下单节点操作按当前角色和编译功能开放。

此例的默认策略文件为 `lab/node.admin.json`。已有节点请沿用工作目录、网络、原配置和存储路径。首次添加或更换 `--config` 前，先确认[原策略路径](#enabling)，在预检和重启参数中用 `--admin-policy-file` 指向它。节点不会自动迁移验证器绑定或 Agent 授权。

1. 访问 <http://127.0.0.1:49340/>，在登录页输入管理令牌。直接用回环地址且未指定固定令牌时，
   交互终端只显示一次临时令牌。重定向标准错误时只输出临时令牌文件路径。临时令牌在本次运行中可重复登录。
   服务部署建议指定 [`--admin-token-file`](#authentication)。管理令牌、RPC 凭据、钱包密码分别管理。
   在 Unix 上将固定令牌和钱包密码文件设为仅所有者可读写（`0600`）。
2. 在 **访问安全 → 登录策略** 确认当前来源，再设置仅本机访问、IP 白名单或黑名单、
   每秒请求数、突发额度、失败封禁、会话时长与数量。每行一个地址或 CIDR，
   拒绝规则优先。**会话与封禁** 可撤销会话、解除临时封禁。
   同时启用 Agent 时，两端共享 IP 规则、限流和临时封禁。Agent 的来源固定为 `127.0.0.1`，需要允许此地址。远程可用 [SSH 隧道](#ssh-tunnel)，控制台不会修改主机的 SSH 服务。
3. 在 **访问安全 → 二次验证** 重新输入管理令牌，扫描本地生成的二维码并在
   5 分钟内验证。绑定后，登录和敏感操作需要新的动态验证码，旧的纯令牌脚本停止工作。
   策略文件含验证器密钥，需要限制读写权限并保护备份。绑定后即使解绑，令牌自动化也不会自行恢复。
   **外部 Agent 权限上限** 可单独暂停 [Agent 接入](AGENT_GUIDE.md#agent-policy)。绑定验证器后，原有两档会显示 **按启动配置（已暂停）** 或 **只读令牌（已暂停）**。
   若需保留监控，首次授权时用 `--web --agent --agent-token-file PATH` 启动同一节点。绑定验证器后选择 **授权只读监控**，点击 **保存策略**，用管理令牌和新验证码确认。
   此时仅专用只读令牌可访问 Agent，控制令牌和 Web 自动化脚本仍不可用。选择 **暂停全部 Agent 访问** 或解绑验证器可撤销这项授权。
   仓库会从 Git 和 Docker 构建上下文排除常见的 `*.admin.json` 和测试网钱包路径。自定义文件名和已纳入版本控制的文件可能不受保护。将令牌、策略、钱包、密码与备份放在源码和镜像构建目录以外。
4. 在 **节点概览** 查看区块、区块头、连接、交易池和历史曲线。
   在 **系统集成** 查看本次启动的服务、节点就绪评估、托管环境和升级记录。
   探针地址指向节点主机。页面不会从浏览器尝试连接，也不会修改宿主服务。
   复制命令后请替换示例名称、目录和文件占位符，按[系统集成指南](SYSTEM_INTEGRATION.md)核对实际服务。
   在 **角色与服务** 区分当前身份、链上资格和下次启动的服务配置。运行状态过期时请先刷新，再核对签名高度。
   **节点配置** 显示磁盘上的脱敏 TOML。预览与保存会计入当前启动参数的覆盖值，
   校验网络、角色和签名设置。预览不写文件，也不解锁钱包。
   常规编辑器只能修改已有且可写的字段。缺少连接或交易容量上限时，可在 **角色与服务 → P2P / 交易池 → 设置** 添加。
   保存后刷新 **角色与服务**，对照 **本次启动** 和 **下次启动预览**。由命令行或环境变量固定的表单项会标明来源。主机修改文件后请手动刷新再编辑。
   单独改注释、改被启动参数覆盖的值或改其他配置时，可能只提示文件已修改。如果角色仅在文件中指定，删掉它会改变下次启动的身份。此时请先在主机恢复配置，或按计划更换身份后重新启动。
   节点配置在重启后生效，访问策略、对等节点封禁和交易池操作即时生效。
5. 在 **密钥与签名** 新建 NEP-6 钱包或导入加密 NEP-2，检查公钥后绑定到节点。
   要核对委员会交易，可按[治理指南](COUNCIL.md)用 **只读解析**，无需钱包。也可在同一节点通过[只读 Agent](COUNCIL.md#council-agent)复核。要补签时，在 **钱包与账户** 检查并绑定专用 NEP-6 文件，选择 **签名器 → 配置签名器 → 委员会交易**，指定一个账户和正数费用上限。向导可写入首次选择的 `role_public_key`，不会覆盖冲突身份。使用固定管理令牌和原策略文件，以 `--web --admin-signing` 重启。启动时不要传钱包密码。登录后绑定验证器并启用 **允许手动签名**。

   其他需要启动时解锁的角色绑定后，在节点主机提供钱包密码。普通 `full` 和 `dev` 的 `--check-config` 通过也不代表密码已提供或钱包已打开。
   只有 RPC 或其他服务实际使用钱包时，**节点钱包** 才会显示已加载的账户。单独启动管理台不会触发解锁。交易所和只读 RPC 角色不提供这些钱包操作。
   人工转账需要[专用签名配置](#manual-transfer-approval)。在独立的 `full` 或 `dev` 节点绑定钱包后，
   在同一页先 **检查钱包**，然后切换到 **签名器 → 配置签名器**，选择要使用的账户。
   多账户钱包需要明确选择。未检查或账户数超过 50 时，填写完整的小写脚本哈希（`0x` 后接 40 个十六进制字符）。
   核对脚本哈希及可见的地址和公钥，签名用途只选择 **普通交易**，设置正数费用上限。
   用固定管理令牌文件、钱包密码文件、原访问策略文件和 `--web --admin-signing` 重启。
   回到 **密钥与签名 → 签名器 → 本地签名账户** 核对用途、地址和脚本哈希。该表只展示当前进程的本地 NEP-6 绑定。账户仍可能锁定，新保存的配置重启后才显示在这里。
   在 **访问安全 → 二次验证** 沿用已绑定的验证器，未绑定时先绑定。勾选 **允许手动签名**，
   重新输入管理令牌和下一组验证码并保存策略。以后若省略 `--admin-signing` 启动，
   手动签名不可用。此时保存访问策略会提示撤销原许可，确认前可以取消。
   上面的独立 `dev` 示例适合演练配置。实际审批需要节点同步目标链，账户有足够的转账余额和手续费 GAS。
   新建钱包需要先在目标链上收款并等待确认。在 **密钥与签名 → 签名审批**
   粘贴外部生成的同一网络的未签名 N3 原生 NEO 或 GAS 转账上下文，核对网络、收款地址、金额、费用和交易哈希后，
   每笔用钱包密码和新验证码确认。控制台返回签名结果，不广播交易。
   个人转账和委员会补签都会在审批时重查交易。单纯新增区块不使预览失效。若收款方是否为合约、委员会名单、参数现值或试运行消耗等核对项发生变化，需重新预览。
   dBFT、Oracle 与状态根的协议签名有独立的准入规则，不受人工转账审批开关控制。
   `--role council --web` 另有 **委员会治理** 入口。默认的 **手动交易** 接受十六进制或 Base64 交易体、标准 N3 交易 JSON 和多签上下文 JSON。也可在公共主网或测试网选择 **Neo3Scan → 加载提案 → 查看详情**。
   **只读解析** 和签名用的 **预览交易** 都会对照已提交高度 H 的委员会与参数，按 H+1 模拟执行。新解析会替换同一会话的旧预览。
   先核对交易哈希、网络和调用参数，再决定是否用本人账户补签。站点提交需要签名后单独确认，管理台不会广播交易。详见[会话与接口](#review-and-approval-identifiers)。
   委员会签名后在 **上次本机签名** 点 **查本机交易结果**，只访问本机。站点提案另有 **查询 Neo3Scan 进度**，会向该站点查询提案状态和签名数。站点进度、个人签名的收录和交易执行需分别核实。
6. 出块异常时先检查采样时间、区块头差距、对等节点和共识状态。进入 **交易池 → 需关注**，
   按交易哈希或发送方定位，核对费用、有效高度、签名范围和脚本摘要。符合条件时可用 **本地试运行** 检查 VM 结果和消耗。
   如果本机试运行超时，结果未定。请核对节点负载、剩余有效高度和费用限制，避免仅凭超时暂扣或放行。
   普通 N3 节点可在 **交易池** 搜索完整交易哈希，点 **查本机交易结果**。若正在查看 **见证超时**，先记下交易哈希，切回普通列表再输入。见证摘要不能查询交易结果。交易已离池也能查，无需启动浏览器服务或 RPC。
   只输入哈希不会查询账本。查到已入块后，还要核对执行状态与实际转账或治理结果。若显示 **NCSP 精简历史**，原始见证可能缺失。交易哈希不能证明某一签名已被收录。见[本机交易查询](#check-a-local-transaction)。
   发送方上限显示采样时实际生效的限制。诊断摘要分别列出共识判定与同步情况，同步已追平仍需检查席位和轮次。
   填写原因并选择 **暂扣时长**，可设为 **至交易到期**。点击 **暂扣交易** 核对并确认。已有提案隔离的交易也可以直接暂扣。
   要放行，选 **解除暂扣并复验**，再核对入池结果。未到期的自动隔离仍有效。
   **重新验证** 只适用于池内待验证交易。如果提案隔离仍有效，先单独核实原因。只有确认应恢复提案资格时才选择 **解除自动隔离**。
   处置只影响本节点，无法强制打包。状态变化后点 **重新读取** 会清空草稿。
   暂扣到期或节点重启会清除暂扣，不会自动重提。详见[交易处置结果](#mempool-review)。
   **交易池** 列表下方显示本进程的见证线程占用。应用模拟使用独立线程，首次使用后另起一行显示。超期未完成的任务仍占线程，累计暂缓次数也包括同一任务执行期间的重复请求。请分别比较两组连续采样，勿据此认定某笔交易超时。
   **交易池 → 见证超时** 单列本机隔离的签名版本。首次入池验证超时后，原任务结束即可重试。同一版本在 60 秒内再次超时，或入池等待结束至少 5 秒后维护轮询仍发现原任务在执行，都会隔离 60 秒。启动偏晚而返回繁忙不累计超时，实际卡住的任务仍会被观察。池内复验或提案验证耗尽完整单笔预算时可直接隔离。
   核对交易哈希、见证摘要、阶段和隔离编号，填写原因，选择 **解除见证隔离** 或 **延长本机隔离至 15 分钟** 并确认。已绑定验证器时需输入新验证码。
   每条记录只能延长一次，从批准时起算。本机同时最多保留 128 条人工延长记录，同一交易哈希最多 3 条。隔离到期或重启即清。
   超时不能判定交易无效。解除后不自动重提，后续提交仍须正常验证。对这类记录，Agent 只能查[见证超时计数](#witness-timeouts)。
   **委员会待核** 是筛选提示。在详情中点 **解析委员会交易**，由本机复核当前委员、完整签名和试运行结果。
   交易所等角色也能这样审阅，不能从交易池补签。外部 Agent 可用[只读工具](AGENT_GUIDE.md#council-review)核对同一笔交易。
7. 如需 [AI 交易分析](#optional-ai-review)，构建时添加 `--features ai-diagnostics`，
   先确认可将诊断数据发送给所选提供方，诊断服务也可独立调用已配置的模型。
   在 **AI 助手 → 诊断设置** 启用诊断和 **记录审计事件**。无凭据的 Ollama 可直接填写模型和服务地址，保存并重启。
   使用凭据时，在主机上一次填好 `[diagnostics.model_provider]` 的 `kind`、`endpoint`、`model`、`credential_env` 和
   `[diagnostics.model_provider.limits]` 子表。把凭据放进对应的环境变量，重启节点。此时 Web 中服务地址只读。
   `--autopilot` 会强制启用诊断并关闭只观察模式。仅需建议时请保留 **只观察**，移除该参数后重启。
   **模型已配置** 仅表示配置生效。在 **访问安全 → 二次验证** 勾选 **允许 AI 分析交易** 并保存策略，
   从交易详情点 **请求 AI 分析**。需要核对治理变更时，在 **解析委员会交易**、**只读解析** 或 **预览交易** 的结果中点 **AI 治理解读**。这项授权同时控制两种逐笔解读，不控制后台诊断或签名。
   如要保留本地诊断并停止模型调用，可在诊断设置勾选 **移除模型提供方**，确认保存并重启。
   使用主机凭据的提供方需在主机端移除。**立即诊断** 按当前服务状态开放，不受尚未重启的配置影响。
   模型只能从适用的检查项中选择优先顺序，解释由本机提供。治理交易只发送筛选后的类别、变化幅度分档、指定节点数、签名进度、剩余区块和费用余量标记。模型不能批准、补签或提交交易。
8. 持久化节点可从 **节点概览 → 存储与备份** 发起备份。在主机上预先创建备份目录，
   启动时添加 `--admin-backup-root /backups`，每次选择一个尚不存在的子目录。
   备份目标不能和在线数据库目录重叠。完成后[验证备份](#storage-backup)。

`dev` 是内存节点，单独启动不会自动出块。要运行带验证人的本地测试网，
任选下面一条命令。`--web` 打开整个测试网的管理页，`--explorer` 打开独立的
[只读浏览器](http://127.0.0.1:49341/)。详见[私网操作](DEVNET.md)和[角色说明](NODE_ROLES.md)。

```sh
neo-node devnet --nodes 1 --explorer
neo-node devnet --nodes 4 --web --explorer
neo-node devnet --nodes 7 --web
```

带 `--web` 启动私网后，在 **测试网管理** 查看各节点高度、区块哈希和共识状态。
可以启停或重启本次启动的成员。操作可能导致验证人不足时，需再次确认。
全部停止后管理页仍然保留，可恢复出块。私网管理页不提供单节点钱包、配置及交易池操作。

在单节点的 **角色与服务** 或私网的 **测试网管理 → 详情** 查看[本轮共识进度](DEVNET.md#round-progress)。当选并在该高度参与签名后才有本机票数。**本高度已观察席位** 包含本机和本高度已收到过共识消息的其他席位，无法据此确认对方此刻仍在线。候选人的链上投票另列。普通节点的公开健康接口不返回本机投票进度，受管私网成员仅通过回环健康接口将其提供给管理进程。

### 选择身份与候选人待命

`neo-node roles` 列出角色。`--show-role` 用于预览身份和服务设置，请与 `--check-config` 分开执行。
切换部署角色需在主机操作。交易所与只读 RPC 还需单独的 RPC 凭据。

完成 [NCSP 快照导入](fast-sync.md#restore-role-indexes-with-ncsp-v4) 后，可在 **角色与服务 → NCSP 导入时的历史范围** 核对精简历史截止高度、回执范围与转账保留限制。没有该面板时来源未知。当前可查范围仍需结合索引进度和实际查询判断。页面还会列出 NEP-17 与 NEP-11 开关、已核对的持有人余额条目和状态读取记录的持久化设置。展开 **链上锚点与原包摘要**，复制 v4 [原包 SHA-256](fast-sync.md#pin-the-approved-v4-file) 与离线批准的文件比对。对应 API 字段是 `GET /api/roles` 中可选的 `snapshot_history.source.package_sha256`。

使用[本地导入策略](SYSTEM_INTEGRATION.md#ncsp-service-policy)时，**导入时的校验** 显示 `snapshot_history.source.assurance`。先看 **状态根依据** 和 **状态验证人见证**。选用固定检查点时，即使两个不同 RPC 主机给出一致结果，也可能没有见证。要核实导入后收到的签名，请在启用 StateService 的 RPC 节点查询该高度的 `getstateroot(H)`。

**已比对索引** 只列与策略摘要相符的原包索引。若有合约状态证明，可核对行数、分片数并复制程序验证键和验证器 SHA-256。该证明不覆盖主链归属、交易回执或转账历史。未显示校验信息时，请勿推断导入时采用的策略。

同一面板可复制原包中应用日志、代币索引、状态读取记录的 `名称=摘要`。要[比对独立重放结果](NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes)，从独立参考节点取得这些值，在待验包上逐项传给 `neo-node ncsp inspect --expect-index`。对应字段是 `snapshot_history.source.indexes`，行数包含索引元数据。原包可能包含本机未启用的索引。旧版导入记录可能不显示这些值。

若 v4 同时恢复了 StateReads，**连续读取记录区间** 显示截至导入高度的最后一段连续记录，首尾都计入。**已记录块数 / 区间数** 统计全部区间，包括已记录为空的读取集。多段表示早期有缺口。未显示区间时，不能凭持久化开关推断覆盖范围。导入前可在主机上用[目标配置预检](CLI_USAGE.md#choose-an-ncsp-package)核对要求。

以下候选人示例在启动时连接主网。使用公共测试网时，预览、预检和启动都加上 `--network testnet`，
并使用测试网专用的目录和身份。

```sh
neo-node init --role candidate --output candidate/node.toml
neo-node --config candidate/node.toml --show-role
neo-node --config candidate/node.toml --web
```

1. 在 **角色与服务 → 候选人身份 → 配置观察模式** 填写以 `02` 或 `03` 开头的 66 位十六进制公钥，保存后重启。
   如果用 `--role-public-key` 固定了身份，页面不能改成另一把公钥。仅观察时即使当选也不会签名。
2. 确需自动接班时，选择 **去绑定待命钱包**，用 **绑定到节点** 确认匹配账户和待命设置。
   在主机准备权限受限的独立密码文件，用下面的命令预检并重启。不要同时运行两个使用这把密钥的签名实例。

```sh
neo-node --config candidate/node.toml --wallet-password-file candidate/wallet.password --web --check-config
neo-node --config candidate/node.toml --wallet-password-file candidate/wallet.password --web
```

待命节点同步且符合下一高度的验证人资格后才参与共识，失去资格后回到待命。

如果重启时一直显示“等待下一轮”，请在**角色与服务**或**系统集成**查看初次同步提示。出现 `1 / 2` 表示共识任务此时只看到 1 个同伴，至少需要 2 个。核对配置中的 P2P 端口和运行中的同伴，等待自动重试。高度改变或采样过期后，页面会移除旧提示。

启用 dBFT 的 `consensus` 和 `candidate` 节点可在 **角色与服务 → 共识服务** 配置 **自动恢复 dBFT**，默认开启，保存后重启生效。关闭后仍监控心跳。停用 dBFT 会清除此偏好。
**共识恢复** 显示本进程的心跳、上报高度、重连、恢复请求和任务重启次数。仅因同伴不足或高度停滞不会重启共识任务。恢复后请核对是否连续出块及下一高度的签名身份。

切回观察模式前先确认其余验证人能继续出块。若启动参数显式加载钱包，观察模式无法通过校验，
需在主机上同步撤销覆盖。观察设置重启后才生效，钱包和恢复记录会保留。
详见[候选人待命](NODE_ROLES.md#候选人何时开始签名)和[提案超时处理](NODE_ROLES.md#proposal-witness)。

### 更换本地交易签名账户

普通 `full` 或 `dev` 节点使用本地 NEP-6 签名器时，如果只是迁移文件，新钱包保留所有已启用的签名账户即可重新绑定。
更换账户前，先单独备份配置和钱包。每次保存都会替换上一份 `.bak`。

1. 在 **角色与服务 → 签名服务** 关闭服务并保存。这一步只改下次启动配置，当前进程仍使用原账户。
2. 在 **密钥与签名 → 钱包与账户** 检查并绑定新钱包。直接重新启用原签名器时，系统会核对账户、公钥与文件锁定标记。
3. 在 **签名器 → 配置签名器** 确认替换本地配置，核对新账户、用途与费用上限。签名记录路径应填写文件名，例如 `./data/signer-state.jsonl`，父目录可以尚未创建。
4. 更新主机上的启动密码，完成上述步骤后再重启并核对钱包和签名器。使用 `--admin-signing` 的专用节点需要在主机上协调更换钱包和签名配置。

<a id="consensus-wallet"></a>
### 更换共识钱包与切换签名授权

1. 使用 `--config` 和 `--web` 启动。若用 `--wallet`、HSM 或 TEE 启动参数指定钱包，
   页面不提供绑定和配置签名器。单独用 `--wallet-password-file` 提供密码不影响这两个操作。
2. 在 **密钥与签名 → 钱包与账户** 检查新钱包，再选 **绑定到节点**。
   已指定公钥时，钱包须包含对应的可解锁标准单签账户。仅观察账户或文件中标记为锁定的账户不能用于签名。
3. 对未指定 `role_public_key`、使用本地钱包的 `--role consensus`，控制台按当前验证人顺序和授权核对新旧身份。
   即使新钱包保留了原账户，多一个排序更靠前的可签名验证人也可能改变席位。
   快速同步中、区块头领先、无法确认当前席位或将换成另一身份时，控制台拒绝保存。
4. 这种未指定公钥的部署不能从 **角色与服务 → 签名服务** 直接开关带共识授权的服务。
   要调整本地模板的授权，到 **密钥与签名 → 签名器 → 配置签名器** 重新核验已绑定的钱包。
   要直接切换服务或换用另一身份，在主机上一并核对 `role_public_key`、钱包和签名器绑定。

保存后用实际启动参数执行 `--check-config`，重启后在 **角色与服务** 核对运行状态与签名高度。
未指定公钥时，个人席位可能显示为“—”。保存时的席位检查只反映当时的链上名单，不能保证重启时仍当选。
专用远程 dBFT 签名器在主机上管理。

<a id="neofs-monitoring"></a>
### 首次配置 NeoFS 存储监控

先在主机安装配套的 `neofs-node`，放在 `neo-node` 旁边或传入 `--neofs-binary`。生成一个新目录中的两份配置。

```sh
neo-node init --role neofs --output storage/node.toml
neo-node --config storage/node.toml --show-role
```

编辑 `storage/neofs-storage.toml`，替换 `node.addresses` 和 `fschain.endpoints` 的 `.invalid`
示例，填写对外服务地址、价格和分片路径。按模板放置独立的 `storage/neofs-wallet.json`
并准备受保护的 `storage/wallet.password`。保留 `relay = false`。原生配置里的相对路径从该文件所在目录解析。

```sh
neo-node --config storage/node.toml --neofs-wallet-pass-file storage/wallet.password --web --check-config
neo-node --config storage/node.toml --neofs-wallet-pass-file storage/wallet.password --web
```

按终端提示登录同一管理地址。页面分开显示本机服务健康和 Netmap 成员身份。
本地 Prometheus 提供存储指标，明文回环 gRPC 提供成员状态。若公网接口使用 TLS，可另设仅回环可见的 gRPC 监听器。
成员未知时先核对监听器和采样周期。显示“尚未加入”时，本机返回的成员列表未包含该身份。
存储钱包和分片仍由主机管理，详见[存储节点部署和验收](NODE_ROLES.md#neofs-storage)。

## Overview

The standard `neo-node` build includes the `admin` feature. Axum serves the
embedded HTML, JavaScript and CSS on a separate HTTP/1 listener. The UI
supports Chinese and English and has no npm build or external asset service.

| Command option | Default when enabled | Scope |
| --- | --- | --- |
| `--web` | `http://127.0.0.1:49340/` | Manage a node, supervise a `devnet` or monitor a NeoFS storage node |
| `--explorer` | `http://127.0.0.1:49341/` | Read confirmed blocks and transactions over loopback without a login |
| `--agent --agent-token-file PATH` | `http://127.0.0.1:49342/mcp` | [Local MCP tools](AGENT_GUIDE.md) with separate credentials. Requires the `admin` and `mcp` features |
| None of the above | All three listeners off | The node's own P2P, RPC, health and metrics settings still apply |

The explorer has its own `--explorer-port` and no management routes.
The Agent uses `--agent-port` and works without the Web console. With both
enabled it shares IP policy, rate limits and bans with the console. Its
source address is always `127.0.0.1`.
`--role neofs --web` serves a storage monitor and access policy controls.
Its authenticated `GET /api/neofs` reports local health, shards, object counts
and the local Netmap view. `/readyz` requires a fresh sample, a healthy
service with all configured shards writable and online membership. This
mode has no N3 wallet, transaction, devnet or explorer endpoints.
See the [storage role instructions](NODE_ROLES.md#neofs-storage).

### Startup progress

On a normal N3 boot with `--web`, sign in as soon as the management
listener starts. During bootstrap, `GET /api/overview` reports
`bootstrap=true`, `ready=false` and `snapshot.sync_progress`. Only
session and progress APIs are available. The browser refreshes the
progress display every two seconds. After startup the same listener
accepts the same session on the dashboard. An expired session requires
a new login. An import failure stops startup. Read the
[last local sample](fast-sync.md#observe-sync-progress) and the node log.

The startup view does not enable management for one-shot commands such
as `--import-only` or `ncsp stage`. Leave out `--web` to keep the entire
Web listener off. Neither `--explorer` nor `--agent` enables it.

## Enabling

```sh
cargo build --release --locked -p neo-node
neo-node --config /etc/neo/config.toml --web \
  --admin-token-file /etc/neo/admin.token \
  --admin-policy-file /var/lib/neo/admin.json
```

Prepare the token and a private, writable policy directory before startup.
For a first local run, `neo-node --role dev --web` uses in-memory storage
and needs no token file. Supply `--config` to enable profile edits. A build
with `--no-default-features --features mdbx` omits the console and retains
the explorer. Add `--features ai-diagnostics` to a standard build for the
optional diagnostics worker and model provider.

| Option | Environment | Behavior |
| --- | --- | --- |
| `--web` | None | Only this flag starts the management listener |
| `--admin-port` | `NEO_ADMIN_PORT` | Default `49340`, positive port required |
| `--admin-bind` | `NEO_ADMIN_BIND` | Default `127.0.0.1` |
| `--admin-token-file` | `NEO_ADMIN_TOKEN_FILE` | Private file with one token, preferred for services |
| `--admin-token` | `NEO_ADMIN_TOKEN` | Alternative fixed token, mutually exclusive with the token file |
| `--admin-policy-file` | `NEO_ADMIN_POLICY_FILE` | Access rules, authenticator seed and last accepted time step |
| `--admin-trusted-proxy` | `NEO_ADMIN_TRUSTED_PROXY` | Single IP address of the final proxy hop |
| `--admin-public-origin` | `NEO_ADMIN_PUBLIC_ORIGIN` | Exact HTTPS origin seen by browsers |
| `--admin-backup-root` | `NEO_ADMIN_BACKUP_ROOT` | Existing extra directory for a standalone node's online backups |
| `--admin-signing` | None | Enable reviewed transfers or Council signing according to the node role. Requires `--web` and a dedicated signer |

Access policy storage defaults to the profile path with its extension
replaced by `.admin.json` (`node.toml` → `node.admin.json`). Without a
profile it uses `admin-access.json` under persistent storage when available,
then `neo-admin-<port>.json` in the working directory. A devnet defaults to
`chain/network.admin.json`. Give each instance a stable, separate file.
A missing file starts with default policy and no enrolled authenticator.
An invalid or unreadable file fails startup. Protect it like a credential,
including copies. Do not share it with another process. Use a regular file
of at most 128 KiB with owner-only permissions on Unix. The node must be
able to replace it to record successful authenticator checks.

Adding or changing `--config` can change the default policy path. The node
does not migrate existing authenticator enrollment or Agent permissions.
Use `--admin-policy-file` with the original file path for both
`--check-config` and startup. Keep the same working directory and network.

## Authentication

The console uses a shared operator token. Deployment roles such as
`exchange` and `candidate` describe the node's duties. They do not create
individual administrator accounts.

- A fixed token must be 16–4096 printable ASCII characters without outer
  spaces. Use a randomly generated value. A file is limited to 4096 bytes
  including any final LF or CRLF. On Unix use mode `0600` or stricter
  owner-only access. On Windows restrict access with filesystem ACLs.
  Do not put tokens in shell arguments or URLs.
- On direct loopback without a fixed token the node generates 24 random
  bytes per boot. It displays the hex token once on an interactive stderr.
  With redirected stderr it prints just the path of a temporary file
  retained for the lifetime of the serving task. A restart changes the
  temporary token and clears browser sessions.
- The browser exchanges the token and any required code for an IP-bound
  `HttpOnly`, `SameSite=Strict` cookie scoped to `/api`. The cookie is
  `Secure` with a configured public HTTPS origin. The UI retains language
  and appearance preferences in local storage. It does not save the
  administrator token there.
- Cookies are shared across ports on a hostname. When operating several
  consoles at once use separate browser profiles or distinct approved
  origins to avoid replacing another console's session cookie. Use
  **Sign out** before leaving a shared workstation.

### Access policy and two-step verification

Use **Access security → Login policy** for IP, rate and session limits.
Use **Two-step verification** for automation, Agent and operation permissions.
Review the source address shown in the UI, especially behind a proxy.
A policy that excludes the current source is refused. A successful policy
save or authenticator change revokes other sessions and clears pending
reviews, approvals, submission tickets and enrollments. Changes apply immediately.

| Field | Default | Limits or effect |
| --- | --- | --- |
| `loopback_only` | `false` | Restricts the effective client IP to loopback. The listener still defaults to loopback independently |
| `allowed_ips`, `denied_ips` | `[]` | Up to 128 IPs or canonical CIDRs each. Deny takes precedence. An empty allowlist imposes no extra restriction |
| `requests_per_second`, `burst` | `30`, `60` | 1–10000 per second, burst 1–20000. Applies to API calls including login and polling |
| `failures_before_ban`, `ban_seconds` | `10`, `600` | 4–100 failures, temporary ban for 30–86400 seconds |
| `idle_minutes`, `lifetime_minutes` | `30`, `720` | 1 ≤ idle ≤ lifetime ≤ 1440. Background polling by itself does not refresh idle time |
| `max_sessions` | `8` | 1–64. A new login at capacity evicts the least recently active session |
| `allow_bearer` | `true` | Enables direct Web bearer automation and the ordinary Agent modes only without MFA |
| `agent_access` | `configured` | `configured` uses the provisioned tokens, `read_only` requires the read token, `mfa_read_only` allows approved read access with MFA, `off` suspends both tokens |
| `otp_for_all_changes` | `true` | After enrollment, also require a new code for ordinary changes |
| `allow_signing` | `false` | Requires MFA and the startup signing capability |
| `allow_model_analysis` | `false` | Permits operator-requested mempool and Council advice with a configured provider |

In **Access security → Two-step verification**, re-enter the operator
token, scan the locally generated QR code and verify it within five
minutes. Keep the enrollment secret and access file private. A six-digit
TOTP must advance beyond the last accepted time step, including across
restarts. Keep both clocks synchronized. Wait for the next code after a
successful check, even if the subsequent action failed. Enrollment turns
off direct Web bearer automation and suspends both `configured` and
`read_only` Agent access.

To keep [local Agent monitoring](AGENT_GUIDE.md#agent-policy) with MFA,
start the same process with `--web --agent --agent-token-file PATH`.
After enrolling an authenticator, open **External Agent access** and select
**Allow read-only monitoring** (`mfa_read_only`), then **Save policy**. Confirm
with the operator token and a fresh code. The first grant requires both
listeners. It applies to the dedicated read token, including a replacement
after rotation. A restart with just `--agent` and its token still honors
the same policy file. The control token is blocked even for reads. Direct
Web bearer automation stays disabled. IP rules, rate limits and bans still apply.

The access report's `agent_configured` and `agent_control_configured`
describe startup credentials. A policy update that omits `agent_access`
preserves its previous restriction. Use **Pause Agent access** (`off`) to
deny subsequent requests while leaving the socket bound. In-flight changes
can still finish. Inspect state before retrying. Remove `--agent` and its
options and restart to release the listener. Removing the authenticator
changes an existing `mfa_read_only` grant to `off`, disables manual signing
and leaves Web automation off.

With MFA, login, access changes, wallet and signer actions, RPC credential
rotation, profile writes, transaction review decisions and devnet controls
always need a fresh code. Turning off **Verify every write** only relaxes
the code requirement for ordinary actions such as measuring storage,
starting a backup, changing P2P bans or requesting advice. Logout,
configuration previews and local transaction simulations require CSRF in
browser sessions. Signing consumes a code at approval.

### Brute-force throttling

The API tracks IPv4 addresses individually and groups non-loopback IPv6
clients by `/64` for throttling and temporary bans. The fourth consecutive
failed token attempt starts exponential backoff from 200 ms up to 8 s.
Attempts during backoff are refused before verification. Failures from
32 distinct sources in 60 s trigger an additional 60 s throttle on failed
non-loopback authentication. The source limits still apply to valid users.
Honor `429 Retry-After` before trying again.

The configurable failure counter clears on successful token authentication
or after five minutes without a failure. A temporary ban revokes sessions
from that source. **Sessions & bans** lets an operator revoke a session or
lift a temporary ban. For a persistent deny rule use the IP denylist.
**Security events** lists up to 256 recent login and operation
records in memory. The `neo::admin::audit` log target records operation
results. Preserve deployment logs separately when a durable history is
required.

### SSH tunnel

Keep the console on loopback. On your workstation forward a local port
through an existing SSH account on the node host.

```sh
ssh -N -L 127.0.0.1:49440:127.0.0.1:49340 operator@node.example.org
```

Open `http://127.0.0.1:49440/`. Clients using this tunnel share the
node-side loopback address for rate limits. **Loopback only** governs
the console API and leaves host SSH login rules unchanged.

## Behind a reverse proxy

For any non-loopback bind or trusted proxy, `neo-node` requires a fixed
token, a trusted proxy address and an exact HTTPS origin. Prefer a local
TLS terminator and keep the plain HTTP listener on loopback.

```sh
neo-node --config /etc/neo/config.toml --web \
  --admin-token-file /etc/neo/admin.token \
  --admin-policy-file /var/lib/neo/admin.json \
  --admin-trusted-proxy 127.0.0.1 \
  --admin-public-origin https://admin.example.org
```

- Serve the console at the origin root. Use a single HTTPS origin with
  no path, credentials, query or fragment. Forward the browser's `Origin`
  unchanged. Include a nondefault external port in the configured origin.
- Only the configured proxy IP may call the protected API. The last hop
  must set or append the address it actually observed to `X-Forwarded-For`.
  The rightmost address in the last header is the effective client.
  Missing or invalid addresses yield `403`. Without a configured proxy
  forwarding headers are ignored.
- Restrict access to the upstream listener. The console's HTML, static
  resources and probe endpoints are public at the listener. Avoid logging
  credentials, cookies, authenticator codes and request bodies in the proxy.
- The browser origin check for direct connections accepts `localhost`,
  `127.0.0.1` or `[::1]` with the matching port and a loopback client.
  Use the approved HTTPS origin for remote browser access.

## System integration

On a standalone N3 node, sign in to **System integration**. The page
reads `GET /api/integrations` alongside the normal console snapshot.
The devnet and NeoFS consoles have separate monitoring pages.

- **Runtime** shows the network, role, node supervisor and any service
  manager hints available to this process. Confirm registration, service
  scope and startup policy on the host. The copy buttons offer read-only
  command templates. They use the reported instance name when available
  and fall back to `node`. Verify the name, scope and service account and
  replace path placeholders before running them. See [System integration](SYSTEM_INTEGRATION.md).
- **Services at startup** separates started services from configured
  listeners. Copy loopback URLs for use on the node host. The console
  does not test connectivity, Webhook delivery or Agent authorization.
  See [Access policy](#access-policy-and-two-step-verification) for Agent limits.
- **Node readiness** shows the local evaluation even if there is no
  dedicated HTTP health port. On a health port, `/livez` checks process
  liveness. `/healthz` and `/readyz` evaluate readiness, which can be
  paused for maintenance. On the N3 Web port, `/readyz` returns 503 during
  bootstrap and checks console sample age after startup. Check **Roles & services** for signing
  status and consensus progress before taking a validator offline.
- **Version & upgrades** separates the current checker's availability
  from saved check results. A handoff still needs installation confirmation.
  A rollback file needs verification before use. Inspect the same upgrade
  directory on the host using the [upgrade guide](UPGRADE_GUIDE.md).

## Configuration editing

1. Start with `--config` pointing to a regular TOML file. Under
   **Configuration**, choose a section and compare its fields with the
   masked TOML view. `GET /api/config` returns `configured`, the path, the
   field `tree`, `raw_masked` and an opaque `revision` for an editable file.
   The masked view strips comments and hides recognized secrets. Treat even
   a masked report as private operational data.
2. Edit existing fields marked writable. Keep the original TOML type and
   replace simple arrays as a whole. Use `null` to remove an eligible
   field. The editor refuses duplicate edits, new fields, the secret
   placeholder `********` and edits to protected settings such as file
   paths, network identity, listener bind addresses and credentials.
3. Review the differences in the UI. `POST /api/config/preview` validates
   the proposal. Send the same body to `PUT /api/config` to save.
   If the profile already contains an editable `mempool.max_transactions`
   field, replace the sample revision with the one from the latest read.

```json
{
  "revision": "<current revision>",
  "changes": [
    {"table":"mempool","key":"max_transactions","value":50000}
  ]
}
```

The preview lists the affected keys in `applied` with an empty `backup`
and `restart_required: true`. It leaves both files unchanged. A browser
edit needs the revision. Include it in automated writes and specialized
profile actions as well. If the profile changed, reload and review again.
Revisions are local to the running process.

Preview and save apply the current deployment overrides and run the node's
configuration checks. They reject changes to network magic, the standby
committee or validator count. With `--admin-signing`, preflight reads the
locked NEP-6 wallet to check signer bindings. These checks do not unlock
the wallet or establish election eligibility. The writer preserves TOML
comments where possible and checks for concurrent changes. It replaces
the previous `<profile>.bak` and the live file in separate atomic steps.
A failed save can still refresh the backup. Protect both copies because
they can contain credentials. Check host files, the service environment
and port availability before restarting. After restart, compare live
status with the saved configuration.

Under **Roles & services** compare the active `deployment` and `live`
observations in `GET /api/roles` with the proposed `next_boot` settings.
Each service exposes selected public values in `startup_config` and `config`,
respectively. The form displays fields listed in `overrides` as read only.
`wallet_changed` and `signer_changed` flag changes to the profile wallet
binding and local signing choices. A host-selected wallet takes precedence
(`wallet_pinned`). For a file-backed node, `profile_changed` compares
the current file with the exact bytes loaded at startup, including comments.
An edit to a masked, unrelated or overridden field can change the file
without changing the listed settings. Removing the only source of the
running role invalidates further profile edits until the host restores the
role or starts the intended deployment.

<a id="ncsp-import-history"></a>

**History at NCSP import** shows `snapshot_history` from `GET /api/roles`
when a completed import matches the local network and checkpoint hash.
`ledger_from` is the height of the first retained non-genesis header.
A non-null `compact_through` marks the inclusive end of the compact range,
which can survive a later indexed v4 export.
Check NEP-17 and NEP-11 settings, any observed balances checked at the
cutoff, and read-set persistence separately. Expand **Checkpoint and package
digests** for the chain anchors and any v4 package and signing key fingerprints.
Compare **Package SHA-256** (`snapshot_history.source.package_sha256`)
to the [approved file digest](fast-sync.md#pin-the-approved-v4-file).
The logical `snapshot_id` can survive recompression.

For a v4 import with a [local policy](SYSTEM_INTEGRATION.md#ncsp-service-policy),
**Checks at import** shows `snapshot_history.source.assurance`. Check
**Root authority** and **State validator witness** separately.
A **Pinned checkpoint** can lack a witness even when two distinct RPC hosts agree.
**Matched indexes** lists only the source sections compared with policy
digests. A missing panel leaves those checks unknown.

If **Contract-state proof** reports verified rows, compare the program
verification key and verifier SHA-256 with your approved values. These
checks apply to the imported height. They do not prove chain membership,
transaction receipts or transfer history. To check a signature received
later, inspect `getstateroot(H)` at that height on a StateService RPC node.

For an imported v4 StateReads index, **Continuous read sets** runs from
`snapshot_history.state_reads.coverage.continuous_from` through
`snapshot_history.height`, inclusive. **Recorded blocks / ranges** shows
`covered_blocks` across all completed intervals and their count, `ranges`.
Recorded empty sets count, including genesis when present. Multiple ranges
mean earlier gaps. Missing coverage leaves the range unknown. The
[offline report](CLI_USAGE.md#choose-an-ncsp-package) uses `history.state_reads.coverage`
for the package, including sections the receiver may skip.

Check receipt coverage and transfer limits against your own scan cursor.
Current retention or indexing can narrow the available range. A missing
panel means unknown provenance. Use the [host CLI](fast-sync.md#restore-role-indexes-with-ncsp-v4)
to export or restore a snapshot.

Polling refreshes the runtime status. Refresh the page to load file changes
made elsewhere before editing. `POST /api/roles/configure` accepts selected fields
for `oracle` (including NeoFS client settings), `consensus` (legacy switches
or `dbft`), `state_service`, `rpc`, `p2p`, `mempool`, `signer_service` or
`ai_agent`. These forms can create the corresponding sections. Change the
deployment `--role` on the host. The telemetry form writes Prometheus
`[telemetry.metrics]` settings. Manage the Better Stack token and forwarder
on the host.

For `--role candidate` the observation action takes `role: "candidate"`,
`role_public_key`, `observe_only: true` and a revision. It disables profile
wallet activation, signer service and dBFT for the next boot and preserves
the key files and recovery journals. To enable standby, review the key and
confirm **Attach to node** with a matching wallet. The UI submits
`candidate_standby: true` with the key and revision. Restart with the wallet
credential. Signing depends on synchronization, validator election and
key authorization. Keep only one active signer per key. These actions do
not register or vote for a candidate. See [Node roles](NODE_ROLES.md).

**Roles & services → Consensus → Automatic dBFT recovery** edits
`auto_recover` in `[dbft]` for `consensus` or `candidate` with dBFT enabled.
It defaults to on. Restart to apply changes. Turning it off keeps heartbeat
monitoring but stops watchdog peer retries, recovery requests and worker
restarts. Disabling dBFT clears the preference.

**Consensus recovery** shows the optional `consensus_recovery` object from
`GET /api/roles`. Check heartbeat age, the last reported committed height
and its age, the last action and any retry delay. A peer shortage can
trigger seed retries. A stalled validator with enough peers can request
recovery. Neither condition alone restarts the worker. A heartbeat older
than five seconds is stale. Check the worker logs if it stays unresponsive.
Counts cover this process only. Verify new blocks and the next signing
seat before declaring recovery.

## Operator actions

### Wallets and signer configuration

Use **Keys & signing** to check the active wallet backend, public account
metadata, signer purposes, provider status and TEE attestation. Review
simulation warnings and the individual scorecard checks. A numeric score
alone cannot establish the protection of a key.

1. Select **Create wallet** for a new key, or **Import NEP-2** for an
   encrypted key and its decryption password (`nep2` and `key_password`).
   Choose a new `.json` path on the node and a separate wallet password of
   at least eight characters. The console writes an encrypted NEP-6 file
   without replacing an existing file. It has no raw private key or WIF
   entry field. Back up the wallet and recovery information separately.
2. Use **Inspect wallet** with the path and password. Check the expected
   public key, address and default account. **Attach to node** verifies
   the password again and sets `[unlock_wallet]` path and activation in
   the profile. Remove any old wallet password from TOML on the host first.
   Supply the startup credential separately via `--wallet-password-file`.
   After restart, confirm the active wallet and accounts at `GET /api/keys`.
   The console follows the wallet held by ordinary RPC or local services.
   A file binding alone does not cause Web to open a wallet. Ordinary
   `full` and `dev` preflight can complete before checking a wallet password.
3. In **Signers → Configure signer**, select an unlocked standard signing
   account from the attached wallet. Inspect the file in the same page first.
   The list retains only public metadata. A multi-account wallet requires
   an explicit choice even if one account is marked as default. With no
   inspection or more than 50 accounts, enter the complete lowercase script
   hash (`0x` and 40 hex digits). Check this hash and any displayed address
   and public key before saving. The node reopens the file and verifies the
   binding. The wizard lets you select one purpose from
   `transaction`, `consensus`, `oracle_response` and `state_root`. Set a
   positive combined fee limit in datoshi (100,000,000 per GAS) and use
   a dedicated signer journal file such as `./data/signer-state.jsonl`.
   Startup can create missing parent directories. Replacing a supported local template
   requires explicit confirmation and the profile revision. Manage custom
   and external providers on the host.
4. Restart and check the providers, principals and purposes in the live
   report. A startup wallet override disables attachment and signer setup
   through the profile. A password file alone does not. Hardened and exchange
   RPC modes, including the `rpc` and `exchange` roles, disable all four
   wallet actions.

The Web wizard always sends `account` to `POST /api/signers/configure`.
Older callers omitting it can bind a single default account with a key
or, absent such a default, the only key-backed account. Conflicting
defaults, ambiguous choices and locked or nonstandard selections fail
before the node writes the profile or its backup. Inspecting a wallet
returns the full `account_count` and at most 50 entries, defaults first
and then sorted by script hash.

After restart, **Local signer accounts** lists the account and purpose
pairs loaded into the running resolver for enabled NEP-6 providers. This
is the `local_signer_bindings` field of `GET /api/roles`. It is independent
of unsaved and next-boot settings. It reports a total and up to 50 entries,
each with a script hash, network address and purpose. Custom purposes are
shown as `custom`. A binding does not imply that the wallet is unlocked or
that a particular operator action has been authorized.

On an ordinary `full` or `dev` node, a replacement wallet must retain
all enabled local NEP-6 signer accounts. To change accounts, back up the
profile and wallet separately, turn off **Roles & services → Signer
service**, attach the new wallet and confirm replacement in **Configure
signer**. Re-enabling a saved signer checks its account and key bindings
against the attached NEP-6 file, including account lock flags. Update
the startup password before restarting. The running node keeps using its
original settings until restart. Coordinate changes on the host for a
dedicated `--admin-signing` node.

For an unpinned `--role consensus` using a local wallet, a replacement must
preserve the current validator in election order, including the proposed
signer permissions. The service toggle cannot change a consensus-authorized
signer in this mode. Use **Configure signer** for local template changes or
bind `role_public_key` on the host. See the [wallet steps](#consensus-wallet).

Wallet paths resolve on the **node host** within the process working
directory, the profile directory or the resolved persistent storage
directory. Use a private directory and regular paths without `..`,
symlinks or device paths. A memory backend supplies no storage root.

**Rotate RPC credentials** is offered when the startup profile has a
regular `[rpc]` table with both `rpc_user` and `rpc_pass` and there are
no overriding RPC credentials. Existing `RpcUser`, `RpcPass` and
`AuthEnabled` spellings are preserved. The action rechecks the profile
before saving. Store the returned pair immediately. The UI displays it
once, the profile stores it on disk and clients must switch when the node
restarts. Rotation leaves the administrator login token unchanged.

If an unrelated dialog is open when rotation or manual approval
completes, the UI waits up to 30 seconds to display the result in the
same signed-in session. Closing the session discards the waiting result.
If the result cannot be shown, check the saved RPC configuration before
restarting or check the original transaction hash before considering a
new signature. The console does not resubmit the operation.

### Manual transfer approval

Use a dedicated full or dev node, or an equivalent deployment with no named
role. Leave `--rpc-hardened` and `--rpc-exchange` off. Start with
`--config`, `--web` and a fixed admin token. Attach a wallet and
configure a single enabled, default NEP-6 provider with **only** the
transaction purpose and a positive fee limit. Keep the wallet password out
of the TOML. Restart with the same profile, token and access policy.

```sh
neo-node --config /etc/neo/transfer.toml --web --admin-signing \
  --admin-token-file /etc/neo/admin.token \
  --admin-policy-file /var/lib/neo/transfer.admin.json \
  --wallet-password-file /etc/neo/transfer.password
```

This mode keeps the wallet locked between approvals, detaches the RPC
wallet and disables RPC `sendrawtransaction`. Keep automatic validator,
oracle and state verification duties separate. In **Access security →
Two-step verification**, enroll an authenticator, enable **Allow manual
signing** and click **Save policy**. Keep an existing enrollment when
reusing the same policy file. If you later start without `--admin-signing`,
signing is unavailable. Saving either access tab then requires confirming
removal of the saved signing permission. Cancel to leave the policy intact.

Use a node synced to the intended network and fund its account before
requesting approval. The isolated `dev` example can demonstrate setup but
cannot confirm funding on its own.

1. In **Keys & signing → Approve transfer**, paste an unsigned N3 context.
   `POST /api/signing/preview` accepts a `Neo.Network.P2P.Payloads.Transaction`
   context with the current `network`, `hash`, base64 unsigned `data` and
   empty `items` object.
2. Review the network, signer, recipient, asset, amount, both fees, validity
   and transaction hash. The supported format is one standard native NEO
   or GAS transfer with one `CalledByEntry` signer, null data and `ASSERT`.
   Arbitrary scripts, attributes and additional calls are refused. Both
   preview and approval check the authorized sender, positive amount,
   current balances, combined fee limit, validity window and whether the
   transaction is already confirmed. A recipient contract can run code
   when it receives a transfer.
   Approval compares the checked fields against the preview. If a recipient
   becomes a contract or ceases to be one, open a new preview. A change in
   block height alone does not invalidate the review.
3. Confirm with the wallet password and a fresh authenticator code.
   `POST /api/signing/approve` takes `challenge` and `wallet_password` plus
   the OTP header. The session's challenge lasts 120 seconds and a new
   preview replaces it. If the signer reports a failure, check its audit
   log before requesting another preview.
4. Check the returned signed `context` and `relayed: false`. The operator
   decides separately whether to broadcast. This approval flow covers
   manual transfers only. It does not put TOTP in the dBFT signing loop.

### Council governance

For a new public TestNet observer, add the binary directory to `PATH` and
run this command in a private, writable node working directory.
Use `neo-node.exe` on Windows.

```sh
neo-node --role council --network testnet --web --admin-policy-file ./council.admin.json
```

On an existing Council deployment, keep the original network, storage,
profile and [policy file](#enabling). Sign in at <http://127.0.0.1:49340/>
and open **Council governance**.
Choose **Inspect only** to review a transaction
without a wallet, member key, signing permission or model. Refresh the console
if the node sample is stale. Under **Roles & services**, check the local
network and sync progress. The ledger at committed height H determines
committee membership. A validator seat at H+1 or a ready observer alone
cannot establish membership.

For an independent read-only check, [prepare an Agent token](AGENT_GUIDE.md#agent-keys)
and add `--agent --agent-token-file PATH` to the same node's launch
arguments. Replace `PATH` with the dedicated read token file. With TOTP,
[authorize read-only monitoring](#access-policy-and-two-step-verification)
first. Run the [Council client](COUNCIL.md#council-agent) in a second
terminal from the release package or source root containing `scripts/`.
Use the node's network, here `--network testnet`.

**Manual transaction** is the default. Paste one of these inputs.

- Hex or Base64 N3 bytes. An unsigned body, a zero-witness draft, a single
  empty witness or a correctly ordered partial or complete committee
  witness can be reviewed.
- Standard N3 transaction JSON. Set `version` to 0. Use unsigned 32-bit
  integers for `nonce` and `validuntilblock`, positive decimal integer
  strings for `sysfee` and `netfee`, a Base64 `script`, a single committee
  entry in `signers` and an empty `attributes` array. Use zero or one
  witness or omit `witnesses`. Supplied `hash`, `size` and `sender` must
  match the node's own serialization.
- A standard transaction signing context JSON with this network's magic,
  unsigned Base64 `data` and empty `items` or one committee item. Preserve
  the populated parameter slots and their order in a complete context.

Manual inspection accepts exactly the threshold of verified signatures while
the transaction is still valid and unconfirmed. Signing and Neo3Scan review
require fewer signatures. Excess signatures are rejected.

Wire bytes and standard transaction JSON carry no network magic. Confirm
the intended network separately. The parser rejects duplicate keys, extra
fields, whole proposals and API envelopes. The browser wraps the original
text as `{"kind":"council","payload":"…"}`. The 64 KiB request limit includes
that wrapper. No proposal ID or site request is needed.

**Neo3Scan** is available on public N3 MainNet and TestNet. **Load proposals**,
**Next page** and **View proposal** ask the node to contact `www.neo3scan.com`.
Pages use upstream offsets before filtering. Only an eligible, pending official
on-chain proposal offers inspection or signing. Both send the selected
detail to this node as `{"kind":"council","source":"neo3scan","proposal":{…}}`.
Check the ID and hash against the list and the local transaction.

#### Inspecting a pending Council transaction

On a standalone N3 node, open **Mempool** and look for **Council review**.
The list and detail field `council_candidate=true` flags a verified,
unexpired entry with a multisig witness and a supported call pattern.
The flag alone cannot establish membership or sufficient signatures.
Select **Inspect Council transaction** in the detail view. Exchange and
consensus operators can do this without a Council wallet. The server
checks the current committee, complete witness, local eligibility and
simulation. `POST /api/council/inspect-pending` accepts only `hash` and
`review_revision` from the detail view. A stale, missing or restricted entry
cannot be reviewed. The same checks apply before and after an explicit
model request. A different witness still changes the revision even if the
transaction hash is identical.

This read-only flow grants no approval, submission or relay. Use the
separate pool controls for local holds or rechecks. The [local Agent](AGENT_GUIDE.md#council-review)
can review the same entry using `tx_hash` and `review_revision`. It returns
a report without the full transaction, member list or signing material.
It has no model or signing access. These read-only reviews share the
node's simulation slot. If the active RPC sets `max_gas_invoke` to zero,
pending simulation and inspection are disabled.

Use [Check local transaction](#check-a-local-transaction) to follow the
hash on this node without a separate listener.
When `--explorer` is active, **Check on-chain result** opens the
local explorer with the network magic and transaction hash. The same
shortcut appears after transfer signing or completion of a Council
transaction. It cannot submit a transaction. The explorer shows only
confirmed records. It discards the old result if the listener begins
serving a different network or the record no longer matches. Remote
users need separate forwarding for the explorer port.

#### Inspecting a transaction

The node derives the majority multisig from the committed committee,
requires it as the sole `CalledByEntry` signer with no attributes, verifies
existing signatures and checks validity, policy, GAS balance and the cost of
a complete witness. It accepts one to 16 supported literal native governance
calls in at most 16 KiB of script. On the same disposable snapshot it
simulates H+1. Review requires `HALT` within the budget. Actual execution
can differ. Check the [supported methods and input formats](COUNCIL.md).

Each `calls[].current` refers to H, even with repeated calls. Scalar values
use decimal strings in the units of the proposed argument. Account actions
show current blocking as a boolean. A designation includes the active public
keys at H. Expand **Compare rotated keys** to check additions and removals
even if the count stays the same. A different assignment already scheduled
for H+1 is shown under **Keys for the next block**. The fee checklist shows
the network and system margins, plus signer headroom when applicable.
A single `setFeePerByte` with a known baseline also shows the change for
1 KiB of serialized bytes, excluding witness verification, attributes
and execution. A null baseline means
no direct comparison is available. For example, a `setExecFeeFactor` call
at H+1 can cross the Faun unit change.

The **Local review checklist** works without AI. The UI flags two or fewer
blocks remaining and fee usage at or above 90% of the relevant budget.
Inspection has no personal fee cap. For an issuance or interval change,
the node estimates GAS per day at both target intervals. If H has already
scheduled a different amount for H+1, a timing-only change retains that
amount. An ambiguous sequence of repeated setters has no estimate. Amounts
are rounded down to datoshi. Direction is compared before rounding.
The [read-only Agent tool](AGENT_GUIDE.md#council-review) uses the same
snapshot logic. Compare both hashes and the network before a handoff.

#### Interpreting governance changes

Read `calls` in order in both the Web API and the [Agent report](AGENT_GUIDE.md#council-review).
The table uses raw API units. The console displays fee amounts in GAS.
The last column lists the topics the optional Web model can prioritize.

| Native call | What to compare with H | AI topic |
| --- | --- | --- |
| `Policy.setAttributeFee` | `arguments[0]` selects the attribute. Compare its unit fee in datoshi with `arguments[1]`. Multiply by signer count for `Conflicts` (33) or by `NKeys + 1` for `NotaryAssisted` (34). | `attribute_fee` |
| `ContractManagement.setMinimumDeploymentFee` | The minimum cost of deploying a contract, in datoshi. Check deployment budgets separately from the fee for this vote. | `deployment_fee` |
| `Policy.setMaxValidUntilBlockIncrement` | Maximum future validity window in blocks. Check pending withdrawals and multisig handoffs. | `validity_window` |
| `Policy.setMaxTraceableBlocks` | Traceability window in blocks. Check the oldest height needed for backfills and archive access. | `traceability` |
| `Notary.setMaxNotValidBeforeDelta` | Maximum gap in blocks between `NotValidBefore` and expiry for notary requests. Check the validator count and validity limit. | `notary_window` |
| `Policy.setTemporaryStorageMaxTTL` | Maximum lifetime of temporary contract storage in milliseconds. Check the longest operation that relies on it. | `temporary_storage` |

Before Echidna, the two Policy block limits at H come from protocol
settings. The notary window and the NotaryAssisted unit fee have no
pre-Echidna baseline here. Temporary storage TTL has no pre-Huyao
baseline. A null value never implies a zero limit.

The VM applies H+1 rules in script order. For example, with a validity
limit of 5,760 blocks, reducing it to 2,880 before setting traceability
to 5,760 can succeed. The reverse order fails because the traceability
window must exceed the validity limit at that step. For optional
**AI governance review**, see [model setup](#optional-ai-review).

#### Signing and delivery

Stop the observer before restarting in the same directory. Reuse its
profile if present. For the new TestNet observer above, first
[prepare a fixed token](#authentication), then run the following commands.
Keep any Agent arguments if you still need that listener.

```sh
neo-node init --role council --output council.toml
neo-node --config council.toml --network testnet --web --admin-token-file ./admin.token --admin-policy-file ./council.admin.json --check-config
neo-node --config council.toml --network testnet --web --admin-token-file ./admin.token --admin-policy-file ./council.admin.json
```

Keep wallet overrides, `--rpc-exchange` and `--rpc-hardened` off.
In **Keys & signing**, inspect and
attach a dedicated NEP-6 wallet. Choose **Signers → Configure signer →
Council transactions**. Select one standard account with a key and its
NEP-6 lock flag off. Set a positive combined fee cap in datoshi.
The wizard pins the public key if absent and rejects conflicts. The single
enabled default NEP-6 provider must authorize only this key for `transaction`.

Stop the node, then check the same launch arguments plus `--admin-signing`
and `--check-config`. On success, remove only `--check-config` and restart.
Keep the wallet password out of the profile and startup options.
Enroll or reuse an authenticator,
enable **Allow manual signing** and save the policy. The wallet stays locked
between approvals. **Review transaction** additionally requires a caught-up
local ledger, the pinned key in the current committee, its signature absent
from the input and fees within the signer's cap. Check the network, hash,
signing input, member keys, calls, arguments, costs and expiry. Enter the
wallet password and a fresh authenticator code, confirm and select **Sign only**.

At approval, the node repeats the checks and simulation against the
current ledger. It compares the reviewed fields except for the observed
block height and block hash. Changes to committee membership, current
parameter values, minimum fees or simulated GAS consumption require a new
preview. New blocks between preview and approval are allowed if the checks
still pass and the transaction remains valid. The signing tip must stay
current during the final check.

Copy the signature and merged context before closing. Pass the context or
partial Base64 transaction to the next signer. At threshold, copy the
complete transaction for a separate authorized broadcast process. The
console never broadcasts. **Submit signature to Neo3Scan** is a separate
choice after signing a site proposal. Confirm to send the member signature,
public key, address, witness scripts and proposal ID. The node rereads the
proposal and rechecks eligibility first. Only `submitted` confirms site
receipt. For `manual`, use the original proposal page. For a duplicate,
rejection or uncertain outcome, check the original proposal and signer
before further action. The console never retries submission.

While on the same page, use **Last local signature → Check local transaction**
to read this node's ledger by hash. After signing a site proposal,
**Check Neo3Scan progress** separately contacts `www.neo3scan.com` for
the proposal's reported status and signature count. The page checks the
proposal ID, hash, network and threshold. A match proves neither that the
site accepted your signature nor that the transaction reached the chain.

#### Review and approval identifiers

These POST routes require a [browser session](#session-protocol). A new
successful inspection or signing preview replaces the previous review in
the same session, including other tabs. Policy changes and logout clear
pending reviews and tickets.

| Route | Request | Result or lifetime |
| --- | --- | --- |
| `/api/council/inspect` | One manual or site input above | `read_only: true`, transaction, signals and a `review_id` valid for up to 120 seconds. No approval challenge |
| `/api/council/inspect-pending` | `hash` and `review_revision` from a verified local entry | Same read-only review lifetime. No approval challenge. The entry must remain eligible for advice |
| `/api/signing/preview` | Same input, with signing authorized | Signing preview and one-use `challenge`. The associated `review_id` shares the 120-second window |
| `/api/council/advise` | Only `review_id` | Requests optional advice. Leaves the review and challenge in place without extending them |
| `/api/signing/approve` | `challenge` and `wallet_password` plus `X-Neo-OTP` | Consumes the review after authorization and before signing. A site result may include `submission_ticket` |
| `/api/council` | `{"action":"submit","ticket":"…"}` | Uses the latest ticket for this session, once within five minutes. A fresh ticket for the same proposal supersedes the previous one. Consumption precedes external requests |

With an authenticator and **Verify every write**, provide a separate fresh
code for advice and another for submission. Approval always needs its own
code. If an approval response is lost, check the hash and signer journal
before considering another attempt.

### Mempool review

Open **Mempool → Review**. Search by transaction hash, sender script hash
or full sender address. Compare with the current tip and connected peers.
The detail view shows fee values, signer scopes, witness metadata, script
digest and a bounded script prefix. Flags such as a script of at least
32 KiB, eight or more transactions from one sender or at most two blocks
until expiry are triage hints. They do not establish that a transaction
caused a stall.

`GET /api/mempool?status=attention&offset=0&limit=25` accepts `q` for
search, a page size of 1–100 and `status` of `all`, `verified`,
`unverified`, `held`, `quarantined`, `attention` or the separate
[`witness_bans` view](#witness-timeouts). Held transactions are
outside the live pool and excluded from `counts.total`. An automatic
quarantine can remain attached while a transaction is held. The
`quarantined` filter includes both live and held copies with that label.
`sender_limit` is the effective per-sender count at the time of the
sample, including any active lower runtime limit. A null limit means
uncapped. An absent field means the value is unknown.

Read `GET /api/mempool/transaction/{hash}` to obtain the transaction's
opaque `review_revision`. The list request accepts `watch=<transaction hash>`
and returns its `watched_revision` from the same sample, even outside the
current filter or page. A missing entry has a null revision. A new
witness, hold, quarantine or local flag changes this value. Advancing
one block without changing any flag keeps it stable.
When a revision changes or the entry disappears, the console keeps the
draft reason and disables actions. **Reload transaction** clears the
draft and fetches the current state.

For a queued transaction, the browser sends the reviewed revision to
`review`, `simulate` and `advise`. A mismatch fails with HTTP 409 before the operation.
An absent transaction can also produce HTTP 404. Clients omitting the
optional field retain the original hash-based checks. Always provide
the hold ID or quarantine identifiers for the corresponding action.
Revision checks do not reserve a transaction in the queue.

**Simulate locally** sends the transaction reference below to
`POST /api/mempool/simulate`. Replace both values using the same detail
response. The node uses the original transaction from its live pool and
a disposable ledger snapshot. It discards VM writes.

```json
{"hash":"<transaction hash>","review_revision":"<reviewed revision>"}
```

This operation neither admits nor broadcasts the transaction. It doesn't
call a model. Held, quarantined, expired, confirmed or locally blocked
transactions are ineligible. A missing transaction returns 404, a
concurrent trial returns 429 and fast sync makes simulation unavailable.

The report includes snapshot height, queue verification status, VM state,
GAS consumed in datoshi, the local work limit, and a bounded fault message.
Contract text may be misleading. The VM sees the signed fee budget and runs
with a 200 ms deadline and a work limit of at most 1 GAS. A stricter running
RPC limit also applies. If `rpc_gas_capped` is true, that limit may explain
a fault. If `simulation.timed_out` is true, the local deadline expired
and this trial is inconclusive. Check node load before retrying. The
VM state alone cannot distinguish this case from a contract fault.
A HALT result does not establish witness validity, guarantee
inclusion or predict another block's execution order.

Use `POST /api/mempool/review` with a full transaction hash, a short
single-line reason (1–256 UTF-8 bytes) and a decision. For example, to
pause local admission for one minute while checking a report, send

```json
{
  "hash": "<transaction hash>",
  "review_revision": "<reviewed revision>",
  "reason": "Checking the reported sender burst",
  "decision": {"action":"hold","seconds":60}
}
```

| Decision | Required fields | Effect on this node |
| --- | --- | --- |
| `hold` | `seconds` from 5 to 900 | Remove a pooled transaction into one of 64 temporary in-memory holds. Expiry discards the held copy without automatic resubmission |
| `hold_until_expiry` | None | Block re-entry by this hash until `ValidUntilBlock`, confirmation, release or restart. The node reads the height from the transaction |
| `release` | Current `hold.id` as the string `id` | Remove the hold and resubmit through ordinary admission checks |
| `recheck` | None | Remove a pending unverified transaction from the live pool and submit it for fresh admission. Resolve any quarantine first |
| `clear_quarantine` | Copy `created_at_ms` and `episode` from `quarantine` | Clear the matching proposal restriction on a live transaction. Expired transactions or a separate block rule prevent this action |

Both hold types share the 64-entry limit. A timed hold reports `expires_at_ms`.
For **Hold time → Until expiry**, look for `expires_at_block` instead. When
blocks stop advancing, a height-based hold stays active. Both types are
local and in memory. A restart clears them. Releasing a hold leaves any
unexpired automatic quarantine in effect. Review it separately after the
transaction returns to the pool. Only a matching quarantine can be cleared.
Release and recheck request local admission without relay. Neither
registers a transaction for periodic rebroadcast. An existing registration
can outlive a hold. Once the transaction is verified in the live pool
again, the [rebroadcast worker](AGENT_GUIDE.md#local-rebroadcast) can
announce its hash if the registration is still active.

For `release` and `recheck`, inspect `outcome` even on HTTP 200. Only
`admitted` confirms successful local admission. For `not_admitted`, check
`admission` for the verification result. The previous hold or unverified
entry is not restored on failure. The console waits up to eight seconds
for the result. An `unknown` outcome may still complete.
[Check local transaction](#check-a-local-transaction) and refresh the
detail if the entry is still present before deciding what to do next.
The reason is visible while the transaction is held. Keep separate incident
notes if you need a lasting record. These controls cannot force inclusion
in a block, change another validator's proposal or invalidate a confirmed
transaction.

#### Witness timeouts

**Mempool → Witness timeouts** lists local isolations by transaction ID
and witness digest. The same unsigned transaction with different witnesses
can still be checked. A local timeout does not establish invalidity.
The node keeps metadata only. These records do not occupy pool slots or
appear in `counts.total`.

After the first 15 ms admission timeout, a normal retry can run once the
original check ends. The node isolates the same signed version for 60 seconds
if it times out again within 60 seconds. An admission check still occupying
its original slot at least five seconds after the caller stopped waiting can
also trigger isolation at the next maintenance tick. A delayed start may
return `UnableToVerify`. Only actual ongoing work can then trigger isolation.
The deferral itself does not count as a timeout. A manual release cannot interrupt
a running check or start a duplicate. Successful admission clears the
first observation. The internal timeout result is `LocalFailure`. A timeout
during pool reverification frees the slot as `CapacityExceeded`.
A full-budget timeout during reverification or proposal
selection can isolate the version immediately. A timeout with a shortened
[proposal budget](NODE_ROLES.md#proposal-witness) only skips that candidate
for the round. Matching retries during isolation do not move the deadline.
`hits` is a best-effort count.

Use `GET /api/mempool?status=witness_bans` with optional `q` for the hash or
digest and `stage=admission`, `reverification` or `proposal`. Use
`watch_ban=<id>` to follow `watched_ban` across pages. If it becomes null,
select a current record. Agent `neo_get_mempool` exposes only counts for
these isolations, even with a control token. `counts.witness_bans` is the
active count across stages. `witness_timeouts_total` counts admission
timeouts since startup, including a new timeout after `release` or `recheck`.
Simulations, routine pool reverification and proposal selection are excluded.

The summary below the list shows process-wide custom witness load and a
separate line for application simulations after first use. These pools
have independent threads. Both `GET /api/mempool` and `neo_get_mempool`
return `witness_workers` and `trial_workers` regardless of the page or filter.
For each pool, `in_flight` counts occupied slots out of `capacity`,
including `overdue` tasks still running past their caller's deadline.
`oldest_overdue_ms` measures time past the earliest outstanding deadline.
`deferred_total` counts requests deferred since startup, including repeats
of work already in progress. Each pool reports five zeros before its first
use. Sampling starts no workers and identifies no transaction.

Check the hash, digest and stage. Enter a reason and confirm the action,
with a fresh authenticator code when enrolled. For `POST /api/mempool/review`
send `hash` from `tx_hash`, `reason` and a `decision` below. Copy the current
record's decimal string `id` verbatim and omit `review_revision`. The node
checks the hash and ID together. HTTP 409 with `reason="witness_extension_limit"`
means the local or per-transaction limit has been reached. The original
expiry still applies. You can separately confirm release of the current
record. For other 409 responses refresh and review the new state first.

| Decision | Local result |
| --- | --- |
| `{"action":"release_witness_ban","id":"<id>"}` | `witness_ban_released` clears only this isolation. Future submissions still need normal verification |
| `{"action":"extend_witness_ban","id":"<id>","seconds":900}` | `witness_ban_extended` sets expiry to 900 seconds from approval. Use the new `record.id` for any later release |

**Extend local isolation to 15 minutes** is available once per record.
At most 128 manually extended records can be active on this node, with at
most three per transaction ID. Expiry, release and restart clear isolation
without resubmitting the transaction.

#### Block VM activity

The **Mempool** page shows a read-only warning when a tracked block
application VM call has run for at least 30 seconds. It shows the height
and full transaction ID of the longest call across the node, regardless of
filters or page. The browser discards the warning on a failed refresh or
after ten seconds measured from the start of the request.

`GET /api/mempool` can include `block_vm_activity`. The fields `tracked`
and `oldest_ms` describe live work. Only a slow live call supplies both
`oldest_block` and `oldest_txid`. Both are null otherwise. `slow_total`
counts ended slow calls, and `untracked_total` counts calls that ran
without a monitoring slot. Compare [aggregate metrics](METRICS.md#block-application-vm-activity)
with local resource usage and peer progress. Speculation, recomputation
and replay can all appear here. Check the ledger for confirmation.
Do not isolate a transaction, skip a block, sign again or restart on the
basis of this observation.

#### Check a local transaction

In **Mempool**, search for a full transaction hash, even if the entry
has left the queue. If **Witness timeouts** is selected, copy the transaction
hash before leaving that filter, then paste it in the regular list. A witness
digest cannot identify a receipt. Click **Check local transaction**, then
**Refresh local result** for another sample. The same check is available
from a transaction detail and after transfer or Council signing.
Searching or refreshing the list alone does not read the receipt.

`GET /api/transactions/{hash}` accepts 64 hex digits with an optional
`0x` prefix. Use an authenticated Web session or an allowed Web bearer.
A standalone N3 node needs neither RPC nor `--explorer` for this read.
Disabling `experimental_gettransactionstatus` on the active RPC also
disables this route (403). A busy read slot returns 429. If the ledger
cannot be read consistently, the request fails with 503.

Compare `network_magic` and `txid` first. The response includes the
snapshot's `current_height` and `tip_hash`. Pool and log observations can
change separately.

- `held` and `quarantined` describe local actions. Use the detail view
  for the hold ID, applicable restrictions and latest revision.
  `mempool_verified` and `mempool_unverified` both await inclusion.
- `recently_rejected` and `not_found` only describe this node. Check
  `valid_until_block`, when present, and synchronization before taking
  further action. A missing entry alone is no reason to resend.
- For `confirmed`, check `blockindex`, `confirmations`, `vmstate` and
  `execution_evidence`. Treat conflicting or missing execution evidence as
  unresolved. `FAULT` means execution failed. After `HALT`, verify the
  transfer event or the effective governance value. The transaction ID
  excludes witnesses, so inclusion cannot identify an individual signature.
- **Compact NCSP history** means `compact_history=true`. If a reconstructed
  body is available, `witnesses_may_be_incomplete=true` warns that it may
  contain placeholder witnesses. **Unverified** gives no assurance about
  the original signatures. Use the original signed bytes for comparison.

This route and the [Agent status tools](AGENT_GUIDE.md#transaction-status)
neither create nor retire rebroadcast registrations. For example, a
withdrawal previously accepted through local `sendrawtransaction` may
show `held` and `tracked_for_rebroadcast=true` together. It remains out of
the live pool until readmitted. A confirmed or expired transaction reports
`false` even if the worker has yet to remove an old registration.

### Optional AI review

**AI assistant** reports the diagnostics worker, mode, kill switch,
provider status, counters and a bounded audit trail. **Run diagnosis**
requests deterministic stall classification without a model or playbook.
`peer_gap_blocks` compares the highest fresh peer report with the local
tip and is null without a usable peer sample. `no_progress_ms` is null
when the clock moved backwards. A validator verdict needs fresh consensus
evidence at the local height. Follow `next_check` before taking action.
See [Operations](OPERATIONS.md) for monitoring and diagnostics policy.

For both mempool and Council advice, build with
`cargo build --release --locked -p neo-node --features ai-diagnostics`.
Use the resulting binary and a writable `--config` profile to configure
the worker in **AI assistant → Diagnostic settings**.
Keep **Enable diagnostics** and **Write audit log** on and make sure
the node can write the audit path. For advice only, leave **Observe only**
on and omit `--autopilot`. That flag enables the worker and turns off
observe-only mode regardless of the saved switches.
**Run diagnosis** becomes available once the running service is enabled.
The service list includes the effect of `--autopilot` on the next startup.
The editor continues to show the stored switches.

The console creates a `limits` table when you add a provider.
When editing TOML directly, include the table
even if you keep all default limits. This example assumes a separately
provisioned local Ollama service. Replace `local-test` with its model name.

```toml
[diagnostics]
enabled = true
observe_only = true
audit_enabled = true
audit_path = "local-diagnostics.jsonl"

[diagnostics.model_provider]
kind = "ollama"
endpoint = "http://127.0.0.1:11434/api/chat"
model = "local-test"

[diagnostics.model_provider.limits]
max_retries = 0
```

Use HTTPS for non-loopback providers. OpenAI-compatible, Anthropic and
Hermes providers require `credential_env`. It is optional for Ollama.
Set the variable name in `[diagnostics.model_provider]` on the host and
supply the credential through that environment variable. With this option
set, endpoint changes must also be made on the host. Configuration checks
validate the reference without reading the credential or calling the model.
Approve the provider before enabling it. The diagnostics worker can
independently request advice when it detects a stall. Leave the provider
unconfigured for local, deterministic checks only.

Validate the intended startup options with `--check-config`, then restart
and check **AI assistant → Diagnostic service**. **Model configured** only
confirms that the provider settings loaded. To enable individual reviews,
select **Allow AI transaction analysis** (`allow_model_analysis`) under
**Access security → Two-step verification** and save the policy. This
permission covers both review types and leaves background diagnostics
and signing permissions unchanged.

To return to local checks, select **Remove model provider**, review the
endpoint, save and restart. This keeps the diagnostics settings. The API
uses `remove_model_provider: true` with the current profile revision and
rejects simultaneous edits to the provider. Remove providers with a
`credential_env` reference on the host. To stop per-transaction requests
immediately, revoke permission under **Access security**.

#### Council advice

Select **AI governance review** inside a fresh inspection or signing preview.
`POST /api/council/advise` accepts only the session's `review_id`. The node
derives evidence from the reviewed transaction. It sends only committee size,
threshold, verified signature count, remaining blocks, fee headroom flags
and the ordered change categories with signed magnitude bands and designated
key counts. The evidence excludes proposal text, origin, hashes, attribute
type, exact prices, keys, addresses, scripts, signatures and credentials.
For [parameter changes](#interpreting-governance-changes), a positive
or negative band gives the direction. Zero means unchanged. An unknown
baseline or a change to or from zero has no ratio band.

The model must choose exactly two distinct, applicable checks. The first
must correspond to a governance change. The second may also cover call
order for multiple calls, fees, remaining signatures or expiry. For example,
a block interval change can yield `{"checks":["timing","expiry"]}`.
The UI displays **AI review priorities** using local facts and explanations.
The model cannot approve, sign, submit or trigger node actions.

The result includes `advisory_only: true`, the transaction hash, network
magic, reviewed block hash and height, and `advice.checks`. If
`observations_changed` is true, the local height has moved. Open another
review before proceeding. Expiry, a move into fast sync or a pending
entry that leaves the pool, changes witness or becomes restricted can
invalidate the review (409). Refresh the entry and inspect it again.
A disabled policy, missing provider or busy model returns 403, 503 or 429
respectively. Council and mempool reviews share a single model slot.
A failed request, timeout or invalid model reply returns 502. Use the
local checklist and request another preview if the review expired.

#### Mempool advice

Select **Request AI review** on the transaction detail page.
`POST /api/mempool/advise` takes the same `hash` and `review_revision`
fields as local simulation.
The node sends selected signals such as counts, size, verification state,
expiry and a fee range to the configured model. The evidence excludes
addresses, transaction hashes, scripts, witnesses, private keys and
operator notes. The prompt offers a fixed list of applicable follow-up
checks. It asks for two choices. The node accepts one to four distinct
IDs from that list, for example `{"checks":["fees","witnesses"]}`. It
rejects free-form summaries, unknown IDs, extra fields and duplicate checks.
The UI supplies the explanations in the operator's language. A model can
miss important checks. Review local flags and chain evidence first.

The response includes `advisory_only: true` and the initial observation
time in `sampled_at_ms`. `observations_changed: true` calls for another
look at the transaction. The node discards advice if the transaction
leaves the local queues, a witness changes, a hold or quarantine is
replaced, or local flags change during the request.
An operator must choose and confirm any separate action. If a model
request fails, times out or returns unusable advice, the API returns
502. Local flags remain available. Review them before retrying.

## Peer bans

Use **Peers** to compare reported heights, services and connection times.
`POST /api/peers/setban` accepts one IP per change. For example,
`{"ip":"192.0.2.15","command":"add","bantime":3600,"reason":"Operator review"}`
blocks that peer for an hour. The duration is a positive number of seconds,
defaulting to one day. `{"ip":"192.0.2.15","command":"remove"}` removes it.

A ban closes current connections and rejects new ones, including trusted
peers. Check the remaining peer count before blocking a seed. P2P bans and
console login bans are independent controls.

With `ban_list_path` in `[p2p]`, operator changes and a clean shutdown
trigger a save for the next boot. The action returns current `data.banned`
and a separate `data.persistence` result.

| Result | Meaning |
| --- | --- |
| `saved` | The current list was saved for restart |
| `disabled` | Only the live list changed. Set a ban list path on the host to enable persistence |
| `failed` | The live update took effect, but saving could not be confirmed. Check the logs and configured file before restarting |

If saving fails, do not repeat a ban just to force a write. Review the
current expiry and repair storage first. A list above the 4 MiB startup
read limit is refused before replacing the previous file.

## Storage backup

In **Overview → Storage & backup → Back up**, choose a **new** directory
on the node host. It must be within an allowed path and outside all open
stores. The suggested timestamped sibling of the storage path may be
outside the permitted roots. For an existing separate backup volume,
explicitly authorize its directory at startup.

```sh
neo-node --config /etc/neo/config.toml --web \
  --admin-token-file /etc/neo/admin.token \
  --admin-policy-file /var/lib/neo/admin.json \
  --admin-backup-root /backups
```

`--admin-backup-root` (or `NEO_ADMIN_BACKUP_ROOT`) adds a directory for
backup targets only. It must already exist and cannot be the filesystem
root. Existing wallet path rules stay unchanged. For example, send
`{"target":"/backups/neo-001"}` to `POST /api/backup/start`. Poll
`GET /api/backup` until `state` becomes `done` or `failed`. A second
concurrent backup is refused. The job status is in memory.

Each open MDBX store gets a consistent checkpoint with its StaticFiles.
The stores need not represent one simultaneous instant. `BACKUP_MANIFEST`
records the network, starting height and hash, primary store, names and
source paths. Use a persistent MDBX deployment for these operations.

Run the following commands from the root of the native archive or source
tree with `neo-node` on your PATH. Verify the backup and stop the node before
using the restore script, even for its dry run.

```sh
neo-node db verify-backup /backups/neo-001
# After stopping the node
bash scripts/restore-backup.sh /backups/neo-001 --dry-run
```

For an offline backup, use
`neo-node --config /etc/neo/config.toml --backup-dir /backups/neo-002`.
See [Automated backup](DEPLOYMENT.md#automated-backup) for scripts and
[Operations](OPERATIONS.md) for recovery. The online scripts need bearer
automation. With MFA, use the interactive console or an offline backup.

## Store sizes

Select **Measure** or call `POST /api/storage/measure` and poll
`GET /api/storage` until `done` or `failed`. Run one measurement at a
time during a quiet period. Scanning every entry may take minutes.

The report groups logical tables by key prefix and orders them by bytes.
Examples include `LedgerContract.Transactions`, state trie nodes, deployed
contract IDs with prefixes, and raw prefixes in stores such as
`ApplicationLogs`. The report includes entry counts, summed key and value
bytes, and each table's share. Disk usage also reflects MDBX page overhead,
free pages and cold StaticFiles segments. The node can continue writing
while a scan runs, so treat the figures as estimates. For a read-only
report on the chain store alone use `neo-node --config <profile> --db-stat`.

## Devnet supervision

`neo-node devnet --nodes 4 --web --explorer` runs one management console
for the private network and a separate read-only browser. Choose `1`, `4`
or `7` validators. The devnet UI contains **Devnet** and **Access security**.
Use a standalone node's console for profile, wallet and mempool operations.

Compare heights, validator readiness, recent block progress and the block
hash at the common height. A running process alone cannot establish that
the network is producing blocks. If hashes disagree, check the network
magic and node logs before relying on the explorer.
Open a member's details for its lag and mempool counts. Missing samples
are unknown. One-, four- and seven-member networks need at least one,
three and five validator signatures respectively to produce a block.

While a member validates, its `consensus` object in `GET /api/network`
describes the same signing height as `role_status.signing_height` on that
member. On a standalone console look for `consensus` in `GET /api/roles`.
The standalone public health listener omits this object. An unavailable
round or a timer sample older than five seconds yields no vote counts.

The local and primary indexes are zero-based positions in validator order.
`observed_seats` includes the local seat and other members heard from at
this height. It cannot establish current connectivity. `preparations`
includes the primary request once. `commits` counts submissions for the
current view once a proposal is known. `height_commits` also covers prior
views and buffered commits. `change_view_votes` counts seats requesting at
least the next view. `requested_view` is this member's own outstanding
request. Compare observations at the same height and view. Adding them
together double-counts votes.

If both commit and view-change counts stay below quorum, first check
the original validators' heights, connectivity and recovery logs. Bring
offline members back with their persisted signing records. Never run two
copies of the same identity. Use `missing_transactions` to distinguish
an incomplete proposal from a vote shortage. A missing value means the
count is unknown.

`GET /api/network` returns the snapshot and `revision`. To control a
member send `POST /api/network/control` in a browser session with that
revision, its numeric `id` and an `action` of `start`, `stop` or `restart`.
`start_all` and `stop_all` apply to the whole network. Confirm a possible
loss of quorum with `confirm_halt: true` after reviewing the impact.
Stopping all members leaves the management process running. Refresh state
before retrying a timed-out command. Only children of this supervisor are
managed. See [Devnet](DEVNET.md) for layout, ports and recovery.

## API

### Session protocol

- `POST /api/session/login` takes `Authorization: Bearer <token>`, the
  matching `Origin` and `X-Neo-OTP` when enrolled. Retain the returned
  `neo_admin_session` cookie and `csrf` value.
- `GET /api/session` restores browser state. A guest without a cookie gets
  `{"authenticated":false}`. For subsequent cookie-authenticated requests
  omit `Authorization`. Include the matching `Origin` and `X-Neo-CSRF`
  for every POST or PUT, including `POST /api/session/logout`. Include
  `X-Neo-OTP` when required. The UI marks user activity with
  `X-Neo-Interactive: 1` to distinguish it from background polling.
- `GET /api/security/access` returns policy, sessions, bans and events.
  `PUT /api/security/access` requires `X-Neo-Confirm` with the current
  operator token, plus the usual session protections. Supply an `action`
  of `set` with the complete `policy`, `enroll`, `activate` with `code`,
  `disable`, `revoke` with session `id` or `unban` with `source`.
- With `allow_bearer` enabled and MFA absent, automated clients can send
  `Authorization: Bearer <token>` directly on ordinary node endpoints.
  Access settings, session inspection and logout, signing, Council actions and devnet
  control require a browser session.

### Routes on a standalone node

| Method | Route | Result |
| --- | --- | --- |
| GET | `/api/overview` | Snapshot, staleness, deployment role, uptime and capabilities |
| GET | `/api/history?hours=1` | In-memory chart samples for 1, 6, 24 or 168 hours |
| GET | `/api/peers` | Connected peers and active P2P bans |
| GET | `/api/logs` | Structured tail of the current log file, at most 256 KiB and 400 entries |
| GET | `/api/metrics` | Prometheus text when available |
| GET | `/api/monitoring` | Metrics configuration and Better Stack forwarding state |
| GET | `/api/roles` | Deployment, service status, optional NCSP import history and next-boot settings |
| GET | `/api/integrations` | This run's service and manager information, local readiness and upgrade history |
| GET | `/api/keys` | Wallet and public account report, up to 50 accounts |
| GET | `/api/signers` | Providers, purposes and principals |
| GET | `/api/tee` | TEE mode and attestation posture |
| GET | `/api/security/scorecard` | Key protection and operational checks |
| GET | `/api/ai-agent` | Worker configuration and status, audit tail up to 256 KiB and 200 entries |
| GET | `/api/backup`, `/api/storage` | Latest backup and measurement jobs |
| GET, PUT | `/api/config` | Masked profile report or validated edit |
| POST | `/api/config/preview` | Validate a proposed edit and list affected keys |
| POST | `/api/roles/configure`, `/api/telemetry/configure` | Save selected service or metrics settings |
| POST | `/api/wallet/create`, `/api/wallet/open`, `/api/wallet/attach` | Create, inspect or bind a wallet |
| POST | `/api/signers/configure` | Save the local signer template |
| POST | `/api/security/rotate-rpc-credentials` | Replace profile RPC credentials |
| POST | `/api/signing/preview`, `/api/signing/approve` | Review and approve a supported transfer or Council transaction for this role |
| POST | `/api/council/inspect` | Council only. Inspect a manual transaction or eligible Neo3Scan proposal without a wallet |
| POST | `/api/council/inspect-pending` | Inspect a verified local Council entry using only `hash` and `review_revision` |
| POST | `/api/council/advise` | Request governance advice by session-bound `review_id` from a current inspection or signing preview |
| POST | `/api/council` | Council on public N3 MainNet or TestNet only. Use `action` of `list` with `offset`, `detail` with numeric `id` or `submit` with a one-use `ticket` |
| GET | `/api/transactions/{hash}` | Explicit local status and execution evidence, including after a transaction leaves the queue |
| GET | `/api/mempool`, `/api/mempool/transaction/{hash}` | Filtered queue and transaction detail |
| POST | `/api/mempool/simulate` | Run the selected transaction on a disposable local ledger snapshot |
| POST | `/api/mempool/review`, `/api/mempool/advise` | Apply one decision or request optional advice |
| POST | `/api/ai-agent/diagnose` | Collect and classify diagnostic evidence |
| POST | `/api/peers/setban` | Apply or lift a peer ban |
| POST | `/api/backup/start`, `/api/storage/measure` | Start a storage job |

The public pages are `/` and bundled assets under `/ui/`. On the management
listener, `GET /healthz` and `GET /livez` report service liveness.
`GET /readyz` returns 503 during N3 startup. It then needs a recent
sample (at most ten seconds old) and also a ready network under devnet. Check sync and consensus separately. The
node's dedicated health listener has its own checks.

### Response handling

Send JSON for action payloads. Generic operator actions return
`{"ok":true,"data":...}` on success. Session, configuration, mempool, Council and
signing endpoints return their own payloads. Check HTTP status first.
An invalid request or stale profile edit can yield `400`, missing
authentication `401`, a policy refusal `403`, a stale review decision
`409`, a missing browser edit revision `428`, throttling `429` and an
unavailable capability `503`.

The listener accepts up to 64 connections with 15 seconds for request
headers. JSON readers allow up to 64 KiB with 30 seconds total and
10 seconds idle time. Oversized or stalled bodies can produce `413` or
`408`. Responses set `no-store`, deny framing and restrict page assets
to the same origin.

## Architecture

`neo-rpc-server/src/admin` owns the HTTP routes, access policy, profile
editing primitives and embedded UI. `neo-node/src/admin.rs` and its
submodules inject runtime reports and operator actions. A one-second
sampler updates node and peer snapshots. History and current job status
reset on restart. Log reads use a bounded tail of the path selected at
startup, including after [rotation](DEPLOYMENT.md). The diagnostics audit
tail comes from `diagnostics.audit_path`. The listener shuts down with the
node. The devnet supervisor supplies a separate set of network routes.

## Test coverage

Run the HTTP, access policy and node adapter tests from the repository
root. The Node.js check exercises the console's refresh and navigation
behavior offline. The Python check exercises an actual local process.

```sh
cargo test --locked -p neo-rpc-server --features admin --lib -- admin::
cargo test --locked -p neo-node --features ai-diagnostics --bins -- admin::
node --test scripts/test_admin_refresh.mjs
cargo build --locked -p neo-node --features ai-diagnostics
python scripts/test_admin_console.py target/debug/neo-node
```

The private-network smoke tests launch child nodes with temporary stores
and loopback ports. Run them serially in a suitable local environment.

```sh
cargo test --locked -p neo-node --test devnet_smoke -- --ignored --test-threads=1
```
