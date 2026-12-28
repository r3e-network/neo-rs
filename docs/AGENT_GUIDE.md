# 外部 Agent 接入与运维指南

用 `--agent` 让同机的 MCP 客户端读取节点状态。默认只读，独立控制令牌只允许与当前进程相关的操作。普通 N3 节点可暂扣交易、解除 Agent 自己的暂扣、发起复验、限时暂停和恢复就绪报告。私网管理进程只允许操作单个测试验证人。NeoFS 仅提供监控。两种令牌都不能操作钱包、解锁、签名、改写配置、重启宿主服务或直接广播交易。

| 入口 | 用途 |
| --- | --- |
| `neo-node … --agent --agent-token-file PATH` | 在节点进程上开设 `http://127.0.0.1:49342/mcp`。只指定 `--agent-port` 不启动服务。 |
| `neo-node mcp --agent-url URL --token-file PATH` | 由客户端启动的本机 stdio 适配器，连接上一行的服务。 |
| `neo-node mcp --rpc URL` | 旧版只读 RPC 快照模式，提供高度、基础状态、金额格式化、文本包装和地址解析。不能和 `--agent-url` 混用。 |
| 在 `[rpc]` 下设置 `enable_mcp = true` | 在已开启的 RPC 端口启用另一套 `/mcp` 和发现路由。沿用 RPC 认证及对应工具，不使用独立 Agent 的令牌。 |

独立入口无需 `--web`、`--explorer`、`--autopilot`、AI 模型或 RPC 服务。可用工具随实际启动的服务变化。只有 `--web` 才开启[管理控制台](admin-console.md)。普通 N3 节点、`devnet` 管理进程和 `--role neofs` 存储进程各自提供独立的工具目录。必须先发现当前连接的工具。stdio 和原有的 RPC MCP 路由需要 `mcp` 编译功能。独立 Agent 服务端需要 `admin` 和 `mcp`。

## 1. 用只读令牌启动

### 从发布包开始

从[发布页](https://github.com/r3e-network/neo-rs/releases)下载与平台匹配的原生包。Web 轻客户端包不含节点程序。

| 平台 | 文件名后缀 |
| --- | --- |
| Linux x64 / ARM64 | `-x86_64-unknown-linux-gnu.tar.gz` / `-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Apple 芯片 / Intel | `-aarch64-apple-darwin.tar.gz` / `-x86_64-apple-darwin.tar.gz` |
| Windows x64 | `-x86_64-pc-windows-msvc.zip` |

解压到空目录，进入同时含节点程序、`scripts/` 和 `docs/` 的 `neo-rs-<版本>-<平台>` 子目录。在此目录打开两个终端，第一个运行节点，第二个查询状态。先用下表命令确认节点支持 `--agent`、监控脚本支持 `--integrations`。后文若写作 `neo-node`，请按下表替换程序路径或将程序加入 `PATH`。

| 终端 | 节点帮助 | 只读监控脚本帮助 |
| --- | --- | --- |
| Linux / macOS | `./neo-node --help` | `python3 -B scripts/agent_monitor.py --help` |
| Windows / PowerShell | `.\neo-node.exe --help` | `python -B .\scripts\agent_monitor.py --help` |

这些客户端只依赖 Python 3 标准库，其中交易队列需要 Python 自带的 SQLite 模块。请保留同一版 `scripts/` 目录，席位比对、委员会审阅和收款脚本会导入 `agent_monitor.py`，续扫脚本还会导入 `agent_receipt.py`。Windows 请按安装方式将下文的 `python3` 换成 `python` 或 `py -3`。已有令牌并使用内置 stdio 适配器时可以不用 Python。

若从源码构建，在仓库根目录执行 `cargo build --locked --release -p neo-node`。默认构建和 `full` 均包含 `admin`、`mcp`。此时使用 `./target/release/neo-node` 或 `.\target\release\neo-node.exe`，脚本命令仍从仓库根目录执行。

<a id="agent-keys"></a>
### 创建私有令牌文件

在第一个终端按平台选择一组命令。先准备父目录，`agent init` 会新建末级目录。已有令牌时只设置 `keys` 为实际目录，跳过初始化。以下示例假定节点和可信的本机客户端由同一账户运行。

**Linux / macOS**

```sh
keys="$HOME/.config/neo-rs/agent"
mkdir -p "$HOME/.config/neo-rs"
./neo-node agent init --dir "$keys"
```

**Windows / PowerShell**

```powershell
$keys = Join-Path $env:LOCALAPPDATA 'neo-rs\agent'
[System.IO.Directory]::CreateDirectory((Split-Path -Parent $keys)) | Out-Null
.\neo-node.exe agent init --dir $keys
```

`agent init` 生成 `read.token` 和 `mcp.json`，以 JSON 返回节点参数、端点和客户端配置路径，不启动监听。载入 `mcp.json` 前确认其中的程序路径可信。`--port` 同时设置客户端配置和输出的节点参数。只有加 `--with-control` 时才另建 `control.token`，生成的 MCP 客户端保持只读。已有目录不会被接管。成功后直接[启动节点](#agent-run)，无需再手工生成令牌。服务账号权限见[系统集成](SYSTEM_INTEGRATION.md)。

### 手工生成令牌

仅在不使用 `agent init` 时选择以下方式。每个文件只放一行 **32–128 个可见 ASCII 字符**，不含空白或 BOM，末尾可有一个 LF 或 CRLF。文件须是普通文件。Unix 要求组和其他用户的权限位均为零，建议 `0600`。Windows 上需自行设置 ACL。

以下两种方式任选其一，均使用 Python 3 的 `secrets` 生成 64 个随机十六进制字符。令牌只写入新文件。请将目录放在源码、镜像构建上下文、钱包和链数据目录之外。已有凭据时直接使用原路径，避免重复创建。

**Linux / macOS**

```bash
keys="$HOME/.config/neo-rs/agent"
(
  set -e
  umask 077
  mkdir -p "$keys"
  python3 -c 'import secrets, sys; open(sys.argv[1], "x", encoding="ascii").write(secrets.token_hex(32))' "$keys/read.token"
)
```

**Windows / PowerShell**

使用一个新建的本地 NTFS 目录。先限制继承权限，再创建凭据文件。

```powershell
$keys = Join-Path $env:LOCALAPPDATA 'neo-rs\agent'
New-Item -ItemType Directory -Path $keys -ErrorAction Stop | Out-Null
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
icacls.exe $keys /inheritance:r /grant:r "*$($sid):(OI)(CI)F" | Out-Null
if ($LASTEXITCODE -ne 0) { throw '无法设置私有目录权限' }
python -c "import secrets, sys; open(sys.argv[1], 'x', encoding='ascii').write(secrets.token_hex(32))" "$keys\read.token"
if ($LASTEXITCODE -ne 0) { throw '未创建令牌文件' }
```

**每个新终端只需重新执行对应代码块的第一行**，恢复 `keys` 目录变量。若已有令牌，请改用实际目录和文件名。创建或权限设置失败时先核对目录，避免覆盖旧凭据。

需要控制权限时，将文件名换成 `control.token`。Linux 和 macOS 重新执行上面的子 shell 以保留 `umask 077`。Windows 在已限制权限的目录内只重跑生成文件和检查退出码的两行。只读、控制和 Web 管理令牌分别生成。若客户端还可以读取宿主机文件，应使用独立的系统账户，只给它部署对应权限的私有令牌副本。请勿把令牌值写入命令行、客户端 JSON、对话、日志或截图。

<a id="agent-run"></a>
### 运行已有节点或创建本机示例

已有 N3 或 NeoFS 节点时，在原启动参数中追加 `--agent --agent-token-file "$keys/read.token"`，先附加 `--check-config` 做预检，再按正常运维流程重启。保留原来的身份、网络、存储和钱包参数。不要另启一个进程占用同一账本。

若管理台已绑定验证器，首次接入还需同启 `--web`，按[访问策略](#agent-policy)授予只读监控权限。保存后可只开 `--agent`，继续使用同一份策略文件。绑定期间不能使用控制令牌。

首次体验时，在解压后的程序目录中新建 `agent-demo.toml`，按 UTF-8 保存。该配置使用内存账本、私网标识 `99102612`、空种子和回环 P2P，关闭 RPC 和自动快速同步，无需钱包。只指定 `--role dev` 不会设置这个私网标识。请使用没有其他节点环境变量覆盖的终端。

```toml
role = "dev"

[network]
network_magic = 99102612

[rpc]
enabled = false

[p2p]
seed_nodes = []
listen_address = "127.0.0.1"
min_desired_connections = 0

[storage]
backend = "memory"

[fast_sync]
auto = false
```

在第一个终端按平台执行。第一条检查配置并退出，通过后再运行第二条，保持前台运行。预检通过后仍须确认监听端口实际可用。

**Linux / macOS**

```sh
./neo-node --config ./agent-demo.toml --listen-port 49343 --no-fast-sync --agent --agent-token-file "$keys/read.token" --check-config
./neo-node --config ./agent-demo.toml --listen-port 49343 --no-fast-sync --agent --agent-token-file "$keys/read.token"
```

**Windows / PowerShell**

```powershell
.\neo-node.exe --config .\agent-demo.toml --listen-port 49343 --no-fast-sync --agent --agent-token-file "$keys\read.token" --check-config
.\neo-node.exe --config .\agent-demo.toml --listen-port 49343 --no-fast-sync --agent --agent-token-file "$keys\read.token"
```

示例节点只有创世块，`current_height=0`、`block_count=1`，不会自动出块。`49343` 是 P2P 端口。Agent 默认监听 `127.0.0.1:49342`，启动日志中可查 `local Agent MCP listener ready` 的 `address`。若在预检和启动命令中加 `--agent-port 49352`，请将客户端 URL 改为 `http://127.0.0.1:49352/mcp`，Python 脚本传 `--port 49352`，席位比对脚本则在对应的 `--node` 后填写 `49352`。同机多实例应分开配置端口、策略文件和令牌。

### 第一次只读查询

在第二个终端从同一解压目录执行。以下命令使用示例的令牌目录、私网标识和默认端口。

```sh
keys="$HOME/.config/neo-rs/agent"
python3 -B scripts/agent_monitor.py --token-file "$keys/read.token" --network-magic 99102612 --integrations
```

```powershell
$keys = Join-Path $env:LOCALAPPDATA 'neo-rs\agent'
python -B .\scripts\agent_monitor.py --token-file "$keys\read.token" --network-magic 99102612 --integrations
```

核对 `ok=true`、`network_magic=99102612` 和 `integrations.services.agent.port=49342`。刚启动时，监听可能先于第一次健康采样就绪。若 `uncertain` 出现 `node_sample` 或 `readiness_sample`，且 `sample_status=unavailable`，稍后重查，或在上述监控命令末尾加 `--watch 1 --count 5`。只有拿到新鲜样本后再看 `integrations.readiness.healthy`。本例未单独开启 HTTP 健康端口，因此 `listener_configured=false` 时仍可通过 Agent 读取就绪状态。详见[定时采样](#agent-monitor)。

## 2. 从 MCP 客户端接入

### 首选 stdio

将以下条目并入支持 `mcpServers` 格式的宿主配置。若宿主的 `PATH` 中没有节点程序，将 `command` 改为解压出的可执行文件绝对路径。不要依赖终端的工作目录或命令别名。`--token-file` 使用宿主进程可读的绝对路径。按实际用户替换示例路径，JSON 字符串通常不会展开 `$HOME`。Windows 可写成 `C:/Users/Alice/AppData/Local/neo-rs/agent/read.token`。

```json
{
  "mcpServers": {
    "neo-local": {
      "command": "neo-node",
      "args": [
        "mcp",
        "--agent-url", "http://127.0.0.1:49342/mcp",
        "--token-file", "/home/alice/.config/neo-rs/agent/read.token"
      ]
    }
  }
}
```

适配器只连接明确写出的回环 IP、非零端口和 `/mcp` 路径，禁用代理、重定向和自动重试。节点监听 IPv4 `127.0.0.1`，请使用上面的数值地址。容器内的回环指向该容器自身。客户端关闭标准输入只结束适配器，节点继续运行。

手工验证时，可在另一个终端设好 `keys` 目录后运行以下命令。输入和输出各为每行一个 UTF-8 JSON 对象。测试结束后在该终端按 Ctrl+C 退出适配器，再运行 Python 脚本。

```sh
neo-node mcp --agent-url http://127.0.0.1:49342/mcp --token-file "$keys/read.token"
```

使用 `2025-11-25` 的客户端按顺序发送以下各行。初始化响应包含 `serverInfo.readOnly`。初始化通知不带 `id`，不会产生输出行。最后一条应返回当前运行配置的摘要，可确认 `role`、`network_magic`、`rpc`、`web` 和 `explorer`。

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"node-monitor","version":"1.0"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"ping"}
{"jsonrpc":"2.0","id":3,"method":"tools/list"}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"neo_get_runtime_config","arguments":{}}}
```

### 直接 HTTP 与版本发现

独立端点只接受 `POST /mcp`，每次一个 JSON-RPC 2.0 请求。没有 Web 会话、SSE 流、批量请求、资源订阅或服务端回调。请求 `id` 使用整数或不超过 512 字节的字符串。除 `notifications/initialized` 外，调用都要带 `id`。通知成功返回 HTTP 202 空正文。

- 连接地址和 `Host` 均使用实际监听的 `127.0.0.1:端口`。设置 `Content-Type: application/json` 和 `Accept: application/json, text/event-stream`，不设置 `Content-Encoding`。每次从私有文件读取或由安全的凭据管理器注入 `Authorization: Bearer …`。
- 不发送 `Origin`、`Cookie`、`Forwarded` 或 `X-Forwarded-For`。请在节点所在环境运行客户端，不要向公网发布端口。
- `2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05` 使用上面的初始化流程。检查服务返回的 `protocolVersion`，后续 HTTP 请求可在 `MCP-Protocol-Version` 中说明协商版本。
- `2026-07-28` 使用 `server/discover`。每次请求都带 `MCP-Protocol-Version: 2026-07-28`、与 `method` 相同的 `MCP-Method`，以及下例的 `params._meta`。`tools/call` 还要带与 `params.name` 相同的 `MCP-Name`。stdio 适配器会据元数据生成这些头。

下面的普通 N3 节点示例可另存为 `agent_status.py`。在 Linux 或 macOS 运行 `python3 agent_status.py "$keys/read.token"`，Windows 运行 `python agent_status.py "$keys/read.token"`。它只打印本机网络标识、已提交高度和状态建议代码。自定义端口时同步修改 `HTTPConnection` 中的 `49342`。

```python
import http.client
import json
import sys
from pathlib import Path

