# Node logging and tracing

Use the [metrics reference](METRICS.md) for aggregate rates, counts and
readiness. Use logs to follow an individual sync phase or a sequence of
node events. For current progress on a host without Web or Agent access,
see [the local status viewer](fast-sync.md#observe-sync-progress).

## Choose a filter

Apply these options to the intended node at startup. Keep its usual
network, profile and storage arguments. To get JSON logs, append
`--logging-format json`. The [logging setup](../neo-node/src/ops/logging.rs)
uses a valid `RUST_LOG` filter in preference to the configured level.
Without a valid filter it uses the logging level, which defaults to
`info`. An inactive logging configuration does not install the subscriber.

For example, in a shell that will start the node, set
`RUST_LOG=warn,neo::sync=info` to include [sync progress events](../neo-node/src/sync/progress/display.rs).
Use `export RUST_LOG=warn,neo::sync=info` in Bash or
`$env:RUST_LOG = 'warn,neo::sync=info'` in PowerShell. Service processes
use their own environment and log destinations.

## Locate a span in the source

| Activity | Examples | Implementation |
| --- | --- | --- |
| Block handling | `blockchain_process_block` | [Block processing](../neo-system/src/blockchain/block_processing.rs) |
| Transaction handling | `blockchain_new_tx`, `blockchain_preverified_tx` | [Transaction handling](../neo-system/src/blockchain/transaction.rs) |
| Contract RPC | `rpc_invoke_function`, `rpc_invoke_script` | [Invocation](../neo-rpc-server/src/smart_contract/invocation.rs) |
| Ledger RPC | `rpc_get_block`, `rpc_get_raw_transaction` | [Blockchain methods](../neo-rpc-server/src/rpc_server_blockchain/mod.rs) |
| dBFT | `consensus_prepare_request`, `consensus_commit`, `consensus_change_view` | [Consensus handlers](../neo-consensus/src/service/handlers/) |
| P2P | `p2p_send_message`, `p2p_receive_message` | [Connection](../neo-p2p/src/p2p/connection.rs) |

Span names describe operations. A log filter selects targets and levels.
Whether a span appears in the output depends on the subscriber and the
events emitted within it. JSON log formatting alone does not export a
distributed trace. The [early tracing design](archive/TRACING_INSTRUMENTATION.md)
includes experimental exporter examples and an older crate layout.
