# Kubernetes 单节点示例

本目录提供一个 N3 主网全节点。组合配置在 `config.toml` 设置 `role = "full"`，关闭 RPC，不启用 Web、Agent、区块浏览器、签名或自动升级。运行需要可访问主网的 Linux/amd64 集群。**渲染清单可以完全离线进行。**

## 离线预览

在仓库或包含 `deployment/` 的原生包根目录调用内置 [Kustomize](https://kubernetes.io/docs/tasks/manage-kubernetes-objects/kustomization/)，或使用独立的 `kustomize build deployment/k8s`。

```sh
kubectl kustomize deployment/k8s
```

预览不连接集群、不拉取镜像、也不安装资源。交付前核对三项输出。

- `ConfigMap/neo-node-config-<哈希>` 从 `config.toml` 生成。内容变化会改变名称和 Pod 模板的引用。只放公开配置，不要放钱包、令牌或密码。
- `Service/neo-node` 是 [StatefulSet 的无头服务](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/)，负责 Pod 的稳定网络标识，只声明 TCP 10333 的 P2P 端口。没有 Ingress、NodePort 或外部负载均衡器。P2P 仍可能在集群内跨命名空间可达，按部署要求另配网络策略。
- `StatefulSet/neo-node` 合并 `single-node.yaml` 后运行一个 `neo-node-0`，沿用镜像入口及 `run` 参数。配置只读挂载到 `/etc/neo/config.toml`，数据卷挂载到 `/data`，MDBX 账本在 `/data/mainnet`。

有匹配的原生 `neo-node` 时，还可独立预检节点配置。以下命令仅使用示例路径，不创建 PVC，不检验实际镜像或卷权限。

```sh
neo-node --config deployment/k8s/config.toml --network mainnet --storage ./mainnet --backend mdbx --health-bind 127.0.0.1 --health-port 9090 --health-min-peers 1 --check-config
```

## 部署前核对

1. 使用独立命名空间，确认没有同名资源。示例引用 `ghcr.io/r3e-network/neo-rs:latest`，部署前建议改为审核过的版本或镜像摘要。默认申请 4 CPU、8 GiB 内存，内存上限 16 GiB。替换镜像时保留入口脚本及 `/usr/bin/curl`，并核对架构。
2. 需要能分配 200 GiB `ReadWriteOnce` PVC 的默认 StorageClass，或提前指定匹配的存储类。按账本增长和快照缓存调整容量。容器以 UID/GID 10001 运行，根文件系统只读。确认卷驱动支持 `fsGroup` 或已授予该账号写权限。`/data` 持久保存账本、`/data/bootstrap` 缓存及插件目录，`/tmp` 和 `/dev/shm` 使用临时卷。
3. 节点需要 DNS 和外连 P2P。新卷默认还会在网络服务启动前下载、校验和导入快照，需允许相应的 HTTPS 出站。只使用 P2P 同步时，在首次运行前把 `[fast_sync]` 中的 `auto` 改为 `false`。这会延长追平时间。
4. 通过组织的部署流程发布审核后的组合清单。更新时由平台替换镜像，保留 PVC，预留 180 秒退出宽限。单副本重启期间服务会中断。

## 监听与探针

组合配置用 `NEO_HEALTH_BIND=127.0.0.1` 和 `NEO_HEALTH_PORT=9090` 覆盖镜像的默认健康端口 8080。健康和指标路由不带认证，只在 Pod 内回环监听，不由 Service 发布。模板取消了按 Pod IP 自动抓取的注解。`[telemetry.metrics] enabled = false` 关闭额外监听，健康端口仍提供 `/metrics`。

[Kubernetes 探针](https://kubernetes.io/docs/concepts/workloads/pods/probes/) 在容器内直接执行 `curl`。启动探针每 30 秒检查一次 `/livez`，连续 1440 次失败才触发重启，约 12 小时。预计导入更久时提前调大窗口。启动通过后，存活探针继续检查 `/livez`。就绪探针单独检查 `/readyz`，要求至少 1 个对等节点，本地已提交高度落后于已知区块头的上限沿用默认 300 块。就绪失败不会单独触发重启，也不能用就绪成功证明历史数据完整。

## 切换网络或沿用已有配置

- **切到公共测试网**。在独立副本中将 `statefulset.yaml` 的 `NEO_NETWORK` 和 `NEO_STORAGE` 一起改为 `testnet`、`/data/testnet`。同步将 `service.yaml` 的 `port` 和 `single-node.yaml` 的 `containerPort` 改为 20333，保留 `targetPort: p2p`。用独立命名空间和新卷，勿复用主网数据。对应修改预检命令的网络和存储路径，重新渲染。健康端口仍为 9090。
- **沿用裸清单**。单独使用 `statefulset.yaml` 时，仍须自行提供同命名空间的 `neo-node-config`（键 `config.toml`）和管理网络标识的 `neo-node` 无头服务。此时组合补丁不生效，原始模板保留 `0.0.0.0:9090`、HTTP 探针和 Prometheus 注解。请按实际网络环境限制访问。不要把同目录所有 YAML 当作独立资源逐个发布。

其他托管方式与业务接入见[系统集成指南](../../docs/SYSTEM_INTEGRATION.md)。