token = Path(sys.argv[1]).read_text(encoding="ascii")
if token.endswith("\n"):
    token = token[:-1]
if not 32 <= len(token) <= 128 or any(not "!" <= ch <= "~" for ch in token):
    raise ValueError("Invalid Agent token file")
version = "2026-07-28"
meta = {
    "io.modelcontextprotocol/protocolVersion": version,
    "io.modelcontextprotocol/clientInfo": {"name": "node-monitor", "version": "1.0"},
    "io.modelcontextprotocol/clientCapabilities": {},
}

def send(seq, method, **params):
    headers = {
        "Authorization": "Bearer " + token,
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
        "MCP-Protocol-Version": version,
        "MCP-Method": method,
    }
    if method == "tools/call":
        headers["MCP-Name"] = params["name"]
    body = {"jsonrpc": "2.0", "id": seq, "method": method, "params": {"_meta": meta, **params}}
    conn = http.client.HTTPConnection("127.0.0.1", 49342, timeout=15)
    try:
        conn.request("POST", "/mcp", json.dumps(body), headers)
        response = conn.getresponse()
        if response.status != 200:
            raise RuntimeError(f"HTTP {response.status}")
        reply = json.load(response)
    finally:
        conn.close()
    if reply.get("jsonrpc") != "2.0" or reply.get("id") != seq:
        raise RuntimeError("Mismatched MCP response")
    if "error" in reply:
        raise RuntimeError(reply["error"]["code"])
    result = reply["result"]
    if result.get("isError"):
        raise RuntimeError("Agent tool failed")
    return result

info = send(1, "server/discover")
if version not in info["supportedVersions"] or "tools" not in info["capabilities"]:
    raise RuntimeError("Incompatible Agent service")
if not any(t["name"] == "neo_get_node_status" for t in send(2, "tools/list")["tools"]):
    raise RuntimeError("No node status tool")
