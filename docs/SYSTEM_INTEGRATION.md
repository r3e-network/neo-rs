# 将 neo-node 接入主机、管理台与业务系统

先选运行方式。前台调试用 `neo-node` 或 `neo-node run`。长期运行可由主机服务或容器平台托管，二者只选一个。管理台、浏览器和外部 Agent 各有独立开关。**不要让两个进程同时使用同一账本、签名记录或私网目录。**

以下示例假定使用默认构建，已把固定安装目录下的 `neo-node` 加入 `PATH`。直接从原生包运行时，Unix 用 `./neo-node`，PowerShell 用 `.\neo-node.exe`。生成 MCP 配置和注册服务时会记录可执行文件的路径，先把程序放到长期使用的位置。用 `neo-node --help`、`neo-node service --help` 和 `neo-node roles` 核对本机构建。精简构建需另查 `admin`、`mcp` 和 `mdbx` 是否可用。

## 1. 先预览，再决定是否安装

| 操作 | 效果 |
| --- | --- |
| `--show-role`、`service plan` | 预览角色或输出服务部署 JSON。后者包括工作目录、程序路径、启动参数和平台定义，不注册服务 |
| `--check-config` | 预检启动配置并退出。不能证明端口空闲、钱包可解锁或节点已就绪 |
| `init --output …`、`agent init`、`devnet --init-only` | 在磁盘生成配置、凭据或私网文件，均不启动服务 |
| `service install` | 注册新定义，拒绝覆盖已有定义。`--boot` 选择开机或登录后启动，`--start` 另行请求立即启动 |
| `service start`、`stop`、`restart`、`uninstall` | 调用本机服务管理器。卸载会停止服务并移除定义，保留配置、密钥、日志和节点数据 |

### 本机示例

以下 Linux 或 macOS 示例用于同一登录账号。使用一个**全新目录**，任一步失败就停下核对，后续命令在同一个终端执行。`dev` 是内存开发节点，重启后不保留账本，也不自行出块。

```sh
work="$HOME/neo-lab"
mkdir -m 700 "$work"
neo-node init --role dev --output "$work/node.toml"
neo-node agent init --dir "$work/agent"
neo-node --config "$work/node.toml" --agent --agent-token-file "$work/agent/read.token" --health-port 49344 --check-config
neo-node service plan --name lab --work-dir "$work" -- --config node.toml --agent --agent-token-file agent/read.token --health-port 49344
```

检查计划中的 `executable`、`work_dir`、`args`、`scope` 和 `definition`。`--` 之前是服务选项，之后是节点参数。命令行上的相对路径从工作目录解析。需要长期运行时再执行以下命令。此例只启动当前实例，未设置开机或登录自启。

```sh
neo-node service install --name lab --work-dir "$work" --start -- --config node.toml --agent --agent-token-file agent/read.token --health-port 49344
neo-node service status --name lab
```

从包含 `scripts/` 的原生包目录或仓库根目录查询。启动可能仍在进行，先看宿主状态，再确认本机监听和节点采样。

```sh
curl -i http://127.0.0.1:49344/livez
curl -i http://127.0.0.1:49344/readyz
python3 -B scripts/agent_monitor.py --token-file "$work/agent/read.token" --integrations
```

上例通过默认 Agent 端口 49342 查询。检查 `integrations.runtime.service_name` 是否为 `lab`，以及 `integrations.services.health.port` 是否为 49344。若 `integrations.readiness.healthy` 为 `null`，先查 `uncertain` 并重新采样。加 `--watch 5 --count 3` 可连续查看三轮。

如只想前台体验，跳过安装，改用上面的预检命令并去掉 `--check-config`。要试用登录和只读浏览器，在该命令末尾追加 `--web --explorer`。[管理台登录](admin-console.md)说明了首次令牌的取得方式。无人值守部署建议指定单独的 `--admin-token-file`。

要观察实际出块，先停止占用相同端口的实例，再另选 `neo-node devnet --nodes 4 --web --explorer`。节点数可换成 `1` 或 `7`。用服务托管时，把 `devnet --nodes 4 --directory lab-chain` 作为 `--` 后的整段参数，勿混入普通节点的 `--config`、`--network`、`--role`。测试钱包只用于这张[本地私网](DEVNET.md)。

## 2. 注册、权限与排错

