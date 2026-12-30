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
if (
  web.parseAmount("1.5", 8) !== "150000000" ||
  web.parseAmount(".5", 8) !== "50000000" ||
  web.parseAmount("5.", 8) !== "500000000" ||
  web.formatAmount("-5", 8) !== "-0.00000005" ||
  web.formatAmount("-10000000", 8) !== "-0.1" ||
  web.formatAmount("-0", 8) !== "0" ||
  web.toDatoshi("0") !== "0" ||
  web.toDatoshi("104293") !== "104293" ||
  web.toDatoshi("0.0104293") !== "1042930" ||
  web.toDatoshi(0.0000001) !== "10" ||
  web.toDatoshi(0.00000001) !== "1" ||
  web.toDatoshi(0.00000015) !== "15" ||
  web.toDatoshi(42n) !== "42"
) {
  throw new Error("Valid amount failed");
}
/** @type {Array<[() => unknown, string]>} */
const invalidCases = [
  [() => web.formatAmount("100", -1), "formatAmount negative decimals"],
  [() => web.formatAmount("100", 1.5), "formatAmount fractional decimals"],
  [() => web.formatAmount("100", 256), "formatAmount huge decimals"],
  [() => web.formatAmount("", 8), "formatAmount empty"],
  [() => web.parseAmount("1", 1e9), "parseAmount huge decimals"],
  [() => web.parseAmount("1", NaN), "parseAmount NaN decimals"],
  [() => web.parseAmount(/** @type {any} */ (123), 8), "parseAmount non-string"],
  [() => web.toDatoshi(1e-9), "toDatoshi 1e-9"],
  [() => web.toDatoshi(-1), "toDatoshi -1"],
];
for (const [fn, args] of invalidCases) {
  let threw = false;
  try {
    fn();
  } catch {
    threw = true;
  }
  if (!threw) throw new Error(`Expected throw: ${args}`);
}
for (const bad of ["", "   ", "."]) {
  let threw = false;
  try {
    web.parseAmount(bad, 8);
  } catch {
    threw = true;
  }
  if (!threw) throw new Error(`parseAmount accepted ${JSON.stringify(bad)}`);
}
for (const bad of ["", "   ", "-1", "0x10", "1e3"]) {
  let threw = false;
  try {
    web.toDatoshi(bad);
  } catch {
    threw = true;
  }
  if (!threw) throw new Error(`toDatoshi accepted ${JSON.stringify(bad)}`);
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