reply = send(3, "tools/call", name="neo_get_node_status", arguments={})
status = json.loads(reply["content"][0]["text"])
print(status["network_magic"], status["current_height"], status["reason"])
```

发现结果含 `resultType="complete"` 和 `_meta["io.modelcontextprotocol/serverInfo"]`。按实际令牌调用 `tools/list` 获取可用工具及 `inputSchema`，目录为 `cacheScope="private"`、`ttlMs=0`，每次使用前按当前凭据读取。`tools/call` 的 `arguments` 必须是对象，无参数传 `{}`。

## 3. 监控节点和共识

| 只读工具 | 建议检查 |
| --- | --- |
| `neo_get_runtime_config` | 本次启动的角色、RPC、Web、浏览器、存储后端和共识配置。`autoupgrade` 表示请求开启，`autoupgrade_active` 表示当前受监督进程已获分配检查任务。两者不同应检查升级目录和监督器日志。已保存但尚未重启的配置在管理台查看。 |
| `neo_get_integrations` | 操作系统与服务托管范围、启动端口、角色就绪情况和升级记录。仅报告本地观测，未确认外部访问或 Webhook 投递。 |
| `neo_get_upgrade_status` | 最近一次升级检查、手动计划与触发高度、回滚候选程序。历史记录不代表本次进程已启用检查。此查询不会下载或安装版本。 |
| `neo_get_readiness` | 和 HTTP 探针使用同一组阈值与检查。`http_status` 是判定结果，`listener_configured` 表示本次启动至少成功绑定一个健康或指标端口。端口可达性须从实际探测位置验证。指定身份时，只有 `role_sample_current=true` 才能将 `role_status` 视为本次高度的观察。 |
| `neo_get_validator_set` | 以当前本地账本为准，返回 `signing_height`、有序的 `validators` 公钥与索引、`quorum`、`view0_primary`。有 RPC 时遵守 `getnextblockvalidators` 的禁用设置。 |
| `neo_get_block_count` | 含创世块的区块数，等于已提交高度加一。 |
| `neo_get_node_status` | 链尖、采样时间、角色状态、索引、交易池计数、见证与模拟线程负载、`reason` 和 `next_check`。 |
| `neo_get_sync_status` | 区块头落后量、同伴报告高度、状态根和索引游标。空值表示缺少证据。 |
| `neo_get_consensus_status` | 本机身份是否当选、实际签名高度、dBFT 视图与票数。 |

普通 N3 节点的 `neo_get_node_status` 和 `neo_get_sync_status` 都会返回顶层 `sync_progress`。监控脚本输出在 `node.sync_progress`。旧节点可能没有这个字段，尚未采样时可以为 `null`。用 [进度字段表](fast-sync.md#observe-sync-progress) 解释各阶段的 `done`、`total`、`unit` 和 `download`，切换阶段后重新计算趋势。`p2p` 的 `target_height` 是可变的估计高度。脚本额外标出 `same_height`，为 `false` 时本次进度和账本采样高度不同。`stale=true` 时只保留历史计数供诊断，不能据此推断节点正在追赶或已卡死。

启动下载和恢复期间，正常 Agent 服务可能还没开始监听。此时可在节点主机执行 `neo-node sync-status --storage ./data/mainnet --json`，替换成实际存储目录。再加 `--follow` 时每行输出一份 JSON，样本内容或过期标志变化才会输出。该命令不启动网络服务。若开启了 `--web`，管理员也可登录查看只读进度。不要将阶段完成或监听端口可达当成交易所可入账或共识节点可签名的条件。

先核对 `network_magic` 与预期部署，再比较连续样本的 `current_height`、`tip_hash`、`header_lag` 和 `sample_status`。若 `sample_status` 为 `unavailable`、`stale` 或 `height_changed`，等下一轮采样。`null` 不能当作零票、空交易池或角色落选。`fast_sync=true` 或区块头尚未追平时先排查同步。`reason` 可用于分类，`next_check` 供管理员阅读。

普通 N3 节点的 `neo_get_node_status` 和 `neo_get_sync_status` 返回 `state_local_root_index` 和 `state_validated_root_index`，对应 JSON-RPC `getstateheight` 的 `localrootindex`（本机状态根高度）和 `validatedrootindex`（带状态验证人见证的最高根高度）。`null` 表示缺少相应高度，0 是创世块。`agent_monitor.py` 只保留后者为 `node.state_validated_root_index`。签名高度可以跳跃，核对某个高度 H 时请查 `getstateroot(H)` 的 `witnesses`，或查看该块转账结果的 `state_root_validated`。

可从上述两个 MCP 结果的 `snapshot_history` 或 `agent_monitor.py` 输出的 `node.snapshot_history` 核对最近一次完成的 [NCSP 导入](fast-sync.md#restore-role-indexes-with-ncsp-v4)。实时采样过期时监控脚本仍保留这份历史记录。节点会检查记录的网络和导入高度对应的区块哈希。对象缺失或为 `null` 时来源未知。

- `height` 是导入完成时的高度。`ledger_from` 是保留的首个非创世区块头高度，`compact_through` 是精简历史的最后一个高度。v4 也可能继承早期的精简区间。
- v4 可带 `source`。用 `source.snapshot_id` 对照原包的逻辑内容，包括本机未启用的索引。仅改变压缩级别或分帧不会改变这个值。核对实际文件和签名方时，将 `source.package_sha256` 与[经审核的原包摘要](fast-sync.md#pin-the-approved-v4-file)比较，将 `source.operator_key_sha256` 与原始公钥字节的摘要比较。`source.contract_state_sha256` 和 `source.contract_state_rows` 只覆盖合约状态行，不能证明历史交易已逐笔执行。
- `source.indexes` 可包含 `application_logs`、`tokens_tracker` 和 `state_reads`。每项的 `rows` 包括元数据行。用 `sha256` 与[独立重放的索引摘要](NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes)比对。这里记录原包里非空的索引，本机可能未启用。旧记录没有此字段时，不能推断索引缺失。
- `application_logs.verified_from` 是导入时核对的回执区间起点，`null` 表示未确立区间。`tokens_tracker.transfers` 只说明是否启用了转账索引。恢复扫描前还要检查当前索引进度、保留限制和业务检查点对应的实际回执。
- v4 的 `snapshot_history.state_reads.coverage` 来自实际恢复的 StateReads 索引。[离线预检](CLI_USAGE.md#choose-an-ncsp-package)中的 `history.state_reads.coverage` 描述包内记录，接收方可能未启用该索引。缺少 `coverage` 时覆盖范围未知。

例如导入高度为 8，`continuous_from=6`、`covered_blocks=5`、`ranges=2` 表示最后一段从 6 连续到 8，两段共记录了 5 个高度。已记录的空读取集也计入，包含创世块时从 0 计数。摘要没有列出较早区间的具体位置，不能把缺口当成空读取集，也不能据此判断交易回执或转账记录是否完整。

使用[本地策略](SYSTEM_INTEGRATION.md#ncsp-service-policy)接收 v4 后，查看 `snapshot_history.source.assurance`。旧记录和未使用策略的导入可能没有此项，不能据此判断是否有签名。

- `root_authority=state_validator` 要求状态验证人签名。`pinned_checkpoint` 允许使用独立核准的检查点，至少需要两台不同的 RPC 主机。`rpc_origins` 按主机去重，运营方是否独立仍需人工确认。以 `state_validator_witness` 判断导入时是否验过该高度的见证。即使之后收到签名，导入记录也不会更新。
- `matched_indexes` 只列导入时与策略摘要比对过的原包索引。空数组表示没有指定比对项。它不代表本机已启用的索引或当前覆盖范围。
- `proof=null` 表示未记录合约状态证明。若有证明，`scope=contract_state_only`，`proven_rows` 应等于 `source.contract_state_rows`。`mode=single` 表示单帧，`mode=shards` 另列已验证分片数 `verified_shards` 和每片行数上限 `rows_per_shard`。按独立核准的值复核程序验证键 `vkey` 和验证器摘要 `verifier_sha256`。证明范围不包括主链归属、回执或转账历史。

`neo_get_node_status` 和 `neo_get_consensus_status` 的新鲜样本可包含 `consensus_recovery`。监控脚本会在 `node` 和启用的 `consensus` 下分别保留该对象。`enabled` 指看门狗的自动处置开关。结合 `heartbeat_age_ms`、`height_age_ms`、`last_action` 和 `retry_in_ms` 区分同伴断开、停高、任务无响应和退避。`peer_retries`、`recovery_requests`、`restarts` 只统计本进程的补连、成功排队的恢复请求和共识任务重启。出现 `exhausted` 时请转人工核实。缺少该对象时不能推断运行正常。参见[共识值守](NODE_ROLES.md#consensus-recovery)。

`neo_get_mempool` 的 `counts.witness_bans` 给出本机当前隔离的见证版本数。超时本身不能证明无效或恶意。Agent 的读写令牌都不能列举、延长或解除这些隔离。遇到重复超时，先核对链上结果和节点负载，再请管理员从[见证超时列表](admin-console.md#witness-timeouts)复核。

`neo_get_node_status` 的新鲜样本也包含下述两组计数，`agent_monitor.py` 将它们保留在 `node` 下。值班轮询只需读取节点状态，无需枚举交易。旧节点可以缺少这些字段，采样过期后脚本会移除这两组计数。字段缺失时不能推断线程空闲。

`neo_get_mempool` 和 `neo_get_node_status` 的 `witness_workers` 和 `trial_workers` 分别反映进程共享的自定义见证验证负载和应用模拟负载。两组各自限额，不随筛选或分页改变范围。查看 `in_flight` 占用的线程数与总容量 `capacity`，其中 `overdue` 项已过调用方的截止时间，最长超出 `oldest_overdue_ms` 毫秒。`deferred_total` 累计本次启动以来该组暂缓处理的次数，含同一签名版本仍在同组处理时的重复请求。未初始化时五项均为零。比较连续采样可判断负载变化，无法据此识别交易或统计隔离数。

<a id="block-vm-activity"></a>
`neo_get_mempool` 与新鲜的 `neo_get_node_status` 样本可带有 `block_vm_activity`。`agent_monitor.py` 在 `node` 下保留此字段，采样过期后移除。缺失时没有当前读数。`tracked` 为本节点跟踪中的区块应用 VM 调用数，`oldest_ms` 为最长已运行毫秒数，`slow_total` 和 `untracked_total` 分别累计已结束的慢调用与缺少跟踪位置的调用。最长一项达到 30 秒时才会同时给出 `oldest_block` 和 `oldest_txid`，其余时间两者为 `null`。这包括推测、重算和重放，可能与当前账本高度不同。请另查交易结果。不要把该字段用于自动隔离、跳块、重签或重启。

升级交接后，用 `neo_get_upgrade_status` 核对运行版本 `version`、上次升级时间 `last_upgraded_at_ms` 和回滚时间 `last_rollback_at_ms`。`autoupgrade.result=staged` 仅说明已交接。`rollback_available=true` 表示记录中的备份文件存在，且记录的备份摘要与当前程序摘要不同。查询不校验文件内容或剩余空间。回滚成功后两份摘要可能相同，即使备份仍在也会返回 `false`。子进程未能启动时，Agent 和 Web 均无法用于恢复，请按[主机恢复步骤](UPGRADE_GUIDE.md#failed-swap)处理。

`council` 节点通过 `role_status` 报告 `observer` 或 `committee_member`。两种状态都可以[只读核对委员会交易](#council-review)。人工审批见[委员会治理](COUNCIL.md)。

设本机已提交高度为 H。对于已配置的 `candidate` 或 `consensus`，只有采样新鲜、`role_status.observed_height=H`、`dbft_state=validating` 且 `role_status.signing_height` 和 `consensus.height` 都是 H+1 时才分析当前轮。`observer`、`elected_observer`、`standby` 不会因查询而开始签名。参见[身份配置与选举](NODE_ROLES.md)。

- 比较同一高度、同一 `view` 的 `primary`、`preparations`、`commits` 和 `quorum`。`observed_seats` 包含本地席位，`height_commits` 可含旧视图或待核验记录。不要把这些数当作当前提案的有效提交票，也不要把不同节点的观察值相加。
- `missing_transactions` 持续大于零时查看交易同步。`waiting_for_view` 时查看 `requested_view`、`change_view_votes` 和同伴连通性。`block_assembled=true` 后继续确认 H+1 落账。保留签名水位和恢复记录，不根据单次采样重置共识。

<a id="council-review"></a>
### 只读核对委员会交易

[委员会审阅脚本](../scripts/agent_council.py) 可按哈希核对本机交易池中的交易，也可在委员会节点上手工输入交易。两种方式都只使用本机 Agent 的只读令牌，无需 Web、RPC、钱包或委员公钥。工具不读取提案网站、不调用模型，不会解锁、审批、签名、提交提案或广播交易。

示例使用 MainNet。请按实际网络设置 `--network`，可填 `mainnet`、`testnet`、十进制网络号或以 `0x` 开头的网络号，也可用 `--network-magic` 指定。

#### 按本机交易池中的哈希核对

启用 `--agent` 且允许模拟的普通 N3 节点都能使用 `--pending`，无需切换角色。例如，交易所值班人员想核实本机看到的一笔费率调整，可在第 2 节的 stdio 初始化后先查一页已验证交易。

```json
{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"neo_get_mempool","arguments":{"status":"verified","offset":0,"limit":25}}}
```

从 `items` 里找 `status="verified"` 且 `council_candidate=true` 的行，复制 `hash`。需要时按 `offset` 翻页。该标记只说明交易未到期，签名者、见证和调用结构符合初筛条件。它不能证明交易由现任委员会授权。列表不含 `review_revision`，也不接受 `council_candidate` 作为筛选参数。

在另一个终端进入含 `scripts/` 的目录，将下例哈希换成刚才复制的值。每次只核对一笔，`--pending` 不读标准输入。令牌目录按第 1 节调整。

```bash
keys="$HOME/.config/neo-rs/agent"
python3 -B scripts/agent_council.py --token-file "$keys/read.token" --port 49342 --network mainnet --pending 0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
```

脚本通过只读发现并核对节点网络后，调用 `neo_inspect_transaction` 确认 `hash`、`status=verified` 和 `council_candidate=true`。脚本把 `tx_hash` 和详情中的 `review_revision`（64 位小写十六进制字符串）传给 `neo_review_pending_council_transaction`，要求报告的交易哈希、版本一致且签名数恰好达到门槛。交易哈希不含见证，因此审阅后还会重新读取详情，核对版本和池中状态。一次完整核对包括只读发现、两次节点状态、两次详情和一次审阅，共 6 个请求。

成功时报告另含 `source="mempool"` 和 `review_revision`，不输出完整交易详情。看到 `revision_changed` 或 `not_reviewable` 时，重新确认交易当前是否仍在池中、状态是否允许审阅。交易离池也可能是已上链，可用 `neo_get_transaction_status` 核实。

若同一节点还启用了 `--web`，管理员可在 [Web 交易池](admin-console.md#inspecting-a-pending-council-transaction) 搜索该哈希，打开带 **委员会待核** 标记的交易，点击 **解析委员会交易**。对照网络、快照高度、区块哈希和调用参数，再按需请求 **AI 治理解读**。控制台会校验当前交易版本。MCP 报告不能换取 Web 的 `review_id`、签名授权或提交凭据。

#### 手工输入交易

仅启用 `--role council --agent` 的节点提供手工入口 `neo_review_council_transaction`。已有委员会节点可按第 1 节追加 Agent 参数，沿用原网络和账本。独立观察节点的启动示例如下。

```sh
neo-node --role council --network mainnet --agent --agent-token-file "$keys/read.token"
```

手工入口只接收一个字符串参数 `payload`，可传 N3 交易体的十六进制、Base64、标准交易 JSON 或 N3 签名上下文文本。尚未上链且未过期的交易在签名数恰好达到委员会门槛后仍可只读核对，包括已集齐的上下文。签名入口不会继续为其签名。原始交易体不含网络号，请先从可信来源核对目标网络。不要传 Neo3Scan 提案对象、网页内容、密钥或密码。

在第二个终端进入含 `scripts/` 的仓库或发布包根目录，[重新设置 `keys` 变量](#agent-keys)，把 `council-tx.txt` 换成实际文件路径。从标准输入读取一份 UTF-8 文本。下例与上面的节点命令均采用主网。如果接入[委员会指南](COUNCIL.md)中的测试网观察节点，保留该节点的配置、策略和 `--network testnet`，只追加 Agent 参数，审阅脚本也使用 `--network testnet`。

```bash
python3 -B scripts/agent_council.py --token-file "$keys/read.token" --port 49342 --network mainnet < council-tx.txt
```

也可省略 `< council-tx.txt`，执行命令后粘贴文本并在新行按 Ctrl+D。Windows PowerShell 可用下面的命令，粘贴后在新行按 Ctrl+Z 再按 Enter。

```powershell
python -B .\scripts\agent_council.py --token-file "$keys\read.token" --port 49342 --network mainnet
```

#### 核对两种方式的审阅结果

脚本确认令牌只读、网络正确、采样有效、未快速同步且区块头没有领先，才将哈希或文本交给本机节点。手工输入时还会检查委员会角色。脚本核对审阅前后两次状态与审阅结果的高度和区块哈希。已初始化创世块的单节点私网可在没有对等节点时核对本机快照。成功时输出一行 JSON，`status=reviewed`，退出码为 0。失败时输出 `status=uncertain` 和简短的 `reason`，退出码为 1。正常出块也可能导致 `tip_changed`，请核实新高度和有效期后重新审阅。脚本不会自动重试。

- 手工输入按 `{"kind":"council","source":"manual","payload":"…"}` 紧凑编码后最多 64 KiB。无需转义的 ASCII 文本最多 65,487 字节。引号、换行和多字节字符会占用更多空间。完整 MCP 请求体经 JSON 转义后还须符合 256 KiB 的 HTTP 上限。
- 先核对交易 `hash`、`committee_hash`、`threshold`、已验证的 `signature_count`、`valid_until_block` 和费用。费用和 `simulation.gasconsumed` 使用原始整数的十进制字符串，单位为 datoshi。逐项核对 `calls` 的目标合约、方法、调用标志和参数。保留整数字符串或用任意精度整数处理。
- 每项 `current` 都取自同一已提交高度，`null` 表示缺少可比数据。账户操作的基线是屏蔽状态。`designateAsRole` 返回角色编号字符串、按原顺序排列的目标节点公钥和 `role_name`，此时 `current` 是该高度的指定节点数。请将目标公钥与 `active_keys` 中的现任公钥逐项比对，即使人数不变，名单也可能变更。若下一高度已有不同的角色名单，`scheduled_keys` 会列出即将生效的公钥，值班交接时同时核对这批公钥。
- 修改出块间隔或每块 GAS 时，`issuance` 按目标间隔估算每日发行量。`daily_datoshi` 和 `proposed_daily_datoshi` 是向下取整的十进制字符串，`direction` 按取整前的速率比较。`scheduled_gas_per_block` 仅在下一高度已有不同安排时列出数值，仅调整出块间隔会沿用该安排。`issuance=null` 表示本次没有可用估算，例如未涉及发行参数、重复设置同一参数或缺少基线。
- 两种审阅、`neo_simulate_pending_transaction` 及 Web 的只读试运行在同一节点上共用一个模拟名额，最多消耗 1 GAS 的本机执行预算。已运行的 RPC 有更低上限时沿用该上限，为零时不列出审阅工具。成功的 `HALT` 仅代表本机快照试运行通过。工具报错时先检查同步、委员会、有效期和预算。
- MCP 报告保留治理目标、参数和角色公钥，不含原始交易、委员个人签名明细、签名上下文或审批凭据。策略允许时，只读和控制身份都能调用审阅工具。示例脚本只接受只读令牌。两种令牌均不能调用 Web 模型、加载 Neo3Scan、签名或提交。补签需另行按[委员会签名流程](admin-console.md#signing-and-delivery)处理尚未集齐签名的交易。

#### 核对指定名单交接

手工审阅和 `--pending` 都可在 `designateAsRole` 调用中看到 `handover`，仅适用于状态验证人（`"4"`）和 Oracle（`"8"`）。旧版可能省略该字段，`null` 表示缺少可靠依据。提供对象时，脚本用公钥名单和审阅高度 H 独立复算以下八项。字段、数值或类型不符会返回 `status=uncertain` 和 `reason=invalid_response`。

- `baseline` 为 `scheduled` 时，使用 H+1 已安排的 `scheduled_keys`，包括空名单。否则为 `active`，使用 H 的 `active_keys`。提案目标名单始终取自 `arguments[1]`。
- `baseline_nodes` 和 `proposed_nodes` 是基准和目标公钥数。两份名单各自的签名门槛为 `baseline_required` 和 `proposed_required`，按 `n - (n - 1) // 3` 计算，空名单为 0。
- `retained` 是两份名单共有的公钥数。若保留的密钥都能签名，目标名单达到门槛仍需的新增签名人数下限为 `minimum_new_signers = max(0, proposed_required - retained)`。例如，4 人中更换 2 人，目标门槛仍为 3，至少需 1 位新成员签名。
- `earliest_height` 为 H+2，假设交易在 H+1 入块并执行成功。请在实际入块后再核对生效名单和节点就绪情况。这些数字无法证明节点在线，也不能代替本笔委员会交易的签名门槛。

