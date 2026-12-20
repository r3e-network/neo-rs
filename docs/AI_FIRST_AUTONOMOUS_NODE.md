# Neo-RS AI-First Autonomous Node Architecture

Neo-RS ships a zero-trust, **AI-First** autonomous operations layer built for **Nous Research Hermes Agent** and MCP 2.0 integrations while strictly preserving **100% Neo N3 C# `v3.11.3` consensus parity**.

## Core Design Principles

1. **Consensus Purity**: The AI control plane operates exclusively in the local operational plane (telemetry, P2P peer reputation & temporary IP bans, heavy-RPC concurrency shielding, local unconfirmed mempool fee floors, and isolated `neo-probe` diagnostics). It never touches `NeoVM`, gas schedules, `MdbxStore`, `StateRoot`, or dBFT watermarks.
2. **4-Layer Anti-Evil & Anti-Key-Theft Constitution (`neo-ai-constitution-v1`)**:
   - **Layer 1 — Compile-Time Crate Isolation**: `neo-probe` has zero transitive dependencies on `neo-wallets` or `neo-keystore` (enforced by `layer_boundary_tests`). `neo-rpc-server` has zero dependency on `neo-probe` and binds via the JSON DTO trait `McpAiOpsBridge`.
   - **Layer 2 — Zero Secret Capabilities**: Neither `RuntimeHost`, `McpChainReader`, nor `McpAiOpsBridge` receives wallet handles, private keys, signing callbacks, or shell/file tools.
   - **Layer 3 — Value-Level Redaction & Taint Firewall**: `redact_secrets_in_text` scrubs PEM blocks, `Bearer`/`Basic` tokens, URI credentials, inline labeled secrets (`password`, `token`, `bearer`, `wif`, `nep2`, etc.), and Base58Check-verified Neo WIF (`K`/`L`, 52 chars) and NEP-2 (`6P`, 58 chars) strings before persistence or egress. Prompt-injection detection rejects tainted evidence records even if submitted with a valid capability token.
   - **Layer 4 — Immutable Ceilings & Reversible Leases**: `AiConstitution` hard-clamps lease TTLs, mempool fee floors (`10_000..=50_000` bps), heavy-RPC caps, concurrent peer bans, and protects loopback, private, seed, and trusted peer IPs as well as an anti-eclipse floor. Every defensive mutation is granted as a TTL-bounded `DefenseLease` with kill-switch and SLI-regression auto-rollback.

## Autonomous OODA Loop & Self-Iteration

- **Perception (`neo-probe::ai_agent::perception`)**: Samples 5 planes (`chain/consensus`, `p2p threat`, `rpc pressure`, `mempool/execution`, `resources`), computes a composite `NodeSliScore` (`0..=10_000` bps), and runs deterministic anomaly detectors.
- **Decision (`neo-probe::ai_agent::decision`)**: Evaluates internal detections and external Hermes `DefenseProposal` submissions against `OperationalPolicy`, deterministic evidence hashes, prompt-injection checks, and `AiConstitution` ceilings.
- **Defense (`neo-probe::ai_agent::defense`)**: Issues reversible TTL-bounded `DefenseLease`s mapped to inverse rollback actions (`QuarantinePeerIp <-> ReleasePeerIp`, `TightenRpcShield <-> RelaxRpcShield`, `RaiseMempoolFeeFloor <-> ResetMempoolFeeFloor`).
- **Episodic Memory (`neo-probe::ai_agent::learning`)**: Appends secret-redacted outcome records and SLI reward deltas to a SHA-256 hash-chained `.episodes` journal with BM25-style keyword recall and bounded threshold tuning (`AdaptivePolicyTuner`, always clamped by `clamp_constitutional()`).
- **Hermes Skill Distillation (`neo-probe::ai_agent::skills`)**: Distills empirically proven, zero-rollback playbooks (`trials >= 2`, `ewma_reward_bps > 0`, `auto_rollbacks == 0`) into path-jailed, `agentskills.io`-compliant `<skills_dir>/<slug>/SKILL.md` files and `<skills_dir>/MEMORY.md`.

## Feature Bundle & Configuration

Build the complete AI-first autonomous node with:

```bash
cargo build --release -p neo-node --features ai-first
```

`ai-first` enables `mdbx`, `ai-diagnostics`, `mcp`, and `admin`. All active defense knobs default to safe `false`/`observe_only = true`:

```toml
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

## MCP 2.0 Gateway for Hermes Agent

- **Resources**:
  - `neo://node/constitution`
  - `neo://node/perception/live`
  - `neo://node/defenses/active`
  - `neo://node/memory/episodic`
  - `neo://node/skills/catalog`
- **Prompts**:
  - `neo_autonomous_guardian`
  - `neo_incident_postmortem`
  - `neo_tx_safety_auditor`
- **AI Ops Tools**:
  - Read-only: `neo_ai_get_constitution`, `neo_ai_perceive_node`, `neo_ai_query_episodic_memory`, `neo_ai_list_learned_skills`, `neo_ai_read_learned_skill`
  - Capability-gated: `neo_ai_propose_defense` (requires matching `X-Neo-Agent-Capability` header verified in constant time against the SHA-256 digest of `NEO_AGENT_CAPABILITY_TOKEN`; unauthorized requests return `-32001`).

`neo-node mcp` (stdio transport) always passes `defender_authorized = false` and remains strictly read-only.

## Bundled Hermes Skill

Copy or point Hermes Agent at [SKILL.md](hermes-skill/neo-autonomous-guardian/SKILL.md) to operate Neo-RS safely via MCP 2.0.