实例名默认是 `node`，以小写字母开头，限 48 个字符，只用小写字母、数字、`-` 和 `_`。下表以实例 `lab` 为例。工作目录必须已存在。安装前为运行账号准备程序执行权限、配置与凭据读取权限，以及所需工作目录、存储、日志和恢复记录的写权限。需要从 Web 保存配置时，配置目录也要可写。用专用凭据文件，避免把口令写入服务参数、单元文件和日志。

| 平台 | 作用域与注册名 | 日志与状态 |
| --- | --- | --- |
| Linux / systemd | 默认用户单元 `neo-rs-lab.service`。`--system` 使用 `/etc/systemd/system` | `journalctl --user -u neo-rs-lab.service`。系统级去掉 `--user` |
| macOS / launchd | 默认登录用户的 `~/Library/LaunchAgents/org.neo-rs.lab.plist`。系统级位于 `/Library/LaunchDaemons` | 工作目录下的 `neo-node-service.log`。用户模式需要对应的图形登录会话 |
| Windows / SCM | 固定为系统服务 `neo-rs-lab`，账号 `NT AUTHORITY\LocalService` | 工作目录下的 `neo-node-service.log`。管理时使用注册时的程序路径 |

`service plan` 检查参数、工作目录和部署配置。普通 N3 节点在套用角色默认值和命令行覆盖后核对监听冲突。例如 `--role exchange` 不能与 `--rpc-hardened` 同用，健康探针也不能与启用的 RPC 在同一地址复用端口。`install` 注册前还会以安装者身份在工作目录执行 `--check-config`。预检会清除子进程环境中的 `NEO_*`、`SECURE_SIGN_*` 和 `CREDENTIALS_DIRECTORY`。请在配置或 `--` 后的启动参数中指定角色、凭据文件等，并单独确认服务账号的权限。服务参数中不能放明文口令、`--init-only`、`--check-config` 或 `--stop-on-eof`。

<a id="ncsp-service-policy"></a>