#### 逐项检查提案对业务的影响

| 调用 | 从 `calls[]` 读取的值与核对重点 |
| --- | --- |
| `Policy.setAttributeFee` | `arguments[0]` 是属性编号，`arguments[1]` 和 `current` 是以 datoshi 计的单价。`Conflicts`（33）乘签名者数量，`NotaryAssisted`（34）乘 `NKeys + 1`。 |
| `ContractManagement.setMinimumDeploymentFee` | 最低部署费，单位为 datoshi。单独复核合约部署预算。 |
| `Policy.setMaxValidUntilBlockIncrement` | 交易有效高度相对当前高度的最大增量，以区块计。检查提现及多签流程预留的区块数。 |
| `Policy.setMaxTraceableBlocks` | 可追溯的区块数。缩短窗口前核实补扫起点和可用归档。 |
| `Notary.setMaxNotValidBeforeDelta` | 公证交易的 `ValidUntilBlock` 与 `NotValidBefore` 之间的最大区块数。对照验证人数量和交易有效高度限制。 |
| `Policy.setTemporaryStorageMaxTTL` | 临时存储最长存活时间，单位为毫秒。核实依赖临时数据的合约操作能否按期完成。 |

例如，降低有效高度增量并缩短追溯窗口时，两个 `current` 都取自 H。H+1 的模拟按原调用顺序执行，后一步会读到前一步对临时快照的修改。即使两项都在允许的数字范围内，交换顺序仍可能使模拟失败。提案方调整调用顺序后要重新审阅。

<a id="local-rebroadcast"></a>
### 核对交易所提现的重播状态

普通节点的 `neo_get_node_status` 和示例监控脚本的 `node` 都带有 `local_rebroadcast`。旧版节点可能没有此字段，此时不能判断任务状态。只读查询不枚举用户交易，不触发重播，也不移动下一批的起始位置。

| 字段 | 运维判断 |
| --- | --- |
| `interval_secs` | 交易所角色缺省为 30 秒。显式设 `[mempool] rebroadcast_interval_secs = 0` 可关闭周期任务，此时仍可能有本机跟踪记录。 |
| `tracked`、`capacity` | 本机登记数量与上限。临时离池的记录也会计入，已确认或过期的记录可能尚未清理。接近上限时检查提交速度与积压。 |
| `worker` | 任务的 `state`、`restarts` 和 `last_heartbeat_ms`。未取得任务信息时为 `null`。启动时已有初始心跳，正常时每周期开始更新。结合间隔检查是否停滞。 |
| `last_cycle` | 这次启动后最后一个已完成周期的 `at_unix_ms`、`result`、`peers`、`queued`。尚无结果时为 `null`。该值与当前 `tracked` 分别取样。 |

`empty` 表示当时无登记。`no_peers` 表示未连接对端，`peers_unavailable` 表示未读到连接数。这两种情况都会清理过期或已确认的登记，并保留下次发送的位置。`no_eligible` 表示本轮没有可重播的已验证交易。`queue_failed` 表示发送请求没有成功入队。`queued` 仅表示把本轮至多 256 个交易哈希交给了本机网络任务。它不能证明某笔提现在这批中，不能证明对端已收到，也不能代替上链核对。

对单笔提现，先查 `neo_get_transaction_status`。交易离池后若本机登记仍有效，即使 `status=not_found`，也能看到 `valid_until_block` 和 `blocks_until_expiry`。只有在已提交高度小于有效高度时，登记才显示为有效。检查 `local_policy.mempool_verified`、暂扣和隔离标记，再结合其他可信节点处理。暂停负载均衡就绪不会暂停周期任务。不要仅因查不到交易就再次付款。

**已登记的提现被本机暂扣时**

