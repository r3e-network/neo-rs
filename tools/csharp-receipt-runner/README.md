# 离线导出 Neo N3 主网执行收据

使用 .NET 10 和本地已编译的 [Neo C# v3.11.6 参考程序集](../parity-oracle/README.md)。从仓库根目录运行下列命令。默认读取 `tools/parity-oracle/csharp-oracle/bin/Release/net10.0`，可用 `-p:OracleDir=...` 指定其他目录。构建只使用本地依赖。导出过程不启动 P2P 和 RPC。

```sh
tool=tools/csharp-receipt-runner
dll=$tool/bin/Release/net10.0/csharp-receipt-runner.dll
config=/path/to/neo-node-v3.11.6/src/Neo.CLI/config.mainnet.json
package=/path/to/chain.0.acc
dotnet build "$tool" -c Release
dotnet "$dll" "$config" "$package" 0 genesis.jsonl
```

第三个参数是包含在内的结束高度。默认使用 MemoryStore，适合小范围检查。长区间用 RocksDB，需要本机 NuGet 缓存含 `Neo.Plugins.Storage.RocksDBStore 3.11.6`、`RocksDB 11.14.0.8969` 和 `ZstdSharp.Port 0.8.7`。

```sh
dotnet build "$tool" -c Release -p:EnableRocksDb=true
dotnet "$dll" "$config" "$package" 3000 receipts.jsonl replay-db
```

每次从创世开始。输出文件和可选的第五个参数所指数据库目录必须尚不存在。导出器保留本次新建的数据库，不支持续跑。输出先写入同目录的 `.partial` 文件，完成全部校验并关闭存储后才发布 JSONL。异常中断可能留下未完成的临时文件。

导出器核对主网配置、创世块、逐块规范编码、高度及前哈希，通过 `Blockchain.Import(Verify: true)` 每批导入至多 500 块。该选项验证区块头及其见证，导入不重做交易池准入检查。收到每批完成响应后，再核对账本高度、区块哈希及收据行数。只解码到指定高度。若到达包尾，要求文件恰好结束。

每个高度一行，`block_log.executions` 按顺序保存 OnPersist 和 PostPersist，`transactions` 按块内顺序保存交易哈希及各自的 Application 执行。字段覆盖触发器、VM 状态、GAS 整数字符串和异常是否存在。导出不包含事件、栈、异常原文或状态根。跨实现比对需另行运行[状态与收据验证器](../state-root-diff/README.md)。

## 离线回归

沿用上面的路径变量，使用已编译的 DLL 和 Python 3.8 以上版本。任选一条命令，第二条需要启用 RocksDB 的构建。

```sh
python3 -B "$tool/check.py" "$dll" "$config" "$package"
python3 -B "$tool/check.py" "$dll" "$config" "$package" --rocksdb
```

脚本只读取主网包的高度 0–501，在新临时目录核对创世、跨批导入、区块头哈希和两笔交易的收据。它还检查损坏的输入、越界高度、不同分叉设置及已有输出不会导致误发布。`--rocksdb` 额外逐字节比较两个存储后端的结果。该区间没有 FAULT 交易。
