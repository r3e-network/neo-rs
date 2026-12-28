# Neo-RS AI-First Autonomous Node Architecture

This guide describes the optional `neo-probe` diagnostics worker and the MCP
gateway on the node's RPC listener. For an external monitor with its own
local listener, token and tool catalog, see the [Agent guide](AGENT_GUIDE.md).
For interactive analysis and signing approvals, see the [Web console](admin-console.md).
Protocol comparisons are recorded in the [verification reports](protocol-consistency/STATUS.md).

## Core Design Principles

1. **Consensus Purity**: The AI control plane operates exclusively in the local operational plane (telemetry, P2P peer reputation & temporary IP bans, heavy-RPC concurrency shielding, local unconfirmed mempool fee floors, and isolated `neo-probe` diagnostics). It never touches `NeoVM`, gas schedules, `MdbxStore`, `StateRoot`, or dBFT watermarks.
2. **4-Layer Anti-Evil & Anti-Key-Theft Constitution (`neo-ai-constitution-v1`)**:
   - **Layer 1 — Compile-Time Crate Isolation**: `neo-probe` has zero transitive dependencies on `neo-wallets` or `neo-keystore` (enforced by `layer_boundary_tests`). `neo-rpc-server` has zero dependency on `neo-probe` and binds via the JSON DTO trait `McpAiOpsBridge`.
   - **Layer 2 — Zero Secret Capabilities**: Neither `RuntimeHost`, `McpChainReader`, nor `McpAiOpsBridge` receives wallet handles, private keys, signing callbacks, or shell/file tools.
   - **Layer 3 — Value-Level Redaction & Taint Firewall**: `redact_secrets_in_text` scrubs PEM blocks, `Bearer`/`Basic` tokens, URI credentials, inline labeled secrets (`password`, `token`, `bearer`, `wif`, `nep2`, etc.), and Base58Check-verified Neo WIF (`K`/`L`, 52 chars) and NEP-2 (`6P`, 58 chars) strings before persistence or egress. Prompt-injection detection rejects tainted evidence records even if submitted with a valid capability token.
   - **Layer 4 — Immutable Ceilings & Reversible Leases**: `AiConstitution` hard-clamps lease TTLs, mempool fee floors (`10_000..=50_000` bps), heavy-RPC caps, concurrent peer bans, and protects loopback, private, seed, and trusted peer IPs as well as an anti-eclipse floor. Every defensive mutation is granted as a TTL-bounded `DefenseLease` with kill-switch and SLI-regression auto-rollback.

## Autonomous OODA Loop & Self-Iteration

- **Perception (`neo-probe::ai_agent::perception`)**: Samples 5 planes (`chain/consensus`, `p2p threat`, `rpc pressure`, `mempool/execution`, `resources`), computes a composite `NodeSliScore` (`0..=10_000` bps), and runs deterministic multi-vector DoS/SRE detectors (`RpcIpFloodDos`, `DistributedRpcDos`, `SenderAdmissionBurst`, `ToxicScriptBurst`, `MempoolFeeEscalationDos`, `SyncFrontierStall`, `MemoryPressureHigh`, `DiskSpaceLow`, `SubsystemDegraded`).
- **Pre-Consensus Multi-Dimensional Firewall (`neo-system::mempool::tx_firewall`)**: Blocks abusive unconfirmed traffic across `tx:<u256>`, Notary-aware `sender:<u160>`, `script:<sha256>`, and static `contract:<u160>` dimensions with TTL leases (`5s..=15m`), lock-free empty fast path, active mempool eviction, P2P `Inv`/ingress scoring, RPC/proposal filtering, and post-commit `prune_committed_hashes` so canonical block replay always keeps 100% C# `v3.11.6` parity.
- **Anti-Churn Mempool Defense (`neo-system::mempool::fee_escalation`)**: Combines algorithmic de-thrashing (`O(min(|V|, |U|) log N)` block-transition merge, zero-sort in-place `WitnessTicketCache` compaction, tail-churn `CandidateBlockTemplate` reuse) with a verified-only per-sender micro-fee-escalation & micro-RBF detector (uniform-fee batches exempted; invalid signatures cannot spoof senders). Under attack, OODA activates reversible `EnableMempoolAntiChurn` hysteresis (`+10%` replacement/eviction fee bump + per-sender cap), restoring exact C# `+1` datoshi baseline on rollback/expiry.
- **Dynamic RPC Rate Limiting (`neo-rpc-server::middleware::rate_limiter`)**: Adds pre-body HTTP `429` per-IP throttling (`5s..=15m`), dynamic `cost_multiplier` (`1..=10`, `Cheap` tier exempt), and rolling 30s offender telemetry shared across `HttpGate`, JSON-RPC routes, and `/mcp`.
- **Living Node Keep-Alive & Crash Recovery (`neo-node::startup::tasks`, `ops::{supervisor, crash_recovery, doctor}`)**: Zero-unsafe supervised background tasks with secret-scrubbed panic capture and bounded backoff, optional `--supervise` parent watchdog, `RUNNING.lock` sentinel + boot crash postmortem ingestion, poison-pill `mempool.snapshot.restoring` consume-on-load quarantine, `doctor --repair` torn-JSONL tail repair (strictly excluding `consensus-watermark-*.jsonl`), live `/livez`/`/readyz` persistence-poison checks, and closed-loop `OutcomeVerifier` escalation (`0 -> 1 -> 2`).
- **Decision (`neo-probe::ai_agent::decision`)**: Evaluates internal detections and external Hermes `DefenseProposal` submissions against `OperationalPolicy`, deterministic evidence hashes, prompt-injection checks, and `AiConstitution` ceilings.
- **Defense (`neo-probe::ai_agent::defense`)**: Issues reversible TTL-bounded `DefenseLease`s mapped to inverse rollback actions (`QuarantinePeerIp <-> ReleasePeerIp`, `TightenRpcShield <-> RelaxRpcShield`, `ThrottleRpcClientIp <-> ReleaseRpcClientIp`, `TightenRpcRateLimits <-> RelaxRpcRateLimits`, `RaiseMempoolFeeFloor <-> ResetMempoolFeeFloor`, `EnableMempoolAntiChurn <-> DisableMempoolAntiChurn`, `BlacklistTransaction <-> UnblacklistTransaction`).
- **Episodic Memory (`neo-probe::ai_agent::learning`)**: Appends secret-redacted outcome records and SLI reward deltas to a SHA-256 hash-chained `.episodes` journal with BM25-style keyword recall and bounded threshold tuning (`AdaptivePolicyTuner`, always clamped by `clamp_constitutional()`).
- **Hermes Skill Distillation (`neo-probe::ai_agent::skills`)**: Distills empirically proven, zero-rollback playbooks (`trials >= 2`, `ewma_reward_bps > 0`, `auto_rollbacks == 0`) into path-jailed, `agentskills.io`-compliant `<skills_dir>/<slug>/SKILL.md` files and `<skills_dir>/MEMORY.md`.