**从 NCSP 快照启动服务** 前，先在服务工作目录核对目标实例的网络、角色和配置。以主网交易所为例，准备好 v4 包 `exchange.ncsp` 和签名 `exchange.ncsp.sig`，将独立核准的运营方公钥设为当前终端的 `NEO_NCSP_ML_DSA_PUBKEY`。执行 `neo-node ncsp inspect --package ./exchange.ncsp --network mainnet --role exchange --config ./exchange.toml` 做[离线预检](CLI_USAGE.md#choose-an-ncsp-package)。私链使用实际创世配置，省略 `--network`。核对 `target.package_compatible` 与 `target.requirements`。若 `target.in_memory=true`，程序退出后不会保留账本。

准备服务账号可写的空账本和独立插件目录。已有角色凭据时可单独执行 `--import-ncsp PATH --import-only`。尚未配置钱包或 RPC 凭据时，可先用 [`neo-node ncsp stage --package PATH`](fast-sync.md#stage-a-cold-replacement) 冷恢复到持久 MDBX，必须指定核准的 `package_sha256`。两种方式都需要索引授权、显式公钥和同网络的独立参考 RPC。用 `NEO_NCSP_STATE_ROOT_RPC` 指定逗号分隔的地址。

在服务的 `--work-dir` 中执行恢复，核对 `--storage` 和 `NEO_PLUGINS_DIR`。更换账本路径不会迁移插件目录。不要假定服务会继承终端环境变量。遇到写锁冲突，先检查是否重复使用了同一目录，确认占用进程后再安排停机。进程退出后系统释放锁，请保留 `.neo-rs-writer.lock` 文件。恢复中断且留下导入标记时，用原命令、配置和原数据库重试。

若启用本地接收策略，**首次导入时**就要传入 `--ncsp-policy FILE --ncsp-package-sha256 HEX --trusted-state-root HEIGHT:ROOT`，并保留索引授权。也可在 `[fast_sync]` 设置 `ncsp_policy`、`package_sha256`、`trusted_state_root` 和 `trust_indexes = true`。

- 默认导入和 `state_validator` 策略都要求参考 RPC 提供状态验证人见证。`ncsp inspect` 的 `--write-checkpoint-policy FILE` 会生成允许无签名状态根的 `pinned_checkpoint` 策略，未启用 SP1。仅在独立核准 `--expect-sha256`、`--expect-block-hash` 和 `--trusted-state-root` 后使用。此模式要求至少两个不同的 RPC 主机，全部参考节点的区块哈希和状态根必须一致。仅更换同一主机的端口或路径不够。
- `ncsp_policy` 的相对路径从服务 `--work-dir` 解析。例如配置在 `profiles/exchange.toml`，策略写作 `policies/approved.json` 时，服务会读取工作目录下的 `policies/approved.json`。`sp1.proof` 或 `sp1.proofs` 的相对路径则从该 JSON 所在目录解析。
- 仅当策略要求 SP1 时，导入进程才需另行准备证明和核准的 `neo-zk-ncsp-host`（Windows 文件名带 `.exe`）。验证器放在 `neo-node` 旁，或用 `NEO_NCSP_SP1_HOST` 指向绝对路径。导入时需能在私有临时目录写入并执行验证器副本。`service plan` 和 `--check-config` 不执行证明验证。

按[角色快照迁移步骤](fast-sync.md#restore-role-indexes-with-ncsp-v4)完成后，保留原工作目录和存储路径，移除一次性导入参数和固定包 URL。使用实际凭据和启动参数运行 `--check-config`，通过后再执行 `service plan` 或使用 `--supervise`、`--autoupgrade`。若要每次启动核对导入记录，可在 `[fast_sync]` 保留 `trust_indexes = true` 和[经审核的 `package_sha256`](fast-sync.md#pin-the-approved-v4-file)。无需保留原包。即使使用 `--no-fast-sync`，已同步账本缺少该来源记录或摘要不符时也会拒绝启动。

使用策略的服务还应保留 `trusted_state_root`、`ncsp_policy` 和可读的策略文件。重启时按原导入高度核对[已保存的校验记录](admin-console.md#ncsp-import-history)，无需重新请求参考 RPC 或保留验证器和证明文件。若旧库没有对应记录，或新策略要求导入时未做的核验，启动会失败。请核对实例目录与原策略，需补验时改用新的空目录重新导入。

主网和测试网可保留 JSON 目录地址。启用 `trust_indexes` 后，只有已完成 v4 导入、带 `snapshot_history.source` 且本地链核对通过的实例才能在普通重启时跳过目录请求，后续通过 P2P 追块。旧记录缺少 `source` 时，若未设置文件摘要，仍需显式提供目录签名公钥。目录领先且已有非空账本时，应移除下载请求，避免尝试覆盖原库。

仅在指定 `--web` 时启用管理入口。普通 N3、私网与 NeoFS 的计划都检查代理配置。直接绑定回环地址时可省略代理。非回环监听或显式配置代理时，需同时指定 `--admin-trusted-proxy`、`--admin-public-origin`（完整 HTTPS 来源，不含路径）和 `--admin-token-file`。计划不读取令牌文件。请用运行账号确认实际路径和权限。

`--admin-signing` 仅供启用 Web 的普通全节点、开发节点或委员会节点使用。服务计划要求固定令牌文件，并检查角色和最终的 RPC 模式。`--rpc-hardened` 和 `--rpc-exchange` 都不允许手动签名。计划通过后仍需按[管理台指南](admin-console.md)检查钱包、签名配置和二次验证。

私网和 NeoFS 安装不会代替运行账号初始化网络或调用外部存储程序。私网计划从服务工作目录解析 `--directory`。复用网络时，按 `chain/network.json` 中记录的席位数、端口和出块间隔核对。新网络使用计划参数和默认值。两种情况下都会检查已启用的管理入口与成员端口是否冲突，不会创建测试身份或锁住私网目录。

NeoFS 的 `plan` 和 `install` 会检查是否指定原生配置路径、是否误传控制令牌、已启用的 Web 监听地址与 Agent 端口是否冲突。它们不读取原生配置和钱包，也不探测端口占用。请先用运行账号执行[原生配置预检](NODE_ROLES.md#neofs-storage)。

`service status` 返回 `manager`、`scope`、`service_name`、`state`、`running`、`pid`、`boot` 和 `exit_code` 等字段。未知值可能为 `null`。启动请求成功或 `running=true` 仍需核对节点就绪。若注册成功后启动失败，先查状态和日志，不要直接重复安装。修改配置后用 `neo-node service restart --name lab`。要替换启动参数，先预览新定义，保存原参数并安排停机，再用 `neo-node service uninstall --name lab` 卸载旧定义，确认移除后重新安装。

### Unix 系统级实例

`--system` 的安装和管理需要相应主机权限。预先创建非 root 运行账号，默认 `neo`。例如，已备好 `/var/lib/neo` 与 `/etc/neo/config.toml` 时，可先预览以下计划。确认后把 `plan` 改成 `install`，需要立即启动时在 `--` 前再加 `--start`。后续命令始终带上 `--system`，例如 `neo-node service status --name node --system`。

```sh
neo-node service plan --name node --system --user neo --work-dir /var/lib/neo --boot -- run --config /etc/neo/config.toml --storage /var/lib/neo --health-port 9090
```

- Linux 用户单元位于 `$XDG_CONFIG_HOME/systemd/user` 或 `~/.config/systemd/user`，需要可用的用户级 systemd。用户级 `--boot` 随用户管理器启动。启停请求会排队，稍后再查状态。普通 N3 使用 `Type=notify`，私网和 NeoFS 使用 `Type=simple`。生成器只给未使用内置监督器的普通 N3 开启固定看门狗。
- 使用 `--supervise` 或 `--autoupgrade` 原地换代时，监督器继续运行。systemd 收到 `Applying node upgrade` 后，只有子进程报告就绪才会显示 `Node running`。此时运行的可能是回滚后的旧版。请核对实际版本、健康端口的 `/readyz` 和区块进度。排空时主动停止服务会取消本次换代。若是手工计划，请在下次启动前用 `upgrade status --json` 检查尚未执行的计划和目标版本。
- 监督进程使用 `--supervise` 时，普通启动失败和崩溃默认最多重启 10 次，`--max-crash-restarts` 应放在 `run` 之前。配置预检只运行一次。dBFT 任务卡死的进程重启还有独立上限，详见[共识值守](NODE_ROLES.md#consensus-recovery)。生成的 systemd 单元遇到主进程退出码 `78` 时不会自动重启。若服务停在 `failed`，先查该单元的日志，区分重试次数耗尽、启动配置错误与自动回滚失败。子进程停机时 Web 和 Agent 也会离线，按[主机恢复步骤](UPGRADE_GUIDE.md#failed-swap)核对原安装路径、升级目录和磁盘空间。
- 现有[手工 systemd 模板](../deployment/systemd/neo-node.service)叫 `neo-node.service`，由管理员用 systemd 单独维护。它要求 `/var/lib/neo` 已就绪，并限制可写路径。原生 CLI 不接管该模板。迁移前核对旧服务的路径、凭据与资源限制，避免重复启动。
- macOS 用户级用 LaunchAgent，系统级用 LaunchDaemon。`--boot` 配置加载时启动。启用内置监督或自动升级时，launchd 仅在监督进程崩溃时重启，正常返回 78 会停下。未启用监督时，自动重启沿用 `SuccessfulExit=false`。未设置 `--boot` 时不配置自动保活，可用 `service start` 按需运行。只指定 `--boot` 而未加 `--start` 时，安装后可能显示 `not_loaded`。
- Compose 示例给节点预留 180 秒清理时间。Kubernetes 示例另给首次导入留出 12 小时启动时间。自定义排空或超长导入时相应调整。`unless-stopped` 和 StatefulSet 的 `Always` 仍可在进程返回 78 后重启容器。叠加内置监督前先核对外层重启和告警策略，维护或切换主机前务必暂停原实例。

### Windows

以能管理 SCM 的账号安装。`LocalService` 需要预先获准读取节点配置和专用凭据，并可写服务工作目录、存储和日志。不要授予整个程序目录或所有用户写权限。下例假定配置和目录已经准备好，只做预览。

```powershell
neo-node service plan --name node --work-dir C:\ProgramData\neo-rs --boot -- run --config config.toml --storage data --health-port 9090
```

SCM 的 `pid` 是服务宿主进程号。宿主启动节点子进程后即报告 `running`，用节点的 `/readyz` 确认就绪。若需要 Web 或 Agent，在上例 `--` 后的节点参数末尾按需添加 `--web --admin-token-file web.token` 或 `--agent --agent-token-file read.token`，先让 `LocalService` 可以读取相应文件。

也可用 [PowerShell 脚本](../deployment/windows/install-service.ps1)。它默认传入 `run`、配置、存储和健康端口参数。可加 `-Supervise` 传入 `--supervise`，该开关默认关闭。脚本不能启用 Web 或 Agent。默认程序路径为 `C:\Program Files\neo-rs\neo-node.exe`，工作目录默认取配置文件的父目录。个人安装脚本 `install.ps1` 默认把程序放在 `$HOME\.neo-rs\bin`，配置示例放在 `$HOME\.neo-rs\config`。个人安装或从解压目录试用时，请在预览命令中显式指定 `-BinaryPath`、`-ConfigPath` 和 `-StoragePath`，并确认服务账户有相应权限。脚本中的相对路径按调用时的目录转成绝对路径。按需设置 `-ServiceName`、`-BinaryPath`、`-ConfigPath`、`-StoragePath`、`-HealthPort` 和 `-WorkDir`。在含 `deployment` 的目录执行以下任一条命令，只预览计划。

```powershell
.\deployment\windows\install-service.ps1 -Action Plan -Supervise
.\deployment\windows\install-service.ps1 -Action Install -WhatIf
```

脚本保留旧入口，**省略 `-Action` 会执行 Install，默认开机自启**。`-Manual` 取消自启，`-Start` 在安装后立即启动。后续用 `-Action Status`、`Start`、`Stop`、`Restart` 或 `Uninstall`。

旧默认名 `NeoRsNode` 对应新实例 `node`，SCM 名 `neo-rs-node`。如果旧注册仍存在，脚本只允许查询，需由原管理方式处理迁移。核对原服务账号、路径和故障恢复策略，原有的 SCM 故障重启设置不会自动迁移。不要直接用 `sc.exe create` 注册普通的 `run` 命令。

## 3. 管理台、探针与机器接入

| 入口 | 本机地址示例 | 判断依据 |
| --- | --- | --- |
| `--web` | `http://127.0.0.1:49340/` | 需管理登录。普通 N3 管理端的 `/readyz` 只表示管理快照是否新鲜 |
| `--explorer` | `http://127.0.0.1:49341/` | 独立、只读、无需管理登录 |
| `--agent` | `http://127.0.0.1:49342/mcp` | 仅限本机，使用独立 Agent 令牌 |
| `--health-port 49344` | `http://127.0.0.1:49344/` | `/livez` 检查进程存活，`/healthz` 和 `/readyz` 评估节点就绪，`/metrics` 提供指标 |

前三项默认关闭，只指定端口不会开启它们。多实例要分别配置管理、浏览器、Agent、健康、P2P 和 RPC 端口，以及独立目录、令牌和策略文件。管理入口保留回环绑定，远程登录见[SSH 隧道](admin-console.md#ssh-tunnel)。Web 访问策略不修改主机 SSH、系统账号或防火墙。

普通 N3 管理台的 **系统集成** 读取 `GET /api/integrations`。先核对运行环境、网络和角色，再看 **本次启动的服务**、**节点就绪检查** 与 **版本与升级**。显式指定 `--health-port` 时，节点在启动签名服务前保留端口，无法绑定会退出。若仅有独立的 `[telemetry.metrics]` 指标端口被占用，节点仍可启动，集成报告中的该行是 `unavailable`。健康、指标和状态同步服务显示实际绑定的端口，包括系统分配的临时端口。页面不主动探测端口、Webhook 投递或主机服务注册。复制命令时会优先使用报告中的实例名，未知时填入 `node`。执行前核对名称、作用域和服务账号，并替换路径占位符。私网与 NeoFS 使用各自的监控页。

不用 Web 时，获授权的本机 MCP 客户端也可通过无参工具 `neo_get_integrations` 获取 `runtime`、`services`、`readiness` 和 `upgrade`。`runtime.service_name` 来自运行环境，通常是 `lab` 这样的实例名。用 `neo-node service status --name lab` 在主机核实完整注册名。`upgrade=null` 表示升级记录不可读，不能据此断定没有手工计划。

监控脚本默认不请求此报告。普通 N3 节点加 [`--integrations`](AGENT_GUIDE.md#agent-integrations) 后，每行在 `integrations` 下按服务 ID 列出启动状态与端口等信息，省略主机和地址。`readiness.same_height` 只比较本轮两份新鲜样本的高度。私网管理器和 NeoFS 使用各自的专用模式。

**回滚候选程序** 对应 `upgrade.rollback_available`。面板只检查记录中摘要不同的备份文件是否存在。回滚后两份摘要相同时，即使备份还在，页面也会显示“未找到候选”。操作前请在主机核验文件内容、剩余空间和待执行计划。

### Agent 初始化与控制边界

`neo-node agent init --dir <新目录>` 要求父目录已存在，生成 `read.token` 和 `mcp.json`，输出 `endpoint`、`node_args` 和 `client_config`。按输出的参数启动节点。把 `mcp.json` 中的 `mcpServers.neo-rs` 配置合入本机 MCP 客户端，保留其他条目。自定义 `--port` 后，节点、客户端与监控脚本必须使用同一端口。初始化本身不会启动监听、注册客户端或改写已有目录。

Unix 目录和文件权限分别为 `0700` 和 `0600`。Windows 目录仅授予创建账号访问。不同账号部署时，请为节点和客户端各自安全提供所需的令牌文件，核对路径与读取权限。更换令牌后重启两端。Web 管理令牌、Agent 只读令牌及控制令牌要彼此独立。

需要受限控制时，在创建新目录时加 `--with-control`。仅另行生成 `control.token` 并给出额外的 `--agent-control-token-file` 参数，生成的 MCP 客户端仍只读。普通节点可授权本地交易暂扣、释放本实例暂扣、正常复验或短时暂停就绪探针。私网可授权单个测试验证人的启停，NeoFS 仅可查询。Agent 不能签名、解锁钱包或安装主机服务。控制结果不明时先查询，禁止自动重发。

同启 Web 时二者共享访问策略。绑定 TOTP 后原有 Agent 访问暂停。要保留监控，首次必须同启 `--web --agent`，在 **访问安全 → 二次验证** 选择 **授权只读监控** 并重新验证。审批后仅专用只读令牌有效，控制令牌不能查询。以后单独启动 Agent 仍须使用同一策略文件。详见[权限、撤销与失败处理](AGENT_GUIDE.md#agent-policy)。

## 4. 按业务确认是否可用

从快照启动后，先在 **角色与服务** 或 `neo_get_node_status` 核对 `snapshot_history`。`compact_through` 是精简历史的最后一个高度。导入记录缺失时来源未知。当前就绪和导入时的索引设置都不能证明旧交易的原始见证、回执或转账记录仍齐全。

若依赖 StateReads，对照预检的 `history.state_reads.coverage` 与实际恢复的 [`snapshot_history.state_reads.coverage`](admin-console.md#ncsp-import-history)。接收方未启用该索引时会跳过它。`continuous_from` 是截至导入高度的最后一段连续记录的起点，不能用它代替收款扫描起点。

- **交易所**。用 [`--role exchange`](EXCHANGE_DEPLOYMENT.md) 和独立认证 RPC，保持节点无钱包。先核对网络、已提交高度及日志和代币索引覆盖。用 `neo_get_transaction_statuses` 查询交易，再按区块核实实际转账、资产、收款人、原始金额与确认数。`confirmed` 只表示收录，`HALT` 仍须匹配转账事件。`FAULT` 不入账，证据冲突或缺项时保留检查点复核。`not_found` 仅表示本机未见，不能据此再次提现。
- **收款流水**。用 [agent_scan.py 与 agent_receipt.py](AGENT_GUIDE.md) 只读核对。要把候选交给业务系统，可用 [agent_outbox.py](EXCHANGE_INTEGRATION.md) 在同一笔 SQLite 事务中保存整页候选和检查点。业务方按事件去重，持久化后再确认收件。只有显式 `deliver` 会向业务接收端发起投递。确认收件不代表已入账。
- **候选人与共识**。在 **角色与服务** 或 `neo_get_consensus_status` 核对资格、签名高度和最新轮次。已提交高度为 H 时只使用 H+1 的当前进度。旧配置单独启用的本机 dBFT 服务也可提供轮次，不能据此推断当选身份。超过 5 秒的轮次不用于交接。维护前核对其余席位能否达到法定人数。观察候选人、委员会成员与实际验证人的职责见[节点角色](NODE_ROLES.md)。
- **Oracle 和状态验证人**。从管理台 **系统集成** 或 `neo_get_integrations` 核对 `role_sample_current` 和链上名单。`/metrics` 的 `neo_node_role_ready` 反映本机状态。一起看 `neo_node_role_required_signatures`、`neo_node_role_pending` 和[任务进度](AGENT_GUIDE.md)。例如四个席位需要三签时，一台在线的节点可以完成本机投票，其他节点的已验证状态根高度仍可能停滞。此时先核对余下席位的同步、连接和签名情况。Oracle 则按请求查响应交易和回调结果，单次转发成功不能证明回调执行成功。
- **委员会治理**。用 `--role council --web` 从 **系统集成** 核对高度 H 的委员身份和本机权限，进入 **本机审阅**。只读解析和可选 AI 解读无需钱包。`--role council --agent` 可独立使用 [`neo_review_council_transaction`](AGENT_GUIDE.md#council-review)。值班交接时核对网络、交易与区块哈希、参数变化、费用及剩余签名。按[委员会补签指南](COUNCIL.md)绑定一个成员账户后，服务启动参数中加入 `--admin-signing`，沿用固定的管理令牌文件、访问策略和工作目录。不要传启动钱包密码。签名人必须在浏览器逐笔核对并通过二次验证。手动粘贴的交易可复制补签结果。Neo3Scan 提案需主动加载，签名后向站点提交还要单独确认。管理台不广播，Agent 没有签名权限。交易所、共识等节点也可从[交易池核对已签齐的委员会交易](COUNCIL.md#mempool-review)，按需请求治理影响分析，再独立决定是否暂扣。
- **NeoFS**。在 Linux 上准备官方 `neofs-node`、存储身份、FS 链端点和分片。按[存储节点流程](NODE_ROLES.md#neofs-storage)运行 `--check-config`，再交给服务管理器。不能通过 Windows SCM 注册此角色。`--web` 查看存储与入网，`--agent` 只提供 `neo_get_neofs_status`，不接受控制令牌、`--explorer` 或 N3 自动升级。区分本地健康与 Netmap 在线，正式接入前再从独立客户端验证对象读写。

## 5. 容器与升级

- [Kubernetes 单节点示例](../deployment/k8s/README.md)提供主网 `full` 角色、配置文件、仅 P2P 的 Service 和持久卷。用 `kubectl kustomize deployment/k8s` 本地查看清单。探针从容器内访问回环，默认不启用 RPC、Web、Agent 或签名。
- [交易所只读 Agent](EXCHANGE_INTEGRATION.md#compose-agent)通过 `deployment/exchange/compose.agent.yml` 为每台网关配置独立令牌，按需在同一网络命名空间内运行监控、回执、扫描或收件箱命令。基础配置不开放 Agent 端口。
- [交易所双节点监控](EXCHANGE_DEPLOYMENT.md#7-monitor-both-exchange-gateways)把已有 Compose 文件与 `deployment/exchange/compose.monitoring.yml` 叠加。两台网关各自加载 RPC 服务端 PEM 和只读凭据。按[离线告警规则验收](../deployment/exchange/monitoring/README.md)验证阈值和静默窗口。Prometheus 在容器网络分别采集 A 和 B，宿主机用 `127.0.0.1:9092` 访问，避开网关 B 的 `9091`。Grafana 用 `127.0.0.1:3000`，独立保管管理密码。

容器内由部署平台管理进程。根镜像以 `neo`（UID 10001）运行，普通 N3 默认健康端口为 8080，根 Compose 示例为 9090。回环地址指容器内部，单靠 `-p` 不能访问容器回环上的 Web、Agent 或浏览器。私网与 NeoFS 需要替换普通 N3 健康检查或使用 `--no-healthcheck`。参见[容器示例](DEPLOYMENT.md)。

- **由平台更新**。只读镜像、系统包、受保护的静态 systemd 模板和 Windows 的 Program Files 服务安装，建议由部署者替换镜像或程序。保留数据、钱包和配置，逐台切换并复查就绪与区块进度。
- **由节点更新**。仅对可写且独立的普通 N3 安装选择 `--autoupgrade`。服务账号必须能写入安装目录及专用升级目录。`service plan/install` 未给出 `--upgrade-dir` 时会为自动升级补上 `<工作目录>/upgrades`。只用 `--supervise` 会观察手工计划，不会自动检查新发行版。手工计划优先，建议始终显式指定同一升级目录。
- **确认与恢复**。用 `neo-node upgrade status --upgrade-dir /实际升级目录 --json` 查看记录。`staged` 表示已交接，须复核运行版本和链上进度。观察期内部分启动失败可触发自动回滚，后来新增的手工计划仍可能在重启后执行。手动执行 `upgrade rollback` 成功会清除同目录的计划。进程仍在运行但停滞时需人工处理。回滚程序不恢复链数据。停机、手工计划与回退步骤见[升级指南](UPGRADE_GUIDE.md)。
