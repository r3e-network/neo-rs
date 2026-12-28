# neo-rs · Neo N3

[同步进度](#同步进度) · [私有测试网](docs/DEVNET.md) · [节点角色](docs/NODE_ROLES.md) · [Quick start](#quick-start)

## 同步进度

解压后进入同时含 `neo-node`、`docs` 和 `scripts` 的目录。以下示例假定程序已在 `PATH`。直接运行时，Linux 和 macOS 用 `./neo-node`，Windows PowerShell 用 `.\neo-node.exe`。已有节点保持原配置、工作目录和存储路径，仅在另一个终端执行查看命令。

**新建主网全节点**时，用独立的工作目录。在节点日志中查看 `neo::sync`。

```sh
neo-node --network mainnet --role full --storage ./data/mainnet
```

**查看进度**时，把 `--storage` 指向节点已经创建的同一存储目录。按 Ctrl+C 结束查看，节点继续运行。

```sh
neo-node sync-status --storage ./data/mainnet --follow
```

- 下载时显示已下载字节、已知总量和可估计的速度与剩余时间。验包、写入账本、重放区块、追赶同伴各有自己的阶段。下载到 100% 之后仍需检查同步状态。
- 去掉 `--follow` 读取一次。加 `--json` 输出机器可读数据。`stopped` 表示节点已正常停止。样本时间在未来或距今超过 30 秒时，先核对系统时间、进程和日志。详见[字段与状态](docs/fast-sync.md#observe-sync-progress)。
- 启动参数 `--web` 启用[登录管理台](docs/admin-console.md)。`--explorer` 独立启用浏览器。`--agent` 需要专用令牌，配置见 [Agent 指南](docs/AGENT_GUIDE.md)。本机查看进度无需启用任何监听服务。

私网试用可在另一工作目录运行 `neo-node devnet --nodes 4 --web --explorer`。将 `4` 改成 `1` 或 `7` 可切换规模。不同私网使用独立目录和测试身份。

## Quick start

Run the MainNet example above from a fresh working directory. In a second terminal, use the same storage path to watch progress. For a running node, start only the viewer. The viewer reads a status file without opening the database. Use `--follow --json` for one JSON object per update. A completed download still needs verification and import. Check the ledger height, peer status and [readiness](docs/MONITORING.md) before relying on the node.

| Task | Guide |
| --- | --- |
| Inspect effective settings or start a local network | [CLI](docs/CLI_USAGE.md) · [Roles](docs/NODE_ROLES.md) · [Devnet](docs/DEVNET.md) |
| Restore from a signed snapshot | [Fast sync](docs/fast-sync.md) · [Independent checks](docs/NCSP_INDEX_PROOFS.md) |
| Prepare a replacement consensus node | [Stage without a signer](docs/fast-sync.md#stage-a-cold-replacement) · [Operations](docs/OPERATIONS.md) |
| Verify exchange history and receipts | [History requirements](docs/fast-sync.md#require-history-at-installation) · [Exchange](docs/EXCHANGE_DEPLOYMENT.md) |
| Manage the node or monitor it from an Agent | [Web](docs/admin-console.md) · [Agent](docs/AGENT_GUIDE.md) · [Council](docs/COUNCIL.md) |
| Deploy and upgrade | [System integration](docs/SYSTEM_INTEGRATION.md) · [Upgrades](docs/UPGRADE_GUIDE.md) |

These paths refer to the complete extracted archive. Installers may copy only executables and configuration. Build instructions and developer tests require the [matching source tree](https://github.com/r3e-network/neo-rs). See [LICENSE](LICENSE).