1. 保存原始交易哈希和网络号。通过本机 `sendrawtransaction` 成功准入的交易会登记。先用[单笔或批量查询](#transaction-status)核对 `tracked_for_rebroadcast`，再查详情。状态查询、模拟和签名都不会代为登记。
2. 操作员[暂扣交易](#pool-control)后，状态可同时为 `held` 和 `tracked_for_rebroadcast=true`。此时交易已移出本机池，周期任务不会选中它。其他节点仍可能打包这笔交易。
3. 确认可以恢复后，用最新版本和暂扣编号申请解除并复验。只有交易重新通过验证、仍在池内且登记有效，才可能再次被周期任务选中。解除和复验本身不广播，也不会补登记。暂扣超时只会丢弃暂扣副本。
4. 若显示 `confirmed`，立即转到执行和入账核对。确认或到期时 `tracked_for_rebroadcast=false`，此时计数 `tracked` 仍可能含待清理记录。节点重启后，只能从有效的交易池快照恢复匹配的本机登记，恢复的交易仍需正常复验。

<a id="agent-monitor"></a>
### 不安装 MCP SDK 的定时采样

监控、席位、委员会审阅、收款和续扫脚本固定连接本机 `127.0.0.1`，通过 `server/discover` 确认协议和只读权限，拒绝控制令牌。它们调用固定的工具。接入前用同一凭据查 `tools/list`，确认所连进程提供所需工具。

| 脚本 | 连接目标与所需工具 |
| --- | --- |
| [agent_monitor.py](../scripts/agent_monitor.py) | 普通 N3 节点需要 `neo_get_node_status`。加 `--integrations` 需要 `neo_get_integrations`，加 `--consensus` 需要 `neo_get_consensus_status`，加 `--tx` 时即便只查一笔也用 `neo_get_transaction_statuses`。私网和存储进程分别使用[专用模式](#agent-devnet)。 |
| `agent_consensus.py` | 至少两个普通 N3 端口。每个端口查询 `neo_get_consensus_status` 和 `neo_get_validator_set`。 |
| [agent_council.py](#council-review) | 普通 N3 节点需要 `neo_get_node_status`。`--pending` 还需 `neo_inspect_transaction` 和 `neo_review_pending_council_transaction`。手工输入则需 `--role council` 的 `neo_review_council_transaction`。 |
| `agent_receipt.py` | 普通 N3 节点的 `neo_get_node_status`、`neo_get_transaction_statuses`、`neo_get_block_transfers`。 |
| `agent_scan.py` | 普通 N3 节点的 `neo_get_node_status` 和 `neo_get_block_transfers_range`。 |
| [agent_outbox.py](EXCHANGE_INTEGRATION.md) | `sync` 复用续扫脚本，逐页持久化入账证据和检查点。`export`、`status` 和 `ack` 只读写本地队列。仅显式 `deliver` 会向指定业务端点投递。 |

保留[第 1 节的 `agent-demo.toml` 节点](#agent-run)运行，在第二个终端切到含 `scripts/` 的目录。`99102612` 是该示例的私网标识，连接其他节点时请改成实际网络号。PowerShell 使用 `python` 或 `py -3`，并把第一行换成 `$keys = Join-Path $env:LOCALAPPDATA 'neo-rs\agent'`。

```bash
keys="$HOME/.config/neo-rs/agent"
python3 -B scripts/agent_monitor.py --token-file "$keys/read.token" --network-magic 99102612
python3 -B scripts/agent_monitor.py --token-file "$keys/read.token" --port 49342 --network-magic 99102612 --integrations --consensus --tx 0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --watch 5 --count 3
```

第一条只查一次节点状态。第二条每轮先读节点状态并核对网络号，再依次查询系统集成、共识和示例交易。每轮结束等 5 秒，共采集 3 轮。只指定 `--watch` 会持续轮询。`--tx` 可重复，最多 64 个不同的完整哈希，按输入顺序一次批量查询。生产使用时请指定目标网络的 `--network-magic`。脚本在发送哈希前检查节点网络，省略时用首次观测的网络标识核对后续采样。

标准输出每行一条 JSON。查看 `observed_at_unix_ms`、`network_magic`、`node` 及可选的 `consensus.round` 和 `transactions.statuses`。`ok=true` 仅表示读取成功。各次查询独立取样，采样过期或链尖变化时检查 `uncertain`，共识样本失效时 `round=null`。交易的 `execution_unknown=true` 表示未取得执行结论。示例空链的 `not_found` 仅代表本机未见。脚本不会发起写操作或判定入账。请求失败或网络不符时输出 `ok=false` 和 `error`，随即以非零状态退出。在同版源码根目录可用 `python3 -B scripts/test_agent_monitor.py` 离线检查示例。

逐项读取 `node`、`consensus` 自身的 `observed_at_unix_ms` 和 `sample_age_ms`。行级时间指输出时间。脚本在查询结束后重新计算已知的采样年龄，计入后续查询花费的时间。系统时钟走慢时，用单调时钟测得的耗时作为下限。超过 5 秒、缺少时间或时钟倒退时，会标记 `stale`、`unavailable` 或 `clock_changed`，隐藏旧身份和轮次，并在 `uncertain` 标出 `node_sample` 或 `consensus_sample`。dBFT 进度另有独立的 `consensus.sample_age_ms`，监控脚本在 `round.sample_age_ms` 保留该值。若仅此项加等候时间超过 5 秒，会报告 `round_stale` 并撤下轮次，仍保留新鲜的健康、身份观察。旧版本缺失该字段时只能核对高度采样年龄。

`--consensus` 会分别保留 `node.role_status` 和 `consensus.role_status`。在同一链尖的两份新鲜样本之间，候选人可能刚好开始或停止签名。若身份观察不同，`uncertain` 包含 `role_changed`。请用第二次的身份与同次的 `round` 核对 H+1，再取新样本。两次链尖不同或第二份样本过期时，`consensus.role_status` 为空。

<a id="agent-integrations"></a>
### 监控系统集成

默认不查询系统集成。普通 N3 节点可单独加 `--integrations`，也可与 `--watch`、`--consensus` 和 `--tx` 合用。不能与 `--devnet` 或 `--neofs` 合用。启用后每行 JSON 增加 `integrations`，供值班人员核对以下内容。

| 字段 | 判断方法 |
| --- | --- |
| `runtime` | 查看操作系统、服务管理器、作用域、实例名、systemd 通知、看门狗和内置监督器。对照 `autoupgrade` 和 `autoupgrade_active`，区分请求开启与本次实际启用。 |
| `services` | 脚本按服务 ID 组织对象，如 `services.health.state`。仅保留启动状态、监听范围、端口和 RPC 的 TLS 标志，省略主机名和地址。 |
| `readiness` | `listener_configured=true` 表示已绑定健康或指标端口。`healthy` 和 `http_status` 沿用健康端口的就绪判断，就绪为 `true` 和 200，未就绪为 `false` 和 503。脚本不主动探测端口。 |
| `upgrade` | 仅保留运行版本、手动计划标记与目标高度、上次升级和回滚时间、`rollback_available` 及自动检查结果、时间和版本。若记录不可读，`upgrade=null`，`uncertain` 包含 `upgrade_unavailable`。 |

就绪样本超过 5000 毫秒、没有采样或时钟倒退时，`healthy`、`http_status` 和 `same_height` 均为 `null`，`uncertain` 包含 `readiness_sample`。若只有本轮节点样本失效，`same_height` 仍为 `null`。两份样本都新鲜时才比较高度。高度不同会标记 `readiness_height_changed`。即使 `same_height=true`，也只能说明高度数值相等，不能据此认定区块哈希相同。

### 监控 Oracle 和状态验证人

给已有 `oracle` 或 `state-validator` 节点[启用只读 Agent](#agent-keys)。用 `neo_get_node_status` 查看 `role_status`。监控脚本将它放在 `node.role_status` 下，无需 `--consensus`。以下命令在第二个终端连续查看三次，请按部署调整端口和网络号。示例使用 MainNet。

```sh
keys="$HOME/.config/neo-rs/agent"
python3 -B scripts/agent_monitor.py --token-file "$keys/read.token" --port 49342 --network-magic 0x334f454e --watch 5 --count 3
```

1. 先确认 `node.sample_status=fresh`，且 `observed_height` 等于本机已提交高度 H。`designation_height` 表示查询指定名单的高度，Oracle 用 H+1，状态验证人用 H。核对 `designated`（本机密钥是否在名单中）、`designated_count`（总人数）和 `required_signatures`（门槛）。`designated=null` 表示没有绑定密钥。门槛不能当作已收签名数。
2. `worker_running` 表示采样时后台任务在运行。`service_active` 表示服务已就绪，结合 `ready` 和 `state` 判断本机能否承担当前任务。例如，区块头领先时任务可能仍在运行，签名则暂停。遇到 `waiting_for_designation` 先核对链上名单，遇到 `synchronizing` 先查同步，遇到 `signer_unavailable` 或 `signing_error` 核对账户和签名服务。
3. 旧版可能缺少部分字段。缺少样本、样本过期或观察高度不符时脚本隐藏角色详情，不将进度补成零。加 `--consensus` 后，两次读取之间的队列数量、累计计数或投票高度变化不会单独触发 `role_changed`，身份、指定或就绪变化仍会提示。

**Oracle** 的 `role_status.oracle` 只返回数量。比较同一进程的连续样本，重启后重新取基线。

| 字段 | 判断方法 |
| --- | --- |
| `endpoints`、`in_flight`、`pending` | 配置的协作端点数、正在处理的请求数和未决响应任务数。端点数不代表在线数，未决任务也可能处于签名以外的处理阶段。 |
| `submissions_received`、`peer_acks`、`peer_failures` | 本机处理成功的协作提交、对端确认和未获有效确认的尝试次数。可能包含重试，不能按次数推算独立签名人数。 |
| `relay_queued`、`relay_errors`、`retries_queued`、`unconfirmed` | 进入本机验证队列、入队失败、重试入队以及尚未收到本机准入结果的数量。入队不代表已入交易池。`unconfirmed` 不统计链上确认数。 |
| `admitted`、`already_known`、`not_admitted` | 本机准入成功、账本或池中已知、未通过准入。拿到响应交易哈希后，另查[交易状态](#transaction-status)及实际回调结果。 |

**状态验证人** 的 `role_status.voting` 包含 `active`、`synchronized`、`signing_error` 和以下进度。高度为 `null` 时表示本次无可用记录。

- `local_root` 是当前指定期内可用的本机根高度，可能落后于 H。`last_validated` 是已验证的根高度。已追平且 `pending=0` 时服务仍可就绪。
- `last_vote` 和 `last_announcement` 记录本机已接受的投票和根公告的最高高度。暂停后历史高度仍可能保留，不能据此认定仍在签名或该根已验证。
- `pending` 是待处理的根轮次数。看到 `node.reason=votes_pending` 或 `oracle_pending` 时，先比较后续样本。未决本身不能证明缺票，本机受理也不能证明已上链。

### 并排检查多台共识节点

准备至少两个普通 N3 进程各自的回环 Agent 端口与只读令牌。本例假定这两个端口属于同一私链，两个进程分别使用 `a.token` 和 `b.token`。将 `42` 替换为预期网络号。`devnet` 管理进程只提供一个汇总端口，查看其成员进度请用 `agent_monitor.py --devnet --consensus`。

```sh
python3 -B scripts/agent_consensus.py --network-magic 42 --node 49342 "$keys/a.token" --node 49352 "$keys/b.token"
```

[比对脚本](../scripts/agent_consensus.py)按参数顺序给节点编号，最多并行查询 8 台。每台都在两次共识采样之间读取 H+1 席位，要求本机前后两次视图相同、三次高度和哈希一致。不同进程独立采样，`atomic=false`。先看 `comparison.tip`，只有同高同哈希才比较席位顺序、法定人数和视图。每个 `round` 单独记录该进程当时看到的票数。单次结果不能证明一个席位失联、重复签名或共识停摆。

没有当前轮次时，先看各节点的 `dbft_state`、`role_status` 与 `readiness_paused`。同高角色观察中可核对候选人登记、`votes` 十进制字符串、委员会和下轮席位。区分正常待命、观察模式和签名器不可用。单独暂停就绪探针不影响正在运行的共识。

启动后若 `dbft_state=waiting_for_round` 且 `reason=initial_sync_peers`，读取 `role_status.initial_sync_peers` 和 `role_status.min_sync_peers`。例如 `1 / 2` 表示最近一次 dBFT 初始同步检查实际看到 1 个同伴，至少需要 2 个。先核对种子和端口，等节点自动重试。已进入签名轮次后这两个字段消失。旧版本、采样不可用或在等待其他条件时也可能没有这些字段，不能将缺失当成 0。多节点脚本保留 `round_unavailable`，仅在末次有效采样确认时附加 `initial_sync_peers`。不要用 HTTP 探针的 `min_peers` 推算共识门槛。

- 退出码 `0` 表示这次三项比较均为 `match`。下一轮仍需继续确认链尖推进。
- 退出码 `2` 表示存在差异或证据不足。`different_heights` 先查同步进度，`hash_mismatch` 要记录对应的同高哈希并人工复核。`view_changed`、`sample_stale` 或 `tip_changed` 应等待新样本。
- 退出码 `1` 表示输入、凭据、目标网络或读取失败。先核对部署，不执行维护操作。`http_401`、`http_403` 应停止重试并核对授权，`http_429` 应退避。`rpc_error` 或 `tool_error` 表示调用未成功。只有固定的无参验证人名单请求被本机入口明确拒绝为不可用（`-32602`）时，脚本才将该项作为证据不足处理。

### 就绪探针与维护窗口

先对比多个节点的 `network_magic`、`current_height`、`tip_hash` 和索引状态。`neo_get_validator_set` 给出已提交 H 对应的 H+1 签名席位。`view0_primary` 仅指视图 0 的主节点索引。发生换视图时，用 `neo_get_consensus_status` 的实际视图和本机计票判断进度。验证人集合本身不能证明本机正在签名。

要启用以下两个操作，须配置健康监听并使用独立控制令牌。若使用第 1 节示例，先创建 `control.token`，在预检和启动命令中都追加 `--health-port 49344 --agent-control-token-file "$keys/control.token"`。保留只读令牌参数。P2P 已占用 `49343`，健康监听须使用其他端口。用控制令牌单独连接后再查看工具目录。

实际维护前确认负载均衡器使用 `/readyz`，且已有可服务的其他节点。探针状态变化不会切断现有连接，不会停止 RPC、同步、投票或出块。

1. 用 `neo_get_readiness` 检查 `network_magic` 和健康条件。用 `neo_pause_readiness` 传入 `{"network_magic":99102612,"seconds":60}`，网络编号须替换为所管理节点的实际值。成功后保存 `pause_id`。
2. 暂停期间 `/health`、`/healthz`、`/ready` 和 `/readyz` 返回 503，`readiness_pause_ms` 为剩余毫秒数。`/live` 继续按进程状态独立判定。其他自然故障仍会影响探针。
3. 用 `neo_resume_readiness` 传入 `network_magic` 和刚才的 `pause_id` 提前结束。重新检查 `neo_get_readiness` 和外部探针。解除暂停不会强制让故障节点恢复 200。
4. 时长限 5 到 300 秒，按单调时钟到期。重复暂停不能延长当前窗口。进程重启、超时或主动恢复后，旧编号失效。遗失编号时等待自动到期。

<a id="transaction-status"></a>
## 4. 交易查询和交易所对账

先调用 `neo_get_transaction_status`，参数 `tx_hash` 为完整的 64 个十六进制字符，可带 `0x` 前缀。RPC 关闭时仍可读取本地交易状态。RPC 开启时，交易所工具遵守对应方法的 `disabled_methods`，无需为此开放所有 `experimental_*` 方法。

普通 N3 节点上的 `neo_get_transaction_status`、`neo_get_transaction_statuses` 和 Web 的 [`GET /api/transactions/{hash}`](admin-console.md#check-a-local-transaction) 都只观察，不新增登记，也不清理已确认或过期的登记。直接调用交易所 RPC 的 `experimental_gettransactionstatus` 可能清理登记。运行中的 RPC 禁用该方法后，两种 Agent 查询和 Web 查询也受限。

Web 返回单笔结果和 `tip_hash`，不返回发送方、异常原文或 `local_policy`。Agent 要同时获取快照区块哈希时使用批量查询。

在前面的 stdio 初始化示例后发送这一行。本机示例的空账本应返回 `not_found`。接入业务节点时换成待核对的实际交易哈希。

```json
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"neo_get_transaction_status","arguments":{"tx_hash":"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}
```

批量查询使用 `neo_get_transaction_statuses`，参数 `tx_hashes` 为 1 到 64 个哈希。任一项非法或规范化后重复会拒绝整批。`statuses` 按原请求顺序返回，字段与单笔查询一致。共同的 `network_magic`、`current_height` 和 `tip_hash` 标明账本快照。日志、内存池和本地处置状态分别观察，`mempool_atomic=false`。`not_found_scope=local_only` 限定了查找范围，逐笔判断仍看各自的 `status`。

| `status` | 应如何处理 |
| --- | --- |
| `mempool_unverified`、`mempool_verified` | 仍在本机交易池。检查 `valid_until_block` 和 `blocks_until_expiry`，等待上链。 |
| `held`、`quarantined` | 查看 `local_policy` 内的 `held`、`quarantined`、`hold_expires_at_ms` 和 `hold_expires_at_block`。两者并存时优先显示 `held`。交易不在池内时 `local_policy.mempool_verified=null`。 |
| `recently_rejected`、`not_found` | 本机近期拒绝或暂未找到。先核对网络、同步进度、哈希及其他可信节点，避免重复提交。 |
| `confirmed` | 检查 `blockhash`、`blockindex`、`confirmations`、`vmstate` 和实际转账。`transaction_available=false` 表示完整交易内容不可用。 |

`confirmed` 只表明已入块。`vmstate=FAULT` 时不能据此认定转账成功。`vmstate=null` 时执行结果未知，例如历史账本没有最终状态且缺少可信的单次应用执行日志。多条执行互相矛盾时，节点不会用首条日志回填成功。`HALT` 仍需核对目标合约、收款方、方向、金额、确认策略及所需状态根证据。`tracked_for_rebroadcast` 仅表示本机跟踪状态。

普通 N3 节点会核对保留下来的区块头、交易列表的 Merkle 根、交易是否在列表中以及交易内容与查询哈希是否相符。发现矛盾时整批查询失败。历史快照可能只保留交易索引和部分区块哈希，此时 `blocktime=null`。请从有完整区块和日志的节点补查后再处理收款。

单笔和批量查询的已确认交易可带两个来源标记，`agent_monitor.py --tx` 也会保留它们。`compact_history=true` 表示交易高度落在已知的精简区间，`false` 表示已知不在该区间，缺失或 `null` 表示未知。精简区间内即使 `transaction_available=true`，交易体也可能用占位见证重建，此时 `witnesses_may_be_incomplete=true`。其余情况该项为 `null` 或缺失，不能据此确认原始签名。核对签名版本时请另取原始签名字节，交易哈希不包含见证。

普通 N3 节点和私网管理进程都用 `execution_evidence` 描述已确认交易的执行依据。早期版本可能缺少此字段，不能据此假定账本与日志相符。

| `execution_evidence` | 观察与处理 |
| --- | --- |
| `consistent` | 账本和应用日志对 HALT 或 FAULT 的记录一致。仍要核对转账事件。 |
| `ledger_only` | 账本有终态，应用日志尚不可用。检查索引覆盖范围与进度。 |
| `log_only` | 仅从日志读到终态，例如 Huyao 前的历史交易或只保留哈希的账本记录。 |
| `unknown` | 两边都没有可用终态。 |
| `conflict` | 账本与日志终态相反。`vmstate` 仍显示账本结果。核实网络、区块哈希、索引和另一台副本。 |
| `ambiguous_log` | 日志不是一条可用的应用执行。若有账本终态，仍保留该值。 |
| `invalid_ledger` | 完整账本记录在应有终态时缺失终态，或有无效的执行状态。`vmstate` 为空。 |

遇到 `conflict`、`ambiguous_log` 或 `invalid_ledger` 时，监控脚本在 `uncertain` 标记 `transaction_evidence`，逐笔收款脚本先停止判定。保留原始证据和上一个成功检查点，在定位分歧前暂停自动入账和补发。

以下工具需要节点启用 RPC 服务。可用 [exchange 身份](EXCHANGE_DEPLOYMENT.md)部署应用日志和代币索引。

| 工具 | 参数和限制 |
| --- | --- |
| `neo_get_application_log` | `tx_hash`。需 ApplicationLogs。返回执行摘要和事件名，省略栈与事件参数。 |
| `neo_get_block_transfers` | `block` 为区块高度或完整区块哈希，可传 `assets`（最多 64 个合约哈希）、`address`、`verified_only`。需 ApplicationLogs，仅提取 HALT 事件。 |
| `neo_get_block_transfers_range` | `from` 和 `to` 为区块高度，包含两端，最多 64 块。可带与单块查询相同的过滤条件。整个区间共用一份账本快照和一份日志快照。 |
| `neo_reconcile_nep17_balances` | `addresses` 含 1–200 个地址或脚本哈希。需开启 NEP-17 跟踪。 |
| `neo_get_fee_info` | 参数 `{}`。精确执行费系数使用 `exec_fee_factor_with_decimals` 和 `exec_fee_factor_scale`，池内费率是另一次采样。 |
| `neo_validate_raw_transaction` | `tx` 为 Base64 编码的已签名原始交易，`simulate` 默认 `true`。本地预检不保留池容量。检查 `verify_result`、`firewall_blocked` 和 `simulation.execution_outcome`，`unknown` 需要复核。 |

预检返回 `reason=preflight_witness_busy` 或 `preflight_simulation_busy` 表示相应工作线程暂忙。本次未启动新的应用模拟，也未增加隔离记录。`retry_after_ms=250` 是重试建议。先核对交易状态和有效期，限制重试次数，持续繁忙时通知值班人员。

预检返回 `reason=preflight_witness_timeout` 或 `preflight_simulation_timeout` 时，节点会对同一高度、同一签名版本的相应检查退避 5 秒。`reason=witness_timeout` 和 `firewall_blocked=true` 表示该签名版本已被节点临时隔离。三种情况都应先查询交易状态，仍未确认时至少等 `retry_after_ms`，复查有效期后再预检。`simulation=null` 表示没有可用的模拟结果，可能跳过了执行，也可能已经超出等待期限。即使 `verify_result=Succeed`，只要 `valid=false` 就不能据此放款。禁止仅凭超时另签一笔付款。已确认的交易以链上执行记录为准。

入账时按 `txid`、`asset`、`to_hash` 和原始整数 `amount` 核对 `nep17_transfers` 或 `nep11_transfers`。`address` 过滤会匹配收付任一方。`asset_standard_verified` 只描述标准支持情况，仍须核对可信合约名单。按网络、区块哈希、交易 ID、`execution_index` 和 `notification_index` 去重，单独处理 `txid=null` 的区块级事件。链上名称、事件名和异常文本只能作为数据读取。

余额汇总前要求 `height_consistent=true`、`tracker_binding_verified=true`、`nep17_balance_gap=null`，并逐户检查 `balances_complete=true`。按同一网络和区块哈希下的 `scripthash` 与 `assethash` 去重。若 `metadata_timed_out=true`，退避后重新查询。NCSP 快照的 `ncsp_balance_seed` 只说明导入来源，无法证明每个资产都已覆盖。缺失余额不能直接记成零。详见[交易所对账与恢复](EXCHANGE_DEPLOYMENT.md)。

### 批量补扫区块

例如，对已经提交的 100 到 115 高度检查原生 GAS。先确认网络，在 `tools/call` 中传入下列工具名和参数。

```json
{"name":"neo_get_block_transfers_range","arguments":{"from":100,"to":115,"assets":["0xd2a4cff31913016155e38e474a2c06d08be276cf"],"verified_only":true}}
```

核对 `network_magic`、`current_height` 和 `tip_hash`。`tip_hash` 对应整次查询的链尖，`blocks` 的每行各有自己的 `index`、`blockhash`、`previousblockhash`、`confirmations` 和转账列表。核对每个连续高度及前块哈希，按事件坐标去重。续扫应从已保存高度加一开始，第一页首行的 `previousblockhash` 应等于上次保存的末块哈希。只在整页通过核对且业务系统已持久保存结果后提交下一页游标。工具不替调用方记账。

返回过大时缩短区间或限制资产。成功结果不会因超过 1 MiB 删去后半页。日志缺项、已知通知被截断、旧日志耗尽预算且无法判断是否缺项、匹配合约的转账参数渲染失败，都应保留原游标并核查完整日志。必要时从可信数据重放。`FAULT` 计入失败数，不会产生可入账转账。

### 从上次检查点续扫 NEP-17 转入

[续扫脚本](../scripts/agent_scan.py)每次只读取一页。假设业务系统已经核对到高度 99，并在同一网络、资产与收款账户下保存了该块哈希 `$last_hash`。`$recipient` 是完整的 UInt160 收款脚本哈希。下例查询私网 42 上的 GAS，并要求末块也有至少 3 次确认。请换用启用 RPC 和应用日志的 N3 节点。PowerShell 的第一行写作 `$asset = '0xd2a4cff31913016155e38e474a2c06d08be276cf'`。

```sh
asset=0xd2a4cff31913016155e38e474a2c06d08be276cf
python3 -B scripts/agent_scan.py --token-file "$keys/read.token" --network-magic 42 --asset "$asset" --recipient "$recipient" --from-height 100 --to-height 115 --previous-hash "$last_hash" --min-confirmations 3
```

- 只有从创世块开始才能省略 `--previous-hash`。区间含两端，最多 64 块。`--min-confirmations` 默认 1。脚本会先核对网络与只读身份，再发送筛选条件。链尖可正常前进，重叠的区块必须一致。
- 退出码 0 且 `result=complete` 表示本页已核对。`candidates` 每行是一条普通正额转入事件，带 `txid`、`blockhash`、事件坐标和十进制整数金额。跳过区块事件、铸造、自转、零额与单独的转出。`checkpoint` 是本页最后一块的高度和哈希。即便候选数为零也要核对返回的范围。
- 退出码 1 且 `result=uncertain` 时没有候选列表和检查点。比如区块不连续、资产筛选不匹配、同一交易同一收款方还发生转出，或单笔匹配转入超过 16 条。保留上次检查点，核实 `reason` 后处理。
- `complete` 只适用于返回时的筛选条件与本机日志。合约标准按本次链尖的清单判定，清单更新可能影响历史查询。脚本不验证状态根签名，不向磁盘写游标，也不会自动记账。由业务系统在去重、验证和保存对应事件后，原子更新自己的检查点。

### 只读核对一笔 NEP-17 转入

[入账证据脚本](../scripts/agent_receipt.py)要求普通 N3 节点启用交易日志和区块转账查询。先在业务系统中核实网络和合约，准备完整的交易哈希、资产合约哈希、收款脚本哈希。示例中 `$txid` 为 UInt256，`$asset`、`$recipient` 为 UInt160。`--amount` 是未折算小数位的原始整数。`--min-confirmations` 默认 1，示例用 3，生产取值由业务方确定。

```sh
python3 -B scripts/agent_receipt.py --token-file "$keys/read.token" --network-magic 42 --tx "$txid" --asset "$asset" --recipient "$recipient" --amount 12345 --min-confirmations 3
```

| 退出码与结果 | 含义 |
| --- | --- |
| `0 matched` | 同一链尖下查到 HALT，转账与指定资产、收款方和可选的总额相符。`events` 中每条都带执行和通知索引。金额按十进制整数字符串保存。 |
| `1 uncertain` | 例如确认不足、查询失败、状态未知、链尖改变、事件坐标重复、同一收款人另有转出或超过 16 条匹配事件。只对暂态的只读查询退避重试。 |
| `2 mismatch` | 无上述证据异常的明确 FAULT 即使未达到指定确认数也判为失败。HALT 达到确认数后，没有符合条件的转入或总额不同也返回此结果。保留交易哈希供人工追查。 |

逐笔查询与续扫均要求同一交易的匹配转入总额不超过 `2^255 − 1` 个最小单位。超过这个客户端上限、同一区块中 NEP-11 和 NEP-17 事件涉及的不同交易数超过成功笔数，或区块哈希和高度对应关系矛盾，都返回 `uncertain`。已确认 HALT 的目标交易即使未产生匹配转账，仍占用一笔成功交易。

仅统计 `Application` 中通过标准核验的正额 NEP-17 普通转入。铸造、自转账、区块级事件与其他交易不计入。脚本不验证状态根签名、不持久化去重记录、不生成会计分录。处理方仍需独立校验可信资产，按上文的事件坐标防止重复记账。

<a id="pool-control"></a>
## 5. 检查交易池和授权处置

1. `neo_get_mempool` 接受 `status`、`q`、`offset`、`limit`。可按 `attention`、`held`、`quarantined`、`verified` 或 `unverified` 筛选。每页默认 25，最多 100。`counts.total` 不含已移出池的暂扣交易。对 `items[].council_candidate=true` 的交易，可用 [`agent_council.py --pending`](#council-review) 单独复核。
2. 对选定的 `tx_hash` 调用 `neo_inspect_transaction`，取得 `review_revision`、`flags`、`signals`、`hold` 和 `agent_hold`。交易 ID 不含见证，操作前要使用最新详情里的版本值。
3. 需要试执行时将 `tx_hash` 和 `review_revision` 传给 `neo_simulate_pending_transaction`。快速同步、过期、已确认、暂扣、隔离或策略限制都可能阻止模拟。`simulation.timed_out=true` 或本机 Gas 上限导致的 FAULT 应按不确定处理。模拟结果无法证明链上执行结果。

如已批准自动处置，在服务端启动参数中保留只读令牌，另加 `--agent-control-token-file "$keys/control.token"`。只有获授权的客户端才将自己的 `--token-file` 换成控制文件。以下交易池操作都需要 `tx_hash`、最新 `review_revision` 和非空单行 `reason`（最多 160 个 UTF-8 字节）。

| 控制工具 | 附加要求 |
| --- | --- |
| `neo_hold_transaction` | `seconds` 为 5–300 的整数。每个实例最多登记 16 个未过期的 Agent 暂扣。成功时记录 `id` 和 `expires_at_ms`。 |
| `neo_release_transaction` | 先重新读取详情并确认 `agent_hold=true`，用 `hold.id` 作为 `hold_id`。只能释放该实例登记的暂扣，不能解除管理员暂扣或清除独立隔离。 |
| `neo_recheck_transaction` | 对未验证交易申请正常复验。不会跳过见证、费用、有效期或节点策略。 |

操作只影响本机。`outcome=held` 表示暂扣成功，`admitted` 表示本次本机准入通过，`not_admitted` 需检查 `admission`。等候准入回执超过 8 秒等情况会得到 `unknown`，后续仍可能完成。版本冲突、超时、连接中断或结果不明时，重新查询交易状态和详情，让操作方重新判断。**禁止自动重发管理调用。**

暂扣到期或重启不会自动重提。对已登记的提现，按[重播状态](#local-rebroadcast)另行核实。

## 6. 一键私网与 NeoFS

<a id="agent-devnet"></a>
### 整个私网只需一个入口

下例复用第 1 节的测试令牌和默认端口。请先在原终端按 Ctrl+C 关闭示例节点，等它退出。若要同时运行，请为私网单独创建只读令牌并另设 `--agent-port`。以下命令只开 Agent，管理页面和浏览器保持关闭。

```sh
neo-node devnet --nodes 4 --agent --agent-token-file "$keys/read.token"
```

等终端显示 `Devnet Agent listening on`，用该地址中的端口填写 `--port`。在另一个终端[设置 `keys` 变量](#agent-keys)，从含 `scripts/` 的目录运行下列命令。私网初次生成的网络号是随机值。核对输出的 `network_magic` 与私网配置后，后续监控加 `--network-magic` 和实际编号。每次采样至多带一个 `--tx`。查询普通 N3 节点时省略 `--devnet`，仍可一次查询 64 笔交易。

```sh
python3 -B scripts/agent_monitor.py --devnet --token-file "$keys/read.token" --port 49342 --consensus --watch 5 --count 3
```

- `neo_get_devnet_status` 返回 `network_magic`、`revision`、`busy`、`stale`、法定人数、共同高度和哈希，以及各验证人的本地进度。`busy=true` 或 `stale=true` 时等下一次采样。监控脚本会在查询交易后复核 `fresh_for_secs`。剩余时间用尽或观测时间矛盾时，`uncertain` 包含 `network_sample`，所有轮次隐藏，独立交易查询的结果仍保留。
- 每席单独计时。管理进程在 `nodes[].consensus.sample_age_ms` 中保守计入并行采集与缓存等待时间。轮次过期或无法确定年龄时，返回 `consensus=null`。成员尚未就绪时仍可能有新鲜的提交票和换视图记录。这些票只供诊断，不能据此把该席计入停机评估。节点票数不可相加。
- 监控脚本加上 `--consensus` 时，`devnet.nodes[].round.sample_age_ms` 还计入收到私网状态后到输出前的等待时间，包括另查交易的耗时。网络快照仍有效时，累计恰好 5000 毫秒仍可显示，超过则只撤下对应成员的轮次，`uncertain` 包含 `round_stale`。旧版服务器未提供年龄时，脚本不推算年龄，仅在本机等待超过 5 秒时撤下该轮次。
- 尚未进入第一轮签名时，`nodes[].initial_sync` 可给出同一次检查的 `initial_sync_peers`、`min_sync_peers` 和 `sample_age_ms`。例如 `1 / 2` 是该成员的连接数与启动要求。它和独立采样的 `peers` 可能不同，也不表示四席网络只需两个签名。没有记录时不要补零。
- `--devnet --consensus` 将这项观察保留在 `devnet.nodes[].initial_sync`，此时该成员的 `round` 为 `null`。脚本从发起状态请求起累计本地耗时，包含另查交易的时间。网络快照仍有效时，年龄超过 5000 毫秒就撤下这一席的提示，`uncertain` 包含 `initial_sync_stale`。进入签名轮次后不再显示该提示。
- `neo_get_transaction_status` 接收 `tx_hash`。监控脚本将这笔交易放在 `transaction`。`not_found_scope=selected_member` 表示查询范围仅限当前选中的成员。`mempool` 不保证已经通过验证。账本不可读、交易比采样高度更新或成员换代时，等待新采样再读。
- `confirmed` 保留收录高度 `blockindex`，确认数按所选成员的采样高度计算。当交易收录高度高于管理器的当前采样高度时，服务器最多等三秒，再按能覆盖本次收录的采样核对一次。遇到 `unavailable` 时，先复查[私网高度与成员](DEVNET.md)，不要自动重发交易。`blockhash`、`blocktime` 和 `vmstate` 均可能为 `null`。成员的账本已有终态而应用日志暂缺时，`execution_evidence=ledger_only`，仍会返回账本的 `HALT` 或 `FAULT`。遇到 `conflict`、`ambiguous_log` 或 `invalid_ledger` 时，监控脚本会在 `uncertain` 中标记 `transaction_evidence`。网络采样同时过期时还会标记 `network_sample`。
- 追加 `--agent-control-token-file "$keys/control.token"` 并以控制令牌连接才可调用 `neo_devnet_validator`。从最新状态原样带上 `network_magic` 和 `revision`，指定从 1 开始的 `id` 和 `action`（`start`、`stop`、`restart`）。不接受整网操作或 `confirm_halt`。停止或重启后剩余可用席位必须足够，单节点私网不能通过 Agent 停机。
- Web 与 Agent 串行处理操作。遇到 `busy`、`stale_revision`、`validator_state` 或 `outcome_unknown`，先查询网络状态。应答预算为 8 秒，超时后已经开始的操作仍可能完成。不要自动重发控制请求。遇到 `quorum` 先恢复其他成员，遇到 `network_mismatch` 停止操作并核对目标。

普通 N3 节点的交易池与就绪管理工具不会传给私网成员。`--init-only` 用于准备文件，不能与 `--agent` 同用。持久策略默认位于该私网的 `chain/network.admin.json`。

### NeoFS 存储进程

在已有的[存储节点启动命令](NODE_ROLES.md)上追加 `--agent --agent-token-file "$keys/read.token"`。`--agent-control-token-file` 会被拒绝。只提供无参 `neo_get_neofs_status`，读取与 Web 相同的本机探测样本。

```sh
python3 -B scripts/agent_monitor.py --neofs --token-file "$keys/read.token" --watch 5 --count 3
```

查看 `service_ready`、`shards`、`read_only_shards`、`capacity_bytes` 和 `payload_bytes`，另查 `netmap_status`、`netmap_online` 和 `network_epoch`。`unknown` 和空值表示缺少当前网络证据。该接口不处理 N3 交易或网络编号，脚本会拒绝 `--integrations`、`--consensus`、`--tx` 和 `--network-magic`。

监控脚本在输出前复核 `updated_at_unix` 与 `fresh_for_secs`。样本过期或时间矛盾时，`uncertain` 包含 `storage_sample`，并标记 `neofs.stale=true`、`neofs.ready=false`。保留的成员状态、周期和计数器只供回顾，不能证明节点当前在线。旧版服务器两项时间字段都没有时，沿用服务端的 `stale` 标记。

<a id="agent-policy"></a>

## 7. 授权、撤销访问和处理失败

节点和 stdio 适配器在启动时读取各自的凭据。更换文件后重启两端。要取消控制权限，从节点启动命令移除 `--agent-control-token-file` 并重启。移除 `--agent` 及其控制参数后重启可关闭整个入口。退出 Web 会话不会撤销机器令牌。

即使没有 `--web`，服务也会加载管理员访问策略。`--admin-policy-file` 优先。普通节点依次使用配置文件旁的 `*.admin.json`、持久存储目录的 `admin-access.json`，最后是当前目录下按管理端口命名的 `neo-admin-49340.json`（默认端口）。`devnet` 管理进程默认使用私网目录下的 `chain/network.admin.json`。同启 Web 时共享实时策略和限流预算。访问来源固定为 `127.0.0.1`，需被 IP 策略允许。

在 Web 中打开 **访问安全 → 二次验证 → 外部 Agent 权限上限**。`GET /api/security/access` 返回的 `agent_configured`、`agent_control_configured` 分别说明本次启动是否配置 Agent 与控制令牌。两项均不表示当前已获授权。

| `policy.agent_access` | 未绑定验证器 | 已绑定验证器 |
| --- | --- | --- |
| `configured`（默认） | 开启 **允许令牌自动化** 后按启动配置接受令牌 | 暂停两种令牌 |
| `read_only` | 开启 **允许令牌自动化** 后仅接受只读令牌 | 暂停两种令牌 |
| `mfa_read_only` | 无法授予 | 仅接受专用只读令牌，Web 令牌自动化保持关闭 |
| `off` | 暂停两种令牌 | 暂停两种令牌 |

**保留二次验证并授权只读监控**

1. 在同一节点进程上使用 `--web --agent --agent-token-file "$keys/read.token"`，沿用现有访问策略文件。只开 Web 无法首次授予这项权限。
2. 登录管理台并确认已绑定 TOTP 验证器。选择 **授权只读监控**，点击 **保存策略**，重新输入管理令牌和一个尚未用过的新验证码。
3. 用只读令牌重新请求 `tools/list`。该授权覆盖本机 `--agent` 的只读令牌类别，换发同类令牌并重启后仍适用。客户端无需持有验证器或逐次提交验证码。控制令牌连查询也不能执行，Web 管理令牌不能直接调用管理 API。IP 限制、限流和封禁仍然生效。

要暂停所有 Agent 请求，选择 **暂停全部 Agent 访问**（`off`）并保存。关闭 **允许令牌自动化** 不会撤销单独批准的只读监控。解绑验证器会把已授予的 `mfa_read_only` 改为 `off`，Web 令牌自动化也保持关闭。重新绑定后须重新授权。

旧管理客户端保存策略时省略 `agent_access` 会保留原设置。只开 Web 也可保留或撤销已有授权。只开 Agent 时，变更磁盘策略后需重启节点。若策略文件含 `mfa_read_only` 却缺少验证器或启用了 `allow_bearer`，启动时会拒绝加载。撤权不会撤回已完成的操作。处理结果未明时先核对状态。

| 机器可读信号 | 客户端处理 |
| --- | --- |
| HTTP 401 / 403 | 核对令牌、策略、来源、请求头和 MFA。停止凭据重试。stdio 统一返回 `-32001`。 |
| HTTP 429 | 按 `Retry-After` 退避。服务最多并行处理 4 个已通过初步检查的请求，另受访问策略与工具配额限制。 |
| HTTP 408 / 413 / 415 | 检查请求体读取时间、大小、媒体类型和编码。读请求体限时 5 秒，最大 256 KiB。 |
| JSON-RPC `error.code` | `-32700` 或 `-32600` 检查 JSON 和请求结构，`-32020` 核对头和元数据，`-32022` 查 `error.data.supported`，`-32601` 检查方法，`-32602` 重新读取工具目录和参数要求。 |
| `result.isError=true` | 工具执行失败。读取 `result.content[0].text` 内的 JSON，交易所查询失败时检查 `rpc_code` 和 `reason`。`result_too_large`（`-32050`）应缩小范围。`busy` 应退避。只有明确可重试的只读请求才退避重试。 |
| `-32000` 或传输超时 | 可能是结果超出 1 MiB、服务忙或适配器失败。缩小只读查询。stdio 单次总期限 15 秒，不自动重试。 |

监控、共识、收款和区间扫描客户端保留各自的退出码。工具调用失败时，`agent_monitor.py` 的 `error`、`agent_consensus.py` 的 `nodes[i].error`、收款和区间脚本的 `reason` 仍为 `tool_error`。客户端只在原因与整数错误码匹配已知组合时，才在同一对象里加上 `tool_reason` 和 `rpc_code`。例如区间过大时，`agent_scan.py` 返回以下结果。

```json
{"result":"uncertain","reason":"tool_error","tool_reason":"result_too_large","rpc_code":-32050}
```

此时保留原检查点，缩短区间后重查。`busy`（`-32000` 或 `-32001`）应退避。直接查询应用日志可能返回 `log_unavailable`（`-105`），转账扫描缺日志也可能返回 `query_failed`（`-32603`）。遇到未知错误，先核对本机日志与账本。客户端不会输出服务端错误原文，也不会自行重试。

收到响应先匹配 `id`，再检查顶层 `error` 和工具级 `isError`。工具数据始终可从 `content[0].text` 解析。小对象还可能包含 `structuredContent`。HTTP 200 也可能携带错误。直连 HTTP 时，对 400 和 404 也应检查 JSON-RPC 错误对象。

stdio 只保留与请求 `id` 匹配的三种 HTTP 协议错误。HTTP 400 的 `-32020` 表示版本头与元数据不匹配或缺少必需字段，`-32022` 附带 `error.data.supported` 中的版本日期。HTTP 404 的 `-32601` 表示该版本不支持此方法，例如在 `2026-07-28` 下调用 `initialize`。此时应使用 `server/discover`。适配器使用固定错误说明，不透传其他 HTTP 失败正文。

## 本地验收

本节使用同一版本的源码与测试文件。原生发布包在 `scripts/` 中提供监控、共识、收款、区间扫描、委员会审阅五个只读客户端，还附带本地入账队列程序 `agent_outbox.py`、滚动升级脚本 `rolling-upgrade.sh` 和[备份恢复工具](DEPLOYMENT.md#restore-from-backup)。双网关部署可以使用[容器内客户端](EXCHANGE_INTEGRATION.md#compose-agent)。离线测试需要源码。自动升级替换节点程序，脚本与文档应随运维环境另行更新。

从仓库根目录运行 `python3 -B scripts/test_agent.py --binary ./target/release/neo-node`。Windows 使用 `python -B scripts/test_agent.py --binary .\target\release\neo-node.exe`。

该验收脚本使用带 `mdbx,admin,mcp` 的构建，在临时目录创建内存节点、私网身份和独立凭据，检查开关、令牌校验、HTTP、stdio、权限目录、空池与未知交易、Web 在线撤销和恢复，以及标准输入关闭后的退出。它不向真实交易池发出控制操作，也不验证真实入账、跨节点出块或外部模型行为。运行 `python3 -B scripts/verify_roles.py --group operations` 可以在一次性私链上验证网关重启后分别核对 HALT 转账与 FAULT 交易、拒绝错误检查点并续扫，以及人工暂扣和 Agent 控制的边界。

可选的官方 SDK 互操作验收分别用两个独立 Python 环境运行。一个安装 `mcp==1.30.0`，另一个安装 `mcp==2.4.1`。在各自环境下执行 `python -B scripts/check_agent_sdk.py --binary ./target/release/neo-node`，检查 stdio 和 HTTP 的协议协商、权限目录、状态、共识和交易查询。前面的监控、席位比对和回执脚本只用标准库，无需安装 SDK。

协议细节可查 [MCP 2026-07-28 发现](https://modelcontextprotocol.io/specification/2026-07-28/server/discover)、[目录缓存](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/caching)、[2025-11-25 传输](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) 和 [Python SDK 客户端](https://py.sdk.modelcontextprotocol.io/client/)。
