// @ts-check
// Run with Node, and type-check the same consumer with
// tsc --allowJs --checkJs --strict --noEmit --module NodeNext --target ES2022 neo-web/tests/exports.mjs
import * as web from "@neo-rs/web-light-client";

// The package's "types" and "import" entries must expose the same values.
/** @type {Record<keyof typeof web, string>} */
const expected = {
  NeoWebError: "function",
  loadNeoWeb: "function",
  NeoWeb: "function",
  NeoRpc: "function",
  NATIVE_TOKENS: "object",
  formatAmount: "function",
  parseAmount: "function",
  toDatoshi: "function",
  toBase64: "function",
  fromBase64: "function",
  toHex: "function",
  LightClient: "function",
};
if (Object.keys(web).length !== Object.keys(expected).length) throw new Error("Unexpected exports");
for (const [name, value] of Object.entries(web)) {
  if (typeof value !== expected[/** @type {keyof typeof web} */ (name)]) {
    throw new Error(`Unexpected export ${name}`);
  }
}

const gas = web.NATIVE_TOKENS.GAS;
const amount = "9007199254740993.00000001";
const units = web.parseAmount(amount, gas.decimals);
if (web.formatAmount(units, gas.decimals) !== amount || web.toDatoshi(amount) !== units) {
  throw new Error("Amount lost precision");
}
const bytes = new Uint8Array([0, 1, 254, 255]);
if (web.toHex(web.fromBase64(web.toBase64(bytes))) !== "0001feff") {
  throw new Error("Byte conversion failed");
}

// Exercise the same API as the page without a network connection or a wallet.
const rpc = new web.NeoRpc("about:blank");
const client = new web.LightClient(new web.NeoWeb({}), rpc, "testnet");
if (client.started || client.rpc !== rpc || client.network !== "testnet") {
  throw new Error("Unexpected initial state");
}
const methods = [
  rpc.call, rpc.blockCount, rpc.blockHash, rpc.header, rpc.stateRoot, rpc.proof,
  rpc.invokeScript, rpc.designatedByRole, rpc.networkFee, rpc.relay,
  client.start, client.tip, client.sync, client.balance, client.buildTransfer,
  client.signTransfer, client.estimateFees,
];
if (methods.some((method) => typeof method !== "function")) throw new Error("Missing client method");
client.close();
