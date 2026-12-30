# neo-rs documentation

This is the **source checkout** index. For a native release, open `README.md`
beside `neo-node` in the extracted archive. Its [source](../README.native.md)
links to the manuals included with the binaries. The one-line installers
install the programs and an example configuration. Keep the extracted
archive if you also need the operator scripts.

Start with the [v1.3.2 release notes](releases/v1.3.2.md) for downloads and
upgrade instructions. The v1.3.0 tag has no release assets.

中文入口 · [v1.3.2 发布与升级](releases/v1.3.2.md) · [一键私网](DEVNET.md) · [节点角色](NODE_ROLES.md) ·
[管理台](admin-console.md) · [系统服务](SYSTEM_INTEGRATION.md) ·
[外部 Agent](AGENT_GUIDE.md) · [委员会交易](COUNCIL.md) ·
[交易所对账](EXCHANGE_INTEGRATION.md)

## Start a node

| Goal | Start here |
| --- | --- |
| Run a node or inspect a configuration | [Build from source](../neo-node/README.md), [command line](CLI_USAGE.md) and [role presets](NODE_ROLES.md) |
| Start a private network that produces blocks | [One, four or seven validators](DEVNET.md). Add `--web` to manage it or `--explorer` to browse blocks. Each listener is opt-in. |
| Select storage and bootstrap history | [Fast sync](fast-sync.md), [progress reporting](fast-sync.md#observe-sync-progress) and the [source checkout sync runner](../tools/sync-monitor/README.md) |
| Install a host service or deploy a container | [System integration](SYSTEM_INTEGRATION.md), [deployment guide](DEPLOYMENT.md) and [Kubernetes example](../deployment/k8s/README.md) |
| Run a NeoFS storage node | [Storage role](NODE_ROLES.md#neofs-storage). To fetch N3 blocks from a container, use [NeoFS archive sync](neofs-sync.md). |
| Verify two upstream RPC nodes | [Independent replay gateway](neo-validator.md) and [sample configuration](neo-validator.example.toml). For the on-chain StateValidator role, see [node roles](NODE_ROLES.md). |
| Run a browser light client | [Open a release bundle](../neo-web/README.md) or [build the light client](light-client.md) |

## Operate and integrate

| Task | Guides |
| --- | --- |
| Administer a running node | [Web console](admin-console.md) covers login, access policy, wallet setup, transaction review and manual approvals. |
| Review and hand off governance transactions | [Council workflow](COUNCIL.md) covers manual input, Neo3Scan, optional AI review and signature export. |
| Connect an external monitor | [Local Agent and MCP clients](AGENT_GUIDE.md). The [AI diagnostics architecture](AI_FIRST_AUTONOMOUS_NODE.md) describes the separate RPC integration. |
| Run exchange infrastructure | [Deployment and indexes](EXCHANGE_DEPLOYMENT.md) and [receipt and outbox integration](EXCHANGE_INTEGRATION.md) |
| Set RPC policy | [RPC hardening](RPC_HARDENING.md), [rate limiting](RATE_LIMITING.md) and [security reference](SECURITY.md) |
| Investigate service health | [Operations](OPERATIONS.md), [metrics](METRICS.md), [dashboards and alerts](MONITORING.md) and [tracing](TRACING_INSTRUMENTATION.md) |
| Upgrade or roll back | [Upgrade and recovery guide](UPGRADE_GUIDE.md) |

## Work with snapshots

Start with [source selection and role requirements](fast-sync.md). Decide
which history the receiving node needs before selecting a snapshot.

- [NCSP v3](ncsp-v3.md) describes the compact ledger and its retained data.
- [Package signing](ncsp-signing.md) covers the publisher's signature.
- [Indexed v4 verification](NCSP_INDEX_PROOFS.md) separates package identity,
  the chain checkpoint, contract state proofs and operator-attested indexes.
- [NCSP module map](ncsp-modules.md) locates the implementation and tests.

## Build, verify and release

- [Contributing](../CONTRIBUTING.md), [toolchain](TOOLCHAIN.md),
  [code style](STYLE.md) and [release checklist](RELEASE.md)
- [Architecture](../ARCHITECTURE.md), [architecture decisions](adr/README.md),
  [plugin integration](PLUGIN_SYSTEM.md) and [lock ordering](LOCK_ORDERING.md)
- [Protocol checks](PROTOCOL_CONSISTENCY.md) and [formal checks](formal-verification/QUICKSTART.md)
- [Cross-client comparisons](../tools/parity-oracle/README.md),
  [offline block replay](../tools/state-root-diff/README.md) and
  [C# execution receipts](../tools/csharp-receipt-runner/README.md)
- [Profiling](profiling.md) and [benchmark regression testing](BENCHMARK_REGRESSION.md)
- [Consensus signing buffers](consensus-signing-key-zeroize.md),
  [TEE filesystem permissions](tee-fs-acl.md) and [SGX quote service](tee-sgx-quote-service.md)

## Evidence and historical records

Use each report's revision, inputs, network and height range when comparing
results. For launch commands and current defaults use the guides above.

| Evidence | Scope |
| --- | --- |
| [v1.3.2 核对记录](releases/v1.3.2-validation.md) | Gates, performance summary, and limits for v1.3.2 |
| [v1.3.1 核对记录](releases/v1.3.1-validation.md) | Checks and limits for the corrected release |
| [v1.3.0 发布前核对记录](releases/v1.3.0-validation.md) | Historical installation, distribution, network and replay evidence for the [source tag](releases/v1.3.0.md) |
| [Bug ledger](BUGFIX_LEDGER.md) and [optimization review](OPTIMIZATION_REVIEW.md) | Initial audit, reproduction records and comparisons |
| [Consensus recovery review](CONSENSUS_RECOVERY_REVIEW.md) | Recovery, supervision and local transaction handling |
| [Snapshot restore review](NCSP_RESTORE_REVIEW.md) and [sync acceptance](NCSP_SYNC_ACCEPTANCE.md) | Restore checks, sync phases and delivery evidence |
| [Protocol status](protocol-consistency/STATUS.md) and [sample reports](protocol-consistency/reports/) | Dated root comparisons and RPC samples |
| [Three-way audit](THREE_WAY_PARITY_AUDIT.md) and [N3 v3.10.2 delta](protocol/NEO_3.10.2.md) | Version-specific protocol comparisons |
| [Performance baselines](performance-baselines.md) and [storage and NCSP measurements](ETHREXDB_AND_NCSP.md) | Workloads, measurement methods and results |

The [archive](archive/README.md) preserves older designs and superseded
procedures alongside links to their current replacements.