## Feature Bundle & Configuration

Build the complete AI-first autonomous node with:

```bash
cargo build --release -p neo-node --features ai-first
```

`ai-first` enables `mdbx`, `ai-diagnostics`, `mcp` and `admin`. On an
enabled [RPC listener](RPC_HARDENING.md), set `[rpc] enable_mcp = true`
for `POST /mcp` and `GET /llms.txt`. The example below starts in
observation mode. Use your own model endpoint and model name.
`--autopilot` enables active diagnostics and sets `enable_mcp` only when
that RPC option is unset. It does not start the separate `--agent` or
`--web` listeners.

```toml
[rpc]
enable_mcp = true

[diagnostics]
enabled = true
observe_only = true
kill_switch = false
allow_peer_quarantine = false
allow_rpc_shield = false
allow_mempool_fee_tuning = false
allow_autonomous_tuning = false
audit_enabled = true
audit_path = "./data/diagnostics.jsonl"
skills_dir = "./data/hermes-skills"
agent_capability_token_env = "NEO_AGENT_CAPABILITY_TOKEN"

[diagnostics.model_provider]
kind = "hermes"
endpoint = "http://127.0.0.1:8000/v1/chat/completions"
model = "hermes-3-llama-3.1-70b"
```

## RPC MCP gateway for Hermes Agent

The [RPC handler](../neo-rpc-server/src/mcp.rs) currently advertises
`2024-11-05` in its initialization response. Discover the tools on the
listener you actually use.

- **Resources**:
  - `neo://node/constitution`
  - `neo://node/perception/live`
  - `neo://node/defenses/active`
  - `neo://node/memory/episodic`
  - `neo://node/skills/catalog`
  - `neo://node/sre/status`
- **Prompts**:
  - `neo_autonomous_guardian`
  - `neo_incident_postmortem`
  - `neo_tx_safety_auditor`
- **AI Ops Tools**:
  - Read-only: `neo_ai_get_constitution`, `neo_ai_perceive_node`, `neo_ai_query_episodic_memory`, `neo_ai_list_learned_skills`, `neo_ai_read_learned_skill`, `neo_ai_diagnose_node`, `neo_ai_active_defenses`, `neo_ai_self_heal_status`
  - Capability-gated (require matching `X-Neo-Agent-Capability` header verified in constant time against the SHA-256 digest of `NEO_AGENT_CAPABILITY_TOKEN`; unauthorized requests return `-32001`): `neo_ai_propose_defense`, `neo_ai_revoke_defense`, `neo_ai_block_target`, `neo_ai_throttle_traffic` (supports IP throttle, `cost_multiplier`, and `mempool_min_bump_bps`).

