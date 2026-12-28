// Exercise the actual public loader and browser entropy path before shipping.
// This process only reads the staged module. No RPC endpoint is used.
import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const directory = process.argv[2];
if (!directory) throw new Error("Usage: node scripts/test_web_bundle.mjs PATH_TO_WEB");
const { loadNeoWeb, NeoWebError } = await import(pathToFileURL(resolve(directory, "neo-web.js")));
const bytes = await readFile(resolve(directory, "neo_web.wasm"));
const imports = WebAssembly.Module.imports(await WebAssembly.compile(bytes));
assert.deepEqual(imports, [{ module: "env", name: "neo_web_random", kind: "function" }]);

let reads = 0;
globalThis.fetch = async (url) => {
  assert.equal(url, "neo_web.wasm");
  reads++;
  return new Response(bytes, { headers: { "Content-Type": "application/wasm" } });
};
let entropyCalls = 0;
Object.defineProperty(globalThis, "crypto", {
  value: {
    getRandomValues(view) {
      entropyCalls++;
      return webcrypto.getRandomValues(view);
    },
  },
});

const client = await loadNeoWeb();
assert.equal(reads, 1);
const account = client.request("account_create", { network: "testnet" });
assert.ok(entropyCalls > 0, "account creation must use the host random source");
assert.ok(account.address && account.wif && account.scriptHash);
const imported = client.request("account_import", { network: "testnet", wif: account.wif });
assert.equal(imported.address, account.address);
assert.equal(imported.scriptHash, account.scriptHash);
const lookup = client.request("script_hash", { network: "testnet", account: account.address });
assert.equal(lookup.scriptHash, account.scriptHash);
const hashes = new Set();
for (const network of ["mainnet", "testnet"]) {
  const { chain, hash, index } = client.request("chain_open", { network });
  assert.equal(index, 0);
  assert.match(hash, /^0x[0-9a-f]{64}$/);
  hashes.add(hash);
  assert.deepEqual(client.request("chain_tip", { chain }), { hash, index });
  assert.equal(client.request("chain_close", { chain }).closed, chain);
}
assert.equal(hashes.size, 2, "MainNet and TestNet must open different genesis headers");
assert.throws(
  () => client.request("no_such_method"),
  (error) => error instanceof NeoWebError && error.code === "invalid_request",
);
console.log("Browser bundle passed offline load, randomness, account and header checks.");
