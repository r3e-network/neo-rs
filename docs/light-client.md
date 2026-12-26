# Light client in the browser

`neo-web` runs a Neo N3 light client inside a web page as WebAssembly. The page
`neo-web/web/index.html` connects, creates or imports an account, verifies block
headers, proves balances and builds and signs a transfer: nothing is installed,
no chain data is downloaded, and no key leaves the tab. The core is the
`neo-light-client` crate, which needs no storage, sockets or threads.

## Why the full node is not compiled to WebAssembly

`cargo check -p neo-node --target wasm32-unknown-unknown` does not get past
the dependency graph. The node is built on:

- sockets and timers (`mio`, `socket2` through tokio) for P2P and RPC,
- MDBX, a C library with memory-mapped files and OS-level locking,
- threads (`std::thread` pools, `rayon`) and the `libmimalloc-sys` allocator,
- the filesystem (`tracing-appender`, config and wallet files),
- the platform certificate store (`rustls-native-certs`) and network
  interfaces (`if-addrs`).

None of that exists in a browser tab, and the node's sync, storage and
consensus paths assume all of it. The split is the usual one instead: the full
node stores the chain and serves proofs, the browser verifies them.

## What the page does

| Section | What happens | What is verified in the tab |
| --- | --- | --- |
| Account | A key is created or imported; address and script hash are derived | Nothing to verify: the key never leaves the tab |
| Block headers | Headers are fetched from the peer from an anchor onwards | Every header is linked to the one before and signed by a quorum of the block validators (`next_consensus` of the previous header) |
| Balance | The peer serves a state root and a storage proof | The state root is signed by a quorum of the state validators, and the proof resolves under that root to the account's balance entry |
| Transfer | A NEP-17 transfer is built and signed; only "Send" hands it to the peer | The signature is produced in the tab from the signed bytes of the transaction |

## Build and open

Once per machine:

```bash
rustup target add wasm32-unknown-unknown
```

The crypto crates contain C code, so a C compiler is needed. On Windows set
`CC=clang`, `CXX=clang++` and `AR=llvm-ar` (LLVM's, next to `clang`).

```bash
# The Makefile way
make build-web      # target/web: neo_web.wasm, neo-web.js, index.html
make serve-web      # http://127.0.0.1:8765

# The same without make
cargo build -p neo-web --release --target wasm32-unknown-unknown
mkdir -p target/web
cp target/wasm32-unknown-unknown/release/neo_web.wasm neo-web/web/neo-web.js neo-web/web/index.html target/web/
python -m http.server 8765 --bind 127.0.0.1 --directory target/web
```

Open `http://127.0.0.1:8765`. The folder can be hosted by any static server;
opening `index.html` from the file system does not work, because the page
imports `neo-web.js` as a module and fetches the module over HTTP.

## The RPC peer

The page talks to one JSON-RPC peer, `http://seed1.neo.org:10332` by default,
and uses:

| Method | For |
| --- | --- |
| `getblockcount`, `getblockhash`, `getblockheader` | the anchor and the headers |
| `invokefunction` (`getDesignatedByRole`) | the state validators of the anchor block |
| `getstateroot`, `getproof` | state roots and storage proofs |
| `invokescript`, `calculatenetworkfee` | the fees of a transfer |
| `sendrawtransaction` | sending a signed transfer |

The peer has to answer cross-origin requests (`Access-Control-Allow-Origin`),
which the public seed nodes do. For a neo-rs node that is `[rpc] cors_enabled = true`,
with `allow_origins` set to the origin of the page, and the state service has
to run (`[state_service]`, see `neo_mainnet_node.toml`) because `getstateroot`
and `getproof` read the trie it keeps.

The state root the page verifies is signed by the state validators, so the peer
has to serve signed roots. A validator node does (`[state_service] auto_verify = true`
with its validator wallet and the signer service). A node that is not a state
validator only computes roots of its own, without a witness; it serves them, and
the page refuses them because no quorum signed them. Such a node is still a
complete peer for the headers, and `getproof` / `verifyproof` / `getstate` work
against its roots for anyone who trusts the node.

## What is trusted

- **The anchor header** the chain starts at, and the **state validators** of
  that block, both read from the peer. Neither can be derived: a header does
  not say whether it is on the main chain, and the designated validators are
  governance state. Starting 20 blocks back means trusting the peer for those
  20 blocks; starting at genesis trusts it for nothing but verifies every
  header since.
- **The fees** come from the peer's VM. A peer that under-reports them makes
  the transaction fail on-chain (the fee is too low), one that over-reports
  makes it pay more; nothing is signed without the amount being on the page.
- **Availability.** A peer can withhold headers or proofs, or serve stale
  ones; the page then shows an older block, or nothing.

Everything else is checked: a header with one byte changed, a state root
signed by the wrong keys or by too few of them, and a proof that does not
resolve are all refused.

## Limits

- State roots are signed by the validators some blocks behind the tip, so a
  balance is proven at the newest signed root, not at the tip.
- Transfers are NEP-17 `transfer` calls by a single-signer account with a
  standard signature. Multi-signature accounts, contract invocation and
  transaction history are not part of the page.
- The light client does not see transactions or blocks, only headers: it
  cannot tell whether a sent transaction was included, only ask for the
  balance afterwards.

## Embedding

`neo-web.js` is the whole API; `loadNeoWeb` takes the URL of the module.

```js
import { LightClient, NeoRpc, loadNeoWeb, NATIVE_TOKENS, formatAmount } from "./neo-web.js";

const neoWeb = await loadNeoWeb();
const client = new LightClient(neoWeb, new NeoRpc("http://seed1.neo.org:10332"), "mainnet");
await client.start();                       // anchor at the peer's tip; start(height) to anchor lower
await client.sync();                        // verify every header since
const { balance } = await client.balance("N...", NATIVE_TOKENS.GAS);
console.log(formatAmount(balance, 8));

const built = await client.buildTransfer({ asset: NATIVE_TOKENS.GAS.scriptHash, sender, recipient,
  amount: "100000000", systemFee, networkFee, validUntilBlock });
const signed = client.signTransfer(built.transaction, wif);
await client.rpc.relay(signed.transaction);
client.close();
```

The module itself is `neo-web` (crate documentation): a JSON API behind three
C functions, with `neo_web_random` supplied by the page for entropy.