`neo-node mcp --rpc URL` is a read-only snapshot adapter. The separate
`neo-node mcp --agent-url URL --token-file PATH` adapter uses the local
Agent's permissions and tool list. Neither adapter grants RPC AI defense
permissions.

After `initialize`, clients can send `notifications/initialized` without an
ID and then `ping` with an ID. HTTP accepts JSON-RPC 2.0 notifications in
the `notifications/` namespace with an empty 202 response. Stdio sends no
notification reply. A `ping` request returns `{}` under `result` and echoes
the ID without a chain read. HTTP authentication and rate limits still
apply. Acknowledging `notifications/cancelled` does not stop running work.

### Chain tool response size

The shared HTTP and stdio MCP handler limits successful results from
`neo_get_account_portfolio`, `neo_get_contract_manifest`, `neo_get_application_log`
and `neo_simulate_transaction` to **1 MiB** (1,048,576 bytes) per JSON-RPC
response. This includes the original request ID, UTF-8 encoding, taint
envelopes and JSON string escaping. HTTP headers and the stdio line ending
are excluded. At the limit the full result is returned. Above it, the handler
returns `-32000` with the original ID and the message
`MCP chain response exceeds 1 MiB`, without a partial result. Repeating the
same oversized read will not help. This limit does not change native RPC
responses or enable live chain tools on the snapshot-only stdio adapter.

The HTTP gateway charges the Standard rate limit once per request. A tool
that calls an Expensive RPC also consumes that tier's quota. Exhausting
the gateway quota still returns HTTP 429. If the backing RPC reports a
rate limit or an internal fault, the tool returns MCP `-32000` and sets
`error.data.rpc_code` to `-32001` or `-32603`, respectively. The MCP
capability error remains `-32001`. Tool errors omit internal data and
replace RPC details over 4 KiB with a short message.

When the token tracker is absent, portfolio reads use one ledger snapshot
for native NEO and GAS balances. An absent account has a zero balance.
If the snapshot or either balance is unavailable, the tool returns
`-32000` without a partial portfolio.

The full SRE status resource `neo://node/sre/status` and the
`neo_ai_self_heal_status` tool share the node's heavy RPC concurrency limit.
Both enforce the same 1 MiB encoded response limit. An oversized result
returns `-32000` with `MCP SRE status exceeds 1 MiB` and no partial status.
The constitution and live perception resources remain accessible when
all heavy RPC slots are occupied.

`neo_ai_read_learned_skill` accepts a skill slug of at most 64 ASCII
characters. The node checks the file size and bounds the read even if
the file grows. The complete escaped response must also fit in 1 MiB.
Oversized content returns `-32000` with `MCP skill response exceeds 1 MiB`
and no partial Markdown. An overlong slug returns `-32602` without being
echoed. Custom file-backed bridges can implement
`read_learned_skill_bounded` to enforce the limit during file access.

### Interpreting read-only diagnostics

- `neo_get_block_count` and `neo_get_node_status` count genesis. For counts from 1 through 4,294,967,294, subtract one to get the zero-based tip. The native count saturates at 4,294,967,295, which can represent either of the last two heights. The TUI leaves the tip unknown in that case. If the ledger count cannot be read, retry after JSON-RPC error `-32000`. Optional status fields can be null during contention.
- `neo_get_node_status.state_lag` is the local root index minus the validated root index. A missing index or a validated index ahead of the local observation produces `null`. The status retains each observed index. Equal indices give zero.
- `neo_get_node_status.network_magic` comes from the attached system's network setting over HTTP and from the existing `getversion.protocol.network` response over stdio. Missing or invalid evidence produces `null`. For chain identity, also compare the expected genesis hash with `getblockhash [0]` before reusing cached data.
- Over stdio, initialization reads only `getversion` and a count query reads only `getblockcount`. A status request shares a five-second deadline across all reads. The adapter accepts RPC bodies up to 1 MiB for status fields and 16 MiB for `getrawmempool(true)`, counting the two arrays without retaining their hashes. When a remote version or either pool count is unavailable, the relevant status fields are null. The initialization handshake can still report the local adapter version.
- `neo_ai_perceive_node` and `neo://node/perception/live` read a cached snapshot at the current local height within `event_freshness_ms`. During startup, after a height change or when the sample expires, they can return `{"available":false,"reason":"fresh_perception_unavailable"}`. Retry after the next sampling interval. Polling does not advance telemetry counters.
- `neo_ai_diagnose_node` takes a new peer sample. A null `sync.peer_gap_blocks` means there is no usable peer height. Check `sync.reason` and `sync.next_check` before interpreting a stall verdict.
- `neo_ai_query_episodic_memory` accepts up to 512 Unicode characters in `query`. Longer queries return `-32602` without searching the ledger. An empty query returns recent episodes first. The result limit remains 1 to 50.

## Bundled Hermes Skill

The [Hermes skill](hermes-skill/neo-autonomous-guardian/SKILL.md) targets
the RPC gateway's AI tools.
