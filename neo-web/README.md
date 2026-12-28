# neo-rs browser light client

This bundle runs in a browser. It includes the [page](web/index.html),
[JavaScript module](web/neo-web.js), [TypeScript declarations](web/neo-web.d.ts)
and WebAssembly module in `web/`. It connects to an existing Neo N3 RPC peer.
The node's administration console and block explorer are separate applications.

Release archives include the compiled module. From a source checkout,
run `make build-web` and `make serve-web` from the repository root instead.
The build requires the Rust target `wasm32-unknown-unknown`. If you host
the module on another path, pass its URL to `loadNeoWeb(url)`. The default
URL is relative to the page.

## Open the page

From the extracted directory containing this README, run a local HTTP server
with Python 3. On Windows you can use `py -3` in place of `python3`.

```sh
python3 -m http.server 8765 --bind 127.0.0.1 --directory web
```

Open `http://127.0.0.1:8765/`. Keep the server running while using the page
and stop it with Ctrl+C. Opening the HTML file directly prevents the browser
from fetching the modules.

## Check a balance without a private key

1. Select the **Network**, enter an RPC peer for that network and click
   **Connect**. The page starts with a public MainNet endpoint. The peer
   must permit requests from the page's origin.
2. Under **Block headers**, set **Anchor** to the number of blocks to go
   back, at most the current height. Click **Start**. The client accepts the
   anchor and its StateValidator set from the peer, then verifies subsequent
   headers. Use **Sync** or **Follow new blocks** to update the tip.
3. Under **Balance**, enter a public address or script hash, select NEO or
   GAS and click **Check**. The peer must serve a signed state root and a
   storage proof. Missing proof means the balance is unknown. A verified
   balance can lag behind the newest header.

Use a test account on TestNet for a transfer exercise. The page displays a
newly created private key and keeps account data in the tab. Use only a
trusted copy of the application. Review the destination, amount and fees
before signing. **Send** submits the signed transaction to the peer. Check
inclusion and execution separately with a node or explorer.
