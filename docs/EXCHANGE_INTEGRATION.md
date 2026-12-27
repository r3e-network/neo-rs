# 将 NEP-17 收款候选交给业务系统

[agent_outbox.py](../scripts/agent_outbox.py) 把本机节点的转账记录交给业务收件箱。每次 `sync` 都把一页候选和对应区块检查点放在同一笔 SQLite 事务里。业务系统可以拉取 JSONL，也可以接收批量 HTTP POST。只有明确确认收件后，连接器才停止重发这些事件。

**收件确认只表示下游已持久化候选。** 入账规则、用户归属、可信资产名单和独立对账仍由业务系统负责。连接器不持有钱包，不签名、广播或改动余额。

## 1. 准备节点与工作目录

通过 Compose 部署的双网关请直接看[容器内接入](#compose-agent)。以下本机示例要求 Agent 和收款进程位于同一个网络命名空间。

按[交易所部署指南](EXCHANGE_DEPLOYMENT.md)启动具有目标区间应用日志的 `--role exchange` 节点。给原有启动命令追加 `--agent --agent-token-file "$keys/read.token"`。令牌按 [Agent 指南](AGENT_GUIDE.md#agent-keys)创建，只读即可。默认端口为 `49342`。连接器不需要 RPC 密码、Web 权限或 Agent 控制令牌。

以下 Bash 命令从发布包或仓库根目录执行。保留同一版的 `scripts/agent_outbox.py`、`agent_scan.py`、`agent_receipt.py` 和 `agent_monitor.py`。需要带 `sqlite3` 的 Python 3。示例使用私网 42、原生 GAS 和示例收款脚本哈希，请替换成实际值。将 SQLite 文件放进只有服务账户可读写的本地目录。

```bash
umask 077
keys="$HOME/.config/neo-rs/agent"
state="$HOME/.local/state/neo-rs/receipts"
mkdir -p "$state"
db="$state/gas.db"
asset=0xd2a4cff31913016155e38e474a2c06d08be276cf
recipient=0xb8a020fce295c9e36ab7ec3502c9ebbabf2d8878
python3 -B scripts/agent_monitor.py --token-file "$keys/read.token" --network-magic 42
```

扫描前，先在监控输出中核对网络和本机高度。对 `exchange` 和 `archive` 节点，`node.sample_status=fresh` 且 `node.role_status.observed_height` 等于 `node.current_height` 时，可以对照以下字段。

- `node.role_status.application_logs_height` 和 `tokens_tracker_height` 分别是应用日志和代币索引高度。`indexes_caught_up=true` 表示两项都已追平本机账本。管理台的 **系统集成 → 交易与索引** 显示同一组高度。
- 在 `node.indexers.application_logs` 和 `node.indexers.tokens_tracker` 中分别检查 `indexed_height`、`lag`、`disabled`、`error_count` 和 `current`。即便 `lag=0`，停用或出错的索引也不能视为可用。游标未知或高于账本时 `lag` 为 `null`，请先[核对索引和账本](EXCHANGE_DEPLOYMENT.md#recover-after-interrupted-indexing)。
- 采样过期或角色观察高度不一致时，脚本隐藏索引详情。旧版可能缺少部分字段。缺值不能按零处理。若同一次回复的高度或就绪信息互相矛盾，脚本返回 `invalid_response`。

另查 `/readyz` 和目标区间的实际日志覆盖。索引追平无法证明快照包含早期日志。扫描器使用本机保存的日志和账本，不独立验证状态根或合约行为。

<a id="compose-agent"></a>
### 在 Compose 网关旁运行只读客户端

在 Linux 的 `deployment/exchange` 目录中，先按部署指南准备两台网关的 RPC 证书、密码和镜像。宿主机与容器有各自的回环地址。[Agent 配置](../deployment/exchange/compose.agent.yml)通过 [Compose 网络命名空间](https://docs.docker.com/reference/compose-file/workload-spec/)让 `agent-a` 和 `agent-b` 分别连接对应网关的 `127.0.0.1:49342`。宿主机不映射该端口。基础配置不启用 Agent。

两台网关各用一个新的只读令牌。以下示例适用于镜像默认的 UID 和 GID 10001。已有令牌请保留，核对属主与权限。不要复用 RPC、Web 或控制凭据。

```bash
(
  set -eC
  umask 077
  for side in a b; do
    file="secrets/agent-$side.token"
    if [ ! -e "$file" ]; then
      openssl rand -hex 32 > "$file"
      sudo chown 10001:10001 "$file"
    fi
  done
)
stack=(docker compose -f docker-compose.yml -f compose.agent.yml)
"${stack[@]}" --profile agent-tools config --quiet
```

若同时使用监控，在上述 `stack` 数组中追加 `-f compose.monitoring.yml`。后续变更也保留同一组配置文件。下例按 N3 主网设置网络号。先从上游摘除 A，确认 B 可用后重建 A。核对 Agent 报告、索引及就绪探针，恢复 A 后再对 B 执行对应操作。

```bash
"${stack[@]}" up -d --no-deps neo-exchange-a
"${stack[@]}" run --rm --no-deps -T agent-a agent_monitor.py \
  --token-file /run/secrets/agent.token --network-magic 0x334f454e --integrations
curl -fsS http://127.0.0.1:9090/readyz
```

B 对应 `neo-exchange-b`、`agent-b` 和宿主机端口 `9091`。客户端按需运行，只挂载本机令牌和四个只读脚本。它不读取网关的 RPC 密码、私钥、账本目录或另一台网关的令牌。

要接续**已有收款库**，先停止原同步任务，将 `state` 指向原库所在的宿主机目录，并沿用原文件名和绑定参数。先执行下面的 `status` 核对原检查点，路径错误时 `sync` 可能创建新库。

以下示例由 UID 10001 在独立目录中写入新库。首次扫描前设置 `deposit_recipient` 为实际收款脚本哈希，核对资产、确认数和起始区块。使用快照时先核对日志覆盖区间。下例从创世开始，仅适用于保留完整历史的节点。

```bash
state=/var/lib/neo-exchange-receipts
if [ ! -d "$state" ]; then
  sudo install -d -m 0700 -o 10001 -g 10001 "$state"
fi
"${stack[@]}" run --rm --no-deps -T -v "$state:/state" agent-a \
  agent_outbox.py sync --db /state/gas.db --token-file /run/secrets/agent.token \
  --network-magic 0x334f454e --asset 0xd2a4cff31913016155e38e474a2c06d08be276cf \
  --recipient "${deposit_recipient:?请先设置收款脚本哈希}" --min-confirmations 3 --from-height 0
"${stack[@]}" run --rm --no-deps -T -v "$state:/state" agent-a \
  agent_outbox.py status --db /state/gas.db
```

续扫时在原终端重复上面的 Compose `sync` 命令。切换到 B 时，确认 A 的命令已退出，B 已追平并能核对检查点。只把调用中的 `agent-a` 换为 `agent-b`，保持同一数据库和初始参数。第 2、4 节的 `sync` 命令针对本机节点，容器部署请将相应的范围或断点参数用于上面的 Compose 命令。

### 从宿主机交付容器采集的事件

容器内的 `127.0.0.1` 指向对应网关。向宿主机的本地接收端交付时，另开宿主机终端，进入含 `scripts/` 的发行包或仓库根目录。使用能读写收款目录和数据库的服务账户（本例为 UID 10001，启用用户映射时使用对应的宿主机身份）。宿主机需要带 `sqlite3` 的 Python 3，无需 Agent 令牌。

容器内的 `/state/gas.db` 对应以下宿主机路径。若上面改过目录或文件名，这里同步修改。

```bash
state=/var/lib/neo-exchange-receipts
db="$state/gas.db"
python3 -B scripts/agent_outbox.py status --db "$db"
```

核对两端的网络号、资产、收款账户和检查点。在这个宿主机终端按第 3 节选择交付方式。在原终端保留 `stack` 和工作目录以便续扫。

## 2. 扫描并从断点继续

```bash
python3 -B scripts/agent_outbox.py sync --db "$db" \
  --token-file "$keys/read.token" --port 49342 --network-magic 42 \
  --asset "$asset" --recipient "$recipient" --min-confirmations 3 \
  --from-height 0 --page-size 64
python3 -B scripts/agent_outbox.py status --db "$db"
```

- 一个库绑定一组网络号、合约、收款脚本、最少确认数、初始高度和初始前块哈希。若既有业务已处理到 99，首次就将 `--from-height 0` 换成 `--from-height 100 --previous-hash "$hash99"`，其中 `hash99` 是已独立核对的第 99 块完整哈希。
- **每次续扫都重复同一条初始命令。** 脚本从本地检查点下一块开始，检查前块哈希。每次最多扫一页，`--page-size` 可在 1–64 间调整。可加 `--to-height 115` 限制末块，包含高度 115。实际末块还须有足够确认数，计算方式为链尖高度减区块高度加 1。
- `result=complete` 表示已提交一页。`candidate_count` 是这一页的候选事件数。零条也推进检查点。`result=idle` 表示本次没有可扫的新块。若 `scanned=false`，检查点仅代表用户提供的初始锚点，从创世开始时为高度 -1 和零哈希。
- `status` 可离线读取绑定、`checkpoint.height`、`checkpoint.blockhash`、待交付数 `pending` 和已确认收件数 `acked`。确认收件会保留事件，预留磁盘空间并备份整个数据库。不要手工删行或编辑游标。
- `sync` 将本页筛选结果中的所有交易 ID 与本库已保存的转入记录核对，含已确认收件的记录。若旧交易在新块再次出现，即使这次只有转出，整页也会返回 `duplicate_transaction`，不更新检查点，不给出其他交易的 `review`。同笔交易在同块产生多条不同通知仍可正常处理。核对范围限于当前库和本页可见的交易，换库时要另查历史收件箱。

沿用[区间扫描规则](AGENT_GUIDE.md)。只输出匹配该账户和合约的普通正额 HALT 转入。跳过 FAULT、区块级通知、铸造、自转、零额和单独的转出。同笔交易同时转入和转出时整页停下供人工核对。链上资产名称和原始通知文本不会进入消息。

## 3. 选择一种交付方式

### 业务系统拉取 JSONL

```bash
python3 -B scripts/agent_outbox.py export --db "$db" --limit 20
```

标准输出按保存顺序每行一个待收件事件，空队列无输出。失败时错误写到标准错误。导出不改变状态。只有接收方已持久写入数据后才执行 `ack`，一次可重复指定 `--event-id`，最多 100 个不同 ID。重复确认已收件的 ID 有效。批内出现未知 ID 时整批回滚。

以下离线示例用第二个 SQLite 文件模拟业务收件箱。可在完成 `sync` 后直接运行。它会**真实确认该库中的一批候选**，请仅用独立测试库体验。

```bash
python3 -B - "$db" "$state/demo-inbox.db" <<'PY'
import json, sqlite3, subprocess, sys
from contextlib import closing

tool = [sys.executable, "-B", "scripts/agent_outbox.py"]
source = ["--db", sys.argv[1]]
raw = subprocess.check_output(tool + ["export"] + source + ["--limit", "20"])
batch = [json.loads(line) for line in raw.splitlines()]
with closing(sqlite3.connect(sys.argv[2])) as inbox, inbox:
    inbox.execute("CREATE TABLE IF NOT EXISTS inbox(id TEXT PRIMARY KEY, event TEXT NOT NULL)")
    for row in batch:
        key = row["event_id"]
        stored = inbox.execute("SELECT event FROM inbox WHERE id=?", (key,)).fetchone()
        if not stored:
            inbox.execute("INSERT INTO inbox VALUES (?,?)", (key, json.dumps(row)))
        else:
            def evidence(event):
                return {k: v for k, v in event.items() if k != "confirmations"}
            if evidence(json.loads(stored[0])) != evidence(row):
                raise ValueError("event conflict")
if batch:
    ids = [part for event in batch for part in ("--event-id", event["event_id"])]
    subprocess.check_call(tool + ["ack"] + source + ids)
PY
```

### 将一批事件推给指定接收端

使用已有业务接收端时可替代上述拉取流程。下例假定本机监听 `127.0.0.1:8080`。

```bash
python3 -B scripts/agent_outbox.py deliver --db "$db" \
  --url http://127.0.0.1:8080/neo/receipts --limit 20 --timeout 5
```

`deliver` 每次只发一次 `POST`。`Content-Type` 为 `application/json`，顶层 `events` 数组的元素与 JSONL 相同。接收端应以 `event_id` 为唯一键，在提交全部事件后返回 HTTP 2xx 和 JSON 对象 `{"ack":["收到的完整事件 ID", "另一个完整事件 ID"]}`。ID 集合须与本次事件完全相同，可换序，不可重复。接收端遇到已经保存且内容一致的事件也应确认。

- `export` 和 `deliver` 每批 1–100 条，默认最多 100。`deliver` 在无待收件事件时返回 `idle`，不发送请求。确认成功返回 `acked` 和累计计数。
- HTTP 仅允许 `127.0.0.1` 和 `[::1]`。远程端点使用 HTTPS，采用 Python 标准证书验证。URL 不携带用户信息、查询串或片段。请求不转发节点令牌，不跟随重定向。需要业务认证时可使用本机受控转发服务。
- 套接字超时 `--timeout` 为 1–30 秒，默认 5 秒。超时、重定向、响应过大（超过 16 KiB）、缺失或不完整的 ACK 都保留待处理事件。请在排查后重跑。业务端已提交但回复丢失，或本机写入 ACK 失败时，下一次可能再次收到相同事件。

### 事件字段与去重

| 字段 | 业务用途 |
| --- | --- |
| `event_id` | 64 位小写十六进制。按网络号、区块哈希、交易 ID、执行序号和通知序号稳定生成。同一交易可含多条转入。 |
| `network_magic`、`asset`、`recipient` | 核对网络、NEP-17 合约和收款脚本哈希，按收款规则做业务归属。 |
| `amount` | 这一条通知的转入金额，以原始最小单位的十进制整数字符串表示。保留精确值，避免浮点转换。 |
| `blockindex`、`blockhash`、`txid`、`execution_index`、`notification_index` | 定位原始区块、交易和通知，支持独立复核。 |
| `confirmations` | 采集时的确认数。重扫同一事件时可变，不参与 ID 生成。 |

同一笔交易的通知可能分到不同交付批次。逐条核对时，匹配 [agent_receipt.py](../scripts/agent_receipt.py) 的 `events` 中同一执行序号和通知序号。该工具的 `--amount` 核对整笔交易对同一资产、同一收款方的转入总额。例如两条通知分别为 `9007199254740993` 和 `50`，完整回执应核对 `9007199254741043`。跨批时先按 `event_id` 去重并核全该笔交易的通知。业务记账只能采用一种口径，勿将回执合计与逐条通知再次相加。

## 4. 失败与恢复

命令成功退出码为 0。失败退出码为 1，返回 `result=uncertain` 和 `reason`。每次作业可先运行 `sync`，再让单个交付进程消费 `pending`，持续监测游标与积压。下游按至少一次投递设计，重复收件不能重复累计。

| 现象 | 处理 |
| --- | --- |
| `binding_mismatch` | 检查启动参数。若确需更换资产、地址、网络、确认数或起点，使用新的专用库并与业务收件箱核对重叠范围。 |
| `checkpoint_changed` | 另一进程已推进。重读 `status`，避免多个扫描作业争用同一数据库。 |
| `checkpoint_mismatch`、`block_mismatch`、`duplicate_transaction` | 暂停推进并核实网络、分叉、同步进度和上一检查点。不得自动跳块、删库或把另一分叉上的同一交易重复入账。 |
| `mixed_direction`、`too_many_events`、`amount_out_of_range` | 保留上次成功检查点。参照下方步骤定位交易，人工复核整块。 |
| `tool_error` 或响应不完整 | 保留上次成功检查点。结果过大时减小页长。日志不足时核对历史覆盖并恢复日志。单块仍无法验证时交人工复核。 |
| `transport_error`、`delivery_rejected`、`invalid_ack`、`database_error` | 核实节点或接收端状态、磁盘与 SQLite 可写性，先查 `status`，再重试相应命令。首次扫描失败时可能尚未初始化数据库。 |

扫描和交付分别提交。即使业务服务停机，已持久化到本地的候选仍在 `pending` 中。恢复时先检查绑定和业务收件箱，再重试未确认批次。保留数据库和最终业务凭据，以便处理历史回放、重启或重复投递。

### 定位需要人工复核的交易

`agent_receipt.py`、`agent_scan.py` 和 `agent_outbox.py sync` 遇到以下三种情况都返回退出码 1、`result=uncertain` 和原有的 `reason`。

- `mixed_direction` 表示同一交易对该资产和收款方既有转入又有转出。
- `too_many_events` 表示单笔匹配转入超过 16 条。
- `amount_out_of_range` 表示单笔匹配转入合计超过客户端支持的 `2^255 − 1` 个最小单位。

坐标核对通过时，`review` 只给出 `network_magic`、`blockindex`、`blockhash` 和 `txid`。区间查询只提示首笔需复核的交易。整页不会输出候选或更新检查点。`review` 仅用于查找原始记录，不能用于入账或确认收件。旧版可能没有此字段。若缺少坐标或遇到链尖、计数、断点或交易位置矛盾，先查明原因，不要从请求范围推算交易所在区块。

以从创世开始的示例库为例，假设 `review.blockindex=100`。

1. 停止自动续扫，保存本次响应并查 `status`。若上次成功检查点低于 99，给原 `sync` 命令追加 `--to-height 99`，逐页核对并保存到 99。若更早出现异常，先处理前面的区块。初次失败尚未初始化时，仍使用原始绑定。高度 0 发生异常时没有前一页。
2. 按 `review.blockhash` 和 `review.txid` 通过 [Agent 区块转账与回执查询](AGENT_GUIDE.md) 核对网络、区块、前块哈希、确认数和执行结果。结合独立可信账本，人工核对第 100 块中**所有**涉及该资产和账户的交易及通知，包含同块的其他普通收款。记录原始证据、处理决定和去重坐标。任何一笔未核清时，保持暂停。
3. 核清旧库的 `pending` 与业务收件箱，保留旧库和人工处置记录。只有在业务系统已完整处理第 100 块、并独立确认其完整哈希 `$hash100` 后，才可用新库从 101 开始。后续重复以下命令。不要修改旧库的绑定或手工推进游标。

```bash
python3 -B scripts/agent_outbox.py sync --db "$state/gas-after-100.db" \
  --token-file "$keys/read.token" --port 49342 --network-magic 42 \
  --asset "$asset" --recipient "$recipient" --min-confirmations 3 \
  --from-height 101 --previous-hash "$hash100" --page-size 64
```
