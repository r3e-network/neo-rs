# 状态根核对与历史脚本迁移

以下示例从源码仓库根目录执行，使用 Python 3.11 或更高版本。Windows 可将 `python3` 换为 `py -3.11`，多行命令合并成一行。需要从创世重放并核对执行收据时，请用[持久化验证器](README.md#持久化-mainnet-全链验证器)。仅查询现有节点的状态根无法核实本机是否执行了每笔交易。

## 准备两个独立来源

示例假设本机 neo-rs RPC 监听 `127.0.0.1:10332`，另一套独立 Neo/C# 节点通过 `127.0.0.1:30332` 提供参考。请替换成实际地址，确认两端的 `getversion` 网络号、目标高度的 `getblockhash` 一致，且都能查询所需的历史 `getstateroot`。两个公共种子相互一致只能说明这两个来源一致，不能说明本机节点与参考一致。

## 核对有限范围

```bash
python3 scripts/validate-state-roots.py \
  --local http://127.0.0.1:10332 --reference http://127.0.0.1:30332 \
  --start 0 --end 10 --workers 2 --batch 11 --output roots-0-10.json
```

起止高度都包含在内。本地 `getstateheight` 的 `localrootindex` 未达到目标时脚本会等待。只有所有请求的高度均匹配才算通过。缺失或错误应单独复查。

## 并行核对、续跑和抽样

```bash
python3 scripts/mainnet-full-verify.py \
  --local http://127.0.0.1:10332 --reference http://127.0.0.1:30332 \
  --start 0 --end 100 --parallel 4 --stride 1 \
  --checkpoint-db roots-0-100.sqlite --report-dir root-reports
```

续跑时复用相同参数和检查点。更换节点、网络、范围或步长时使用新路径。默认每个高度都核对，`--stride 10` 仅核对 0、10、20 等采样高度，不能外推连续覆盖。旧脚本的报告和进度文件不可作新检查点。不要根据报告文件是否存在判断成功。

## 连续跟踪本地同步

```bash
python3 scripts/continuous-stateroot-validation.py \
  --local http://127.0.0.1:10332 --reference http://127.0.0.1:30332 \
  --batch 100 --workers 2 --stop-at 100 \
  --status-file roots-status.json --resume-file roots-resume.json
```

去掉 `--stop-at` 可持续跟踪。首次无进度文件时从创世开始，之后从记录的下一高度继续。显式 `--start` 会覆盖起点。进度代表已处理位置，可能包含差异。值班时须查看本次状态中的 `total_mismatched`、`total_errors` 和 `recent_mismatches`，保留各次结果，不能仅凭退出码判定全程一致。

## 旧入口对应关系

| 原脚本 | 现用入口 |
| --- | --- |
| `verify_state_roots_rpc.py` | [validate-state-roots.py](../../scripts/validate-state-roots.py)，使用 `--local` 和 `--reference` |
| `parallel_verification.py`、`optimized_verification_runner.py`、`full_mainnet_verification.sh`、`full_mainnet_verification_runner.py` | [mainnet-full-verify.py](../../scripts/mainnet-full-verify.py) 的 `--parallel` 和显式高度范围 |
| `smart_sampling_verification.py`、`continue_verification.py` | 同上，分别使用 `--stride` 和 `--checkpoint-db` |
| `continuous_verification.py` | [continuous-stateroot-validation.py](../../scripts/continuous-stateroot-validation.py) |

完整验收标准见[协议一致性说明](../../docs/PROTOCOL_CONSISTENCY.md)。
