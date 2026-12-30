// Offline state and display checks. Cryptographic proof verification runs in Rust.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";
import { LightClient, NATIVE_TOKENS, NeoWeb, formatAmount } from "../web/neo-web.js";

const account = "0x" + "23".repeat(20);

function balanceClient(proof, expected, rootIndex = 12) {
  const verified = [];
  const client = new LightClient({
    request(method, payload) {
      if (method === "chain_tip") return { index: 12 };
      if (method === "script_hash") return { scriptHash: account };
      assert.equal(method, "balance");
      verified.push(payload.proof);
      if (expected instanceof Error) throw expected;
      return { balance: expected };
    },
  }, {
    async stateRoot() { return { index: rootIndex, witnesses: [{}], roothash: "root" }; },
    async proof() {
      if (proof instanceof Error) throw proof;
      return proof;
    },
  });
  return { query: () => client.balance(account, NATIVE_TOKENS.NEO), verified };
}

test("no proof or missing contract cannot report a proven zero", async () => {
  for (const proof of [null, undefined, "", " ", new Error("Unknown storage item"), new Error("Unknown contract")]) {
    const { query, verified } = balanceClient(proof, "0");
    await assert.rejects(query, /proof|unknown/i);
    assert.deepEqual(verified, []);
  }
});

test("verified zero and nonzero results reach the caller only after module acceptance", async () => {
  for (const balance of ["0", "7"]) {
    const { query, verified } = balanceClient("AQ==", balance);
    assert.deepEqual(await query(), { balance, index: 12 });
    assert.deepEqual(verified, ["AQ=="]);
  }
  const failure = new Error("invalid proof");
  const { query, verified } = balanceClient("Ag==", failure);
  await assert.rejects(query, failure);
  assert.deepEqual(verified, ["Ag=="]);
});

test("reject a state root for a different height", async () => {
  for (const index of [11, 13]) {
    const { query, verified } = balanceClient("AQ==", "7", index);
    await assert.rejects(query, /height/);
    assert.deepEqual(verified, []);
  }
});

// Run the page's actual event handlers with controlled RPC delays.
function openPage() {
  const html = readFileSync(new URL("../web/index.html", import.meta.url), "utf8");
  const script = html.split('from "./neo-web.js";')[1].split("</script>")[0];
  const elements = Object.fromEntries(
    [...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => [id, {
      value: "", textContent: "", classList: { toggle() {} },
      addEventListener(action, handler) { this[action] = handler; },
    }]),
  );
  const lookups = [];
  class Client {
    rpc = { async blockCount() { return 16; } };
    close() {}
    balance() { return new Promise((resolve, reject) => lookups.push({ resolve, reject })); }
  }
  runInNewContext(script, {
    document: { getElementById: (id) => elements[id] },
    loadNeoWeb: async () => ({}), clearInterval,
    NeoRpc: class {}, LightClient: Client, NATIVE_TOKENS, formatAmount,
  });
  elements["balance-account"].value = account;
  elements["balance-token"].value = "NEO";
  const fire = (id, event = "click") => elements[id][event]({ preventDefault() {} });
  return { fire, lookups, elements };
}

test("a previous proof cannot be displayed for a failed or changed query", async () => {
  const { fire, lookups, elements } = openPage();
  await fire("connect", "submit");
  const first = fire("check");
  lookups[0].resolve({ balance: "7", index: 12 });
  await first;
  assert.equal(elements.balance.textContent, "7 NEO");
  const second = fire("check");
  lookups[1].reject(new Error("no proof"));
  await second;
  assert.equal(elements.balance.textContent, "–");
  assert.equal(elements.status.textContent, "no proof");

  const late = fire("check");
  elements["balance-account"].value = "other";
  await fire("balance-account", "input");
  lookups[2].resolve({ balance: "9", index: 10 });
  await late;
  assert.equal(elements.balance.textContent, "–");
  assert.doesNotMatch(elements.status.textContent, /proven/);

  const pending = fire("check");
  const latest = fire("check");
  lookups[4].resolve({ balance: "11", index: 14 });
  await latest;
  lookups[3].reject(new Error("stale"));
  await pending;
  assert.equal(elements.balance.textContent, "11 NEO");
  assert.match(elements.status.textContent, /block 14/);
  await fire("connect", "submit");
  assert.equal(elements.balance.textContent, "–");
});

test("null WASM allocation or call pointer throws before touching memory", () => {
  const nullAlloc = new NeoWeb({
    memory: { buffer: new ArrayBuffer(16) },
    neo_web_alloc: () => 0,
    neo_web_call: () => { throw new Error("must not call"); },
    neo_web_free: () => { throw new Error("must not free"); },
  });
  assert.throws(() => nullAlloc.call({ method: "chain_tip" }), (err) => err.code === "ALLOC_FAILED");

  const freed = [];
  const nullCall = new NeoWeb({
    memory: { buffer: new ArrayBuffer(64) },
    neo_web_alloc: () => 4,
    neo_web_call: () => 0,
    neo_web_free: (ptr, len) => freed.push([ptr, len]),
  });
  assert.throws(() => nullCall.call({ method: "chain_tip" }), (err) => err.code === "CALL_FAILED");
  assert.equal(freed.length, 1);
  assert.equal(freed[0][0], 4);
});

test("v1 anchor without verification script resolves committeeValidators with fallback", async () => {
  const v1Header = new Uint8Array(112);
  v1Header[0] = 1; // version = 1
  v1Header[109] = 1; // witness count = 1
  v1Header[110] = 0; // empty invocation script
  v1Header[111] = 0; // empty verification script

  const seen = [];
  const client = new LightClient({
    request(method, payload) {
      seen.push({ method, payload });
      return { chain: 1, index: 5, hash: "0xabc" };
    },
  }, {
    async blockCount() { return 6; },
    async header() { return v1Header; },
    async designatedByRole() { return []; },
    async nextBlockValidators() { return ["02" + "11".repeat(32)]; },
    async blockHash() { return "0xabc"; },
  });
  await client.start(5);
  assert.deepEqual(seen[0].payload.committeeValidators, ["02" + "11".repeat(32)]);

  const fallbackCalls = [];
  const fallbackClient = new LightClient({
    request(_method, payload) {
      fallbackCalls.push(payload);
      if (payload.committeeValidators) {
        const err = new Error("committee mismatch");
        err.code = "chain";
        throw err;
      }
      return { chain: 2, index: 5, hash: "0xdef" };
    },
  }, {
    async blockCount() { return 6; },
    async header() { return v1Header; },
    async designatedByRole() { return []; },
    async nextBlockValidators() { return ["02" + "22".repeat(32)]; },
    async blockHash() { return "0xdef"; },
  });
  await fallbackClient.start(5);
  assert.equal(fallbackCalls.length, 2);
  assert.equal(fallbackCalls[1].committeeValidators, undefined);
});

test("NeoWeb.call frees response buffer even when JSON.parse throws", () => {
  const buf = new ArrayBuffer(64);
  const view = new DataView(buf);
  const bad = new TextEncoder().encode("{bad");
  view.setUint32(32, bad.length, true);
  new Uint8Array(buf, 36, bad.length).set(bad);
  const freed = [];
  const web = new NeoWeb({
    memory: { buffer: buf },
    neo_web_alloc: () => 4,
    neo_web_call: () => 32,
    neo_web_free: (ptr, len) => freed.push([ptr, len]),
  });
  assert.throws(() => web.call({ method: "chain_tip" }), SyntaxError);
  assert.deepEqual(freed, [[4, 22], [32, 4 + bad.length]]);
});

test("LightClient.start closes old handle on restart and preserves it on blockHash error", async () => {
  const closed = [];
  const openParams = [];
  const queriedHeights = [];
  let nextId = 1;
  let failHash = false;
  let throwOnClose = false;
  const client = new LightClient({
    request(method, payload) {
      if (method === "chain_close") {
        closed.push(payload.chain);
        if (throwOnClose) throw new Error("close boom");
        return {};
      }
      openParams.push(payload);
      return { chain: nextId++, index: 5, hash: "0xabc" };
    },
  }, {
    async blockCount() { return 6; },
    async header(h) { queriedHeights.push(h); return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() {
      if (failHash) throw new Error("rpc down");
      return "0xabc";
    },
  });
  await client.start(-10);
  assert.equal(queriedHeights[0], 0);
  assert.equal("stateValidators" in openParams[0], false);
  await client.start(5);
  assert.deepEqual(closed, [1]);
  failHash = true;
  await assert.rejects(() => client.start(5), /rpc down/);
  assert.deepEqual(closed, [1, 3]);
  assert.equal(client.started, true);
  throwOnClose = true;
  assert.throws(() => client.close(), /close boom/);
  assert.equal(client.started, false);
});

test("LightClient.start overlapping calls cannot clobber newer chain", async () => {
  const closed = [];
  let nextId = 1;
  let rejectFirst;
  let resolveEntered;
  const firstInBlockHash = new Promise((resolve) => { resolveEntered = resolve; });
  let calls = 0;
  const client = new LightClient({
    request(method, payload) {
      if (method === "chain_close") {
        closed.push(payload.chain);
        return {};
      }
      return { chain: nextId++, index: 5, hash: "0xabc" };
    },
  }, {
    async blockCount() { return 6; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    blockHash() {
      calls++;
      if (calls === 1) {
        resolveEntered();
        return new Promise((_, reject) => { rejectFirst = reject; });
      }
      return Promise.resolve("0xabc");
    },
  });
  const p1 = client.start(5);
  await firstInBlockHash;
  const p2 = client.start(5);
  await p2;
  rejectFirst(new Error("stale failure"));
  await assert.rejects(() => p1, /stale failure/);
  assert.equal(client.started, true);
  assert.deepEqual(closed, [1]);
});

test("LightClient.close cancels in-flight start and restart close error frees new handle", async () => {
  const closed = [];
  let nextId = 1;
  let resolveEntered;
  let resolveHash;
  const entered = new Promise((r) => { resolveEntered = r; });
  let throwClose = false;
  const client = new LightClient({
    request(method, payload) {
      if (method === "chain_close") {
        closed.push(payload.chain);
        if (throwClose && payload.chain === 2) throw new Error("close old boom");
        return {};
      }
      return { chain: nextId++, index: 5, hash: "0xabc" };
    },
  }, {
    async blockCount() { return 6; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    blockHash() {
      if (!resolveHash) {
        resolveEntered();
        return new Promise((r) => { resolveHash = r; });
      }
      return Promise.resolve("0xabc");
    },
  });
  const pending = client.start(5);
  await entered;
  client.close();
  resolveHash("0xabc");
  await assert.rejects(() => pending, /superseded/);
  assert.equal(client.started, false);
  assert.deepEqual(closed, [1]);

  // Restart where closing handle 2 throws must still close newly opened handle 3.
  await client.start(5);
  throwClose = true;
  await assert.rejects(() => client.start(5), /close old boom/);
  assert.equal(client.started, false);
  assert.deepEqual(closed, [1, 2, 3]);
});

test("LightClient.sync attaches rejection handlers to queued header fetches", async () => {
  let rejectedHandlers = 0;
  const client = new LightClient({
    request(method) {
      if (method === "chain_tip") return { index: 0 };
      throw new Error("bad header");
    },
  }, {
    async blockCount() { return 5; },
    header(index) {
      if (index === 1) return Promise.resolve(new Uint8Array(10));
      const p = Promise.reject(new Error(`late-${index}`));
      const origCatch = p.catch.bind(p);
      p.catch = (...args) => {
        rejectedHandlers++;
        return origCatch(...args);
      };
      return p;
    },
  });
  await assert.rejects(() => client.sync(), /bad header/);
  assert.ok(rejectedHandlers >= 1);
});

test("LightClient.sync handles early queued header rejections without unhandledRejection", async () => {
  const unhandled = [];
  const onUnhandled = (err) => unhandled.push(err);
  process.on("unhandledRejection", onUnhandled);
  try {
    const client = new LightClient({
      request(method) {
        if (method === "chain_tip") return { index: 0 };
        return { index: 1, hash: "0x1" };
      },
    }, {
      async blockCount() { return 5; },
      header(index) {
        if (index === 1) {
          return new Promise((r) => setTimeout(() => r(new Uint8Array(10)), 50));
        }
        return new Promise((_, rej) => setTimeout(() => rej(new Error(`early-${index}`)), 5));
      },
    });
    await assert.rejects(() => client.sync(), /early-2/);
    await new Promise((r) => setTimeout(r, 20));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off("unhandledRejection", onUnhandled);
  }
});

test("LightClient.sync aborts if superseded by close and start reusing slot 0", async () => {
  let resolveHeader;
  let entered;
  const headerEntered = new Promise((r) => { entered = r; });
  const calls = [];
  const oldProgress = [];
  let nextHandle = 0;
  const client = new LightClient({
    request(method, params) {
      if (method === "chain_open") return { chain: nextHandle++, index: 0, hash: "0x0" };
      if (method === "chain_close") { nextHandle = 0; return {}; }
      if (method === "chain_tip") return { index: 0, hash: "0x0" };
      if (method === "chain_add_header") {
        calls.push(params.chain);
        return { index: 1, hash: "0x1" };
      }
      return {};
    },
  }, {
    async blockCount() { return 2; },
    async designatedByRole() { return []; },
    async blockHash() { return "0x0"; },
    header(index) {
      if (index === 0) return Promise.resolve(new Uint8Array(10));
      entered();
      return new Promise((r) => { resolveHeader = r; });
    },
  });
  await client.start(0);
  const s1 = client.sync((tip) => oldProgress.push(tip));
  await headerEntered;
  client.close();
  await client.start(0);
  resolveHeader(new Uint8Array(10));
  await assert.rejects(() => s1, /superseded/);
  assert.deepEqual(calls, []);
  assert.deepEqual(oldProgress, []);
});

test("page resets stale transfer on reconnect and signs with account.key", async () => {
  const html = readFileSync(new URL("../web/index.html", import.meta.url), "utf8");
  const script = html.split('from "./neo-web.js";')[1].split("</script>")[0];
  const elements = Object.fromEntries(
    [...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => [id, {
      value: "", textContent: "", disabled: false, classList: { toggle() {} },
      addEventListener(action, handler) { this[action] = handler; },
    }]),
  );
  const signedWith = [];
  class Client {
    started = true;
    rpc = { async blockCount() { return 16; }, async relay() { return "0xtx"; } };
    close() {}
    async tip() { return { index: 15 }; }
    async buildTransfer() { return { transaction: "unsigned", hash: "0xhash" }; }
    async signTransfer(_tx, key) { signedWith.push(key); return { transaction: "signed", hash: "0xhash" }; }
  }
  runInNewContext(script, {
    document: { getElementById: (id) => elements[id] },
    loadNeoWeb: async () => ({ request: () => ({ address: "N1", scriptHash: account }) }),
    clearInterval,
    NeoRpc: class {}, LightClient: Client, NATIVE_TOKENS, formatAmount,
    parseAmount: (v) => v || "0",
  });
  const fire = (id, event = "click") => elements[id][event]({ preventDefault() {} });
  elements.token.value = "NEO";
  elements.amount.value = "1";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("connect", "submit");
  await fire("import");
  await fire("build");
  assert.equal(elements.sign.disabled, false);
  elements.key.value = "";
  await fire("sign");
  assert.deepEqual(signedWith, ["0x" + "11".repeat(32)]);
  assert.equal(elements.send.disabled, false);
  await fire("connect", "submit");
  assert.equal(elements.transaction.textContent, "");
  assert.equal(elements.sign.disabled, true);
  assert.equal(elements.send.disabled, true);
});

function loadPage(Client, extra = {}) {
  const html = readFileSync(new URL("../web/index.html", import.meta.url), "utf8");
  const script = html.split('from "./neo-web.js";')[1].split("</script>")[0];
  const elements = Object.fromEntries(
    [...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => [id, {
      value: "", textContent: "", placeholder: "", disabled: false, checked: false,
      classList: { toggle() {} },
      listeners: {},
      addEventListener(action, handler) { this.listeners[action] = handler; this[action] = handler; },
    }]),
  );
  runInNewContext(script, {
    document: { getElementById: (id) => elements[id] },
    loadNeoWeb: async () => ({ request: () => ({ address: "N1", scriptHash: account }) }),
    clearInterval, setInterval: () => 1,
    NeoRpc: class { constructor(url) { this.url = url; } },
    LightClient: Client, NATIVE_TOKENS, formatAmount,
    parseAmount: (v) => v || "0",
    ...extra,
  });
  const fire = (id, event = "click") => elements[id][event]({ preventDefault() {} });
  return { elements, fire };
}

test("editing transfer inputs clears stale build and sign state", async () => {
  class Client {
    started = true;
    rpc = { async blockCount() { return 16; } };
    close() {}
    async tip() { return { index: 15 }; }
    async buildTransfer() { return { transaction: "unsigned", hash: "0xold" }; }
    async signTransfer() { return { transaction: "signed", hash: "0xold" }; }
  }
  const { elements, fire } = loadPage(Client);
  elements.token.value = "GAS";
  elements.amount.value = "10";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("connect", "submit");
  await fire("import");
  await fire("build");
  await fire("sign");
  assert.equal(elements.sign.disabled, false);
  assert.equal(elements.send.disabled, false);
  assert.equal(elements.transaction.textContent, "0xold");

  elements.recipient.value = "Nother";
  elements.recipient.input();
  assert.equal(elements.sign.disabled, true);
  assert.equal(elements.send.disabled, true);
  assert.equal(elements.transaction.textContent, "");
});

test("overlapping connect and start drop stale clients without leaking", async () => {
  const gates = [];
  const closed = [];
  const started = [];
  class Client {
    started = false;
    constructor(_w, rpc) {
      this.url = rpc.url;
      this.rpc = {
        blockCount: () => new Promise((resolve) => gates.push({ url: rpc.url, resolve })),
      };
    }
    close() { this.started = false; closed.push(this.url); }
    async start(height) {
      this.started = true;
      started.push({ url: this.url, height });
      return { anchor: { index: height, hash: "0x" + this.url } };
    }
    async sync() { return { index: 10, hash: "0x" + this.url }; }
    async tip() { return { index: 10 }; }
  }
  const { elements, fire } = loadPage(Client);
  elements.rpc.value = "slow";
  const c1 = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  elements.rpc.value = "fast";
  const c2 = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  gates[1].resolve(11);
  await c2;
  gates[0].resolve(99);
  await c1;
  assert.ok(closed.includes("slow"));
  assert.equal(elements.status.textContent, "Connected: the peer is at block 10.");

  // Start on "fast", switch to "next" while blockCount is in flight.
  const s1 = fire("start");
  elements.rpc.value = "next";
  const c3 = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  gates[3].resolve(21);
  await c3;
  gates[2].resolve(11);
  await s1;
  assert.equal(started.length, 0);
  assert.equal(elements.status.textContent, "Connected: the peer is at block 20.");
});

test("LightClient.sync deduplicates concurrent calls", async () => {
  let heightCalls = 0;
  let addCalls = 0;
  let tipIndex = 1;
  let releaseHeader;
  const headerGate = new Promise((resolve) => { releaseHeader = resolve; });
  const client = new LightClient(
    {
      request(method) {
        if (method === "chain_tip") return { index: tipIndex, hash: "0x" + tipIndex };
        if (method === "chain_add_header") {
          addCalls++;
          tipIndex++;
          return { index: tipIndex, hash: "0x" + tipIndex };
        }
        return {};
      },
    },
    {
      async blockCount() { heightCalls++; return 3; },
      async header() { await headerGate; return new Uint8Array([1]); },
    },
  );
  const p1 = client.sync();
  const p2 = client.sync();
  releaseHeader();
  const [r1, r2] = await Promise.all([p1, p2]);
  assert.equal(heightCalls, 1);
  assert.equal(addCalls, 1);
  assert.equal(r1.index, 2);
  assert.equal(r2.index, 2);
});

test("estimate staleness and send double-click guards", async () => {
  let releaseEstimate;
  let releaseRelay;
  let relayCalls = 0;
  class Client {
    started = true;
    rpc = {
      async blockCount() { return 16; },
      relay() {
        relayCalls++;
        return new Promise((resolve) => { releaseRelay = resolve; });
      },
    };
    close() {}
    async tip() { return { index: 15 }; }
    estimateFees() { return new Promise((resolve) => { releaseEstimate = resolve; }); }
    async buildTransfer() { return { transaction: "u", hash: "0xh" }; }
    async signTransfer() { return { transaction: "s", hash: "0xh" }; }
  }
  const { elements, fire } = loadPage(Client);
  elements.token.value = "GAS";
  elements.amount.value = "5";
  elements["system-fee"].value = "0";
  elements["network-fee"].value = "0";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("connect", "submit");
  await fire("import");

  const est = fire("estimate");
  await new Promise((r) => setImmediate(r));
  elements.amount.value = "6";
  elements.amount.input();
  releaseEstimate({ systemFee: "999", networkFee: "888" });
  await est;
  assert.equal(elements["system-fee"].value, "0");
  assert.equal(elements["network-fee"].value, "0");

  await fire("build");
  await fire("sign");
  const send1 = fire("send");
  assert.equal(elements.send.disabled, true);
  await fire("send");
  assert.equal(relayCalls, 1);
  releaseRelay("0xtxhash");
  await send1;
  assert.equal(elements.transaction.textContent, "0xtxhash");
});

test("failed start during sync does not wedge sync button or show stale errors", async () => {
  let releaseSync;
  let rejectStart;
  let failStart = false;
  class Client {
    started = true;
    rpc = {
      blockCount: () =>
        failStart
          ? new Promise((_res, rej) => { rejectStart = rej; })
          : Promise.resolve(16),
    };
    close() { this.started = false; }
    async start(height) {
      this.started = true;
      return { anchor: { index: height, hash: "0xa" } };
    }
    sync() {
      return new Promise((resolve) => { releaseSync = resolve; });
    }
    async tip() { return { index: 15, hash: "0xf" }; }
  }
  const { elements, fire } = loadPage(Client);
  await fire("connect", "submit");
  const s1 = fire("start");
  await new Promise((r) => setImmediate(r));
  assert.equal(elements.sync.disabled, true);

  failStart = true;
  const s2 = fire("start");
  rejectStart(new Error("boom"));
  await s2;
  releaseSync({ index: 15, hash: "0xf" });
  await s1;
  assert.equal(elements.sync.disabled, false);
  assert.equal(elements.status.textContent, "boom");
});

test("superseded connect and estimate rejections do not overwrite status", async () => {
  let rejectSlowConnect;
  let rejectEstimate;
  class Client {
    started = true;
    constructor(_w, rpc) {
      this.url = rpc.url;
      this.rpc = {
        blockCount: () =>
          rpc.url === "slow"
            ? new Promise((_res, rej) => { rejectSlowConnect = rej; })
            : Promise.resolve(11),
      };
    }
    close() {}
    async tip() { return { index: 10 }; }
    estimateFees() {
      return new Promise((_res, rej) => { rejectEstimate = rej; });
    }
  }
  const { elements, fire } = loadPage(Client);
  elements.rpc.value = "slow";
  const c1 = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  elements.rpc.value = "fast";
  await fire("connect", "submit");
  rejectSlowConnect(new Error("stale connect error"));
  await c1;
  assert.equal(elements.status.textContent, "Connected: the peer is at block 10.");

  elements.token.value = "GAS";
  elements.amount.value = "5";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("import");
  const est = fire("estimate");
  await new Promise((r) => setImmediate(r));
  elements.amount.value = "6";
  elements.amount.input();
  rejectEstimate(new Error("stale estimate error"));
  await est;
  assert.notEqual(elements.status.textContent, "stale estimate error");
});

test("LightClient.sync fans out progress and failed start does not poison next sync", async () => {
  let tipIndex = 1;
  let releaseHeader;
  const headerGate = new Promise((resolve) => { releaseHeader = resolve; });
  const client = new LightClient(
    {
      request(method) {
        if (method === "chain_tip") return { index: tipIndex, hash: "0x" + tipIndex };
        if (method === "chain_add_header") {
          tipIndex++;
          return { index: tipIndex, hash: "0x" + tipIndex };
        }
        return {};
      },
    },
    {
      async blockCount() { return 3; },
      async header() { await headerGate; return new Uint8Array([1]); },
    },
  );
  const seen1 = [];
  const seen2 = [];
  const p1 = client.sync((tip) => seen1.push(tip.index));
  const p2 = client.sync((tip) => seen2.push(tip.index));
  releaseHeader();
  await Promise.all([p1, p2]);
  assert.deepEqual(seen1, [2]);
  assert.deepEqual(seen2, [2]);

  // Simulate start() bumping #startSeq then failing before completion.
  let releaseSync2;
  client.rpc.blockCount = () => new Promise((resolve) => { releaseSync2 = resolve; });
  const oldSync = client.sync();
  client.rpc.blockCount = async () => { throw new Error("start failed"); };
  await assert.rejects(() => client.start(0), /start failed/);
  client.rpc.blockCount = async () => 2;
  const freshTip = await client.sync();
  assert.equal(freshTip.index, 2);
  releaseSync2(3);
  await assert.rejects(() => oldSync, /superseded/);
});

test("LightClient.sync isolates duplicate and throwing listeners per run", async () => {
  let tipIndex = 1;
  let releaseHeader;
  const headerGate = new Promise((resolve) => { releaseHeader = resolve; });
  const client = new LightClient(
    {
      request(method) {
        if (method === "chain_tip") return { index: tipIndex, hash: "0x" + tipIndex };
        if (method === "chain_add_header") {
          tipIndex++;
          return { index: tipIndex, hash: "0x" + tipIndex };
        }
        return {};
      },
    },
    {
      async blockCount() { return 3; },
      async header() { await headerGate; return new Uint8Array([1]); },
    },
  );
  const calls = [];
  const shared = (tip) => calls.push(tip.index);
  const p1 = client.sync(shared);
  const p2 = client.sync(shared);
  const p3 = client.sync(() => { throw new Error("listener boom"); });
  releaseHeader();
  await Promise.all([p1, p2, p3]);
  assert.deepEqual(calls, [2, 2]);
});

test("page disables sign during send and resets stale sync state on superseded start", async () => {
  let rejectRelay;
  let startCalls = 0;
  let blockCountCalls = 0;
  let releaseFirstStart;
  class Client {
    started = true;
    rpc = {
      blockCount() {
        blockCountCalls++;
        if (blockCountCalls === 3) return Promise.reject(new Error("second blockCount failed"));
        return Promise.resolve(16);
      },
      relay() { return new Promise((_res, rej) => { rejectRelay = rej; }); },
    };
    close() {}
    start() {
      startCalls++;
      if (startCalls === 1) {
        return new Promise((resolve) => {
          releaseFirstStart = () => resolve({ anchor: { index: 1, hash: "0x1" } });
        });
      }
      return Promise.resolve({ anchor: { index: 2, hash: "0x2" } });
    }
    async sync() { return { index: 15, hash: "0x15" }; }
    async tip() { return { index: 15 }; }
    async buildTransfer() { return { transaction: "unsigned", hash: "0xtx" }; }
    async signTransfer() { return { transaction: "signed", hash: "0xtx" }; }
  }
  const { elements, fire } = loadPage(Client);
  elements.token.value = "GAS";
  elements.amount.value = "1";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("connect", "submit");
  await fire("import");
  await fire("build");
  await fire("sign");
  const sendPromise = fire("send");
  assert.equal(elements.sign.disabled, true);
  assert.equal(elements.send.disabled, true);
  rejectRelay(new Error("relay down"));
  await sendPromise;
  assert.equal(elements.sign.disabled, false);
  assert.equal(elements.send.disabled, false);

  elements.follow.checked = true;
  const s1 = fire("start");
  await new Promise((r) => setImmediate(r));
  await fire("start");
  elements.follow.checked = true;
  releaseFirstStart();
  await s1;
  assert.equal(elements.follow.checked, false);
  assert.equal(elements.transaction.textContent, "");
});

test("balance rejects when close or start interleaves with pending proof", async () => {
  let resolveProof;
  let chainSeq = 0;
  const usedChains = [];
  const client = new LightClient({
    request(method, payload) {
      if (method === "chain_open") return { chain: chainSeq++, index: 5, hash: "0xabc" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 5 };
      if (method === "script_hash") return { scriptHash: account };
      if (method === "balance") {
        usedChains.push(payload.chain);
        return { balance: "42" };
      }
      throw new Error(`unexpected ${method}`);
    },
  }, {
    async blockCount() { return 6; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xabc"; },
    async stateRoot() { return { index: 5, witnesses: [{}], roothash: "root" }; },
    proof() { return new Promise((resolve) => { resolveProof = resolve; }); },
  });
  await client.start(5);
  const pending = client.balance(account, NATIVE_TOKENS.NEO);
  await new Promise((r) => setImmediate(r));
  client.close();
  resolveProof("AQ==");
  await assert.rejects(pending, /superseded/);
  assert.deepEqual(usedChains, []);

  // Restart path: slot 0 reused must not verify old proof against new chain.
  const reused = new LightClient({
    request(method, payload) {
      if (method === "chain_open") return { chain: 0, index: 5, hash: "0xabc" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 5 };
      if (method === "script_hash") return { scriptHash: account };
      if (method === "balance") {
        usedChains.push(payload.chain);
        return { balance: "99" };
      }
      throw new Error(`unexpected ${method}`);
    },
  }, {
    async blockCount() { return 6; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xabc"; },
    async stateRoot() { return { index: 5, witnesses: [{}], roothash: "root" }; },
    proof() { return new Promise((resolve) => { resolveProof = resolve; }); },
  });
  await reused.start(5);
  const stale = reused.balance(account, NATIVE_TOKENS.NEO);
  await new Promise((r) => setImmediate(r));
  await reused.start(5);
  resolveProof("AQ==");
  await assert.rejects(stale, /superseded/);
  assert.deepEqual(usedChains, []);
});

test("balance stops stateRoot lookback when closed mid-request", async () => {
  let resolveRoot;
  const queriedRoots = [];
  const client = new LightClient({
    request(method) {
      if (method === "chain_open") return { chain: 1, index: 5, hash: "0xabc" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 5 };
      throw new Error(`unexpected ${method}`);
    },
  }, {
    async blockCount() { return 6; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xabc"; },
    stateRoot(h) {
      queriedRoots.push(h);
      return new Promise((resolve) => { resolveRoot = resolve; });
    },
  });
  await client.start(5);
  const pending = client.balance(account, NATIVE_TOKENS.NEO);
  await new Promise((r) => setImmediate(r));
  client.close();
  resolveRoot({ index: 5, witnesses: [], roothash: "root" });
  await assert.rejects(pending, /superseded/);
  assert.deepEqual(queriedRoots, [5]);
});

function startRacePage(failSecondStart) {
  const closed = [];
  let nextChain = 0;
  let blockCountCalls = 0;
  let blockHashCalls = 0;
  let lastHeaderIndex = 0;
  let releaseFirstHash;
  let releaseSecondOuterCount;
  let releaseSecondInnerCount;
  const rpc = {
    blockCount() {
      blockCountCalls++;
      if (blockCountCalls === 4) {
        return new Promise((resolve) => { releaseSecondOuterCount = resolve; });
      }
      if (blockCountCalls === 5) {
        return new Promise((resolve, reject) => {
          releaseSecondInnerCount = () =>
            failSecondStart ? reject(new Error("inner rpc boom")) : resolve(82);
        });
      }
      return Promise.resolve(blockCountCalls >= 6 ? 82 : 81);
    },
    async header(h) { lastHeaderIndex = h; return new Uint8Array(112); },
    async designatedByRole() { return []; },
    blockHash(h) {
      blockHashCalls++;
      if (blockHashCalls === 1) {
        return new Promise((resolve) => { releaseFirstHash = () => resolve(`0xhash_${h}`); });
      }
      return Promise.resolve(`0xhash_${h}`);
    },
  };
  const web = {
    request(method, payload) {
      if (method === "chain_open") return { chain: nextChain++, index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      if (method === "chain_close") { closed.push(payload.chain); return {}; }
      if (method === "chain_tip") return { index: 81, hash: "0xtip" };
      throw new Error(`unexpected ${method}`);
    },
  };
  const page = loadPage(LightClient, {
    loadNeoWeb: async () => web,
    NeoRpc: class { constructor() { return rpc; } },
  });
  return {
    ...page,
    closed,
    releaseFirstHash: () => releaseFirstHash(),
    releaseSecondOuterCount: (v) => releaseSecondOuterCount(v),
    releaseSecondInnerCount: () => releaseSecondInnerCount(),
  };
}

test("superseded start does not abort newer in-flight LightClient.start", async () => {
  const { elements, fire, closed, releaseFirstHash, releaseSecondOuterCount, releaseSecondInnerCount } =
    startRacePage(false);
  await fire("connect", "submit");
  const s1 = fire("start");
  await new Promise((r) => setImmediate(r));
  const s2 = fire("start");
  await new Promise((r) => setImmediate(r));
  releaseFirstHash();
  releaseSecondOuterCount(82);
  await new Promise((r) => setImmediate(r));
  releaseSecondInnerCount();
  await Promise.all([s1, s2]);
  assert.match(elements["anchor-info"].textContent, /block 81/);
  assert.equal(elements.sync.disabled, false);
  assert.ok(closed.includes(0));
});

test("failed newer start cleans up stale chain opened by superseded start", async () => {
  const { elements, fire, closed, releaseFirstHash, releaseSecondOuterCount, releaseSecondInnerCount } =
    startRacePage(true);
  await fire("connect", "submit");
  const s1 = fire("start");
  await new Promise((r) => setImmediate(r));
  const s2 = fire("start");
  await new Promise((r) => setImmediate(r));
  releaseFirstHash();
  releaseSecondOuterCount(82);
  await new Promise((r) => setImmediate(r));
  releaseSecondInnerCount();
  await Promise.all([s1, s2]);
  assert.equal(elements.status.textContent, "inner rpc boom");
  assert.equal(elements["anchor-info"].textContent, "none");
  assert.equal(elements.sync.disabled, true);
  assert.ok(closed.includes(0));
});

test("superseded check does not overwrite failed start error or flash superseded error", async () => {
  // Trace A: in-flight check superseded by failing LightClient.start.
  let nextChain = 0;
  let blockCountCalls = 0;
  let releaseProof;
  let rejectStart2;
  const rpcA = {
    blockCount() {
      blockCountCalls++;
      if (blockCountCalls === 6) {
        return new Promise((_res, rej) => { rejectStart2 = rej; });
      }
      return Promise.resolve(81);
    },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xhash_80"; },
    async stateRoot() { return { index: 80, witnesses: [{}], roothash: "root" }; },
    proof() { return new Promise((resolve) => { releaseProof = resolve; }); },
  };
  const webA = {
    request(method) {
      if (method === "chain_open") return { chain: nextChain++, index: 80, hash: "0xhash_80" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 80, hash: "0xhash_80" };
      if (method === "script_hash") return { scriptHash: account };
      if (method === "balance") return { balance: "42" };
      throw new Error(`unexpected ${method}`);
    },
  };
  const pageA = loadPage(LightClient, {
    loadNeoWeb: async () => webA,
    NeoRpc: class { constructor() { return rpcA; } },
  });
  pageA.elements["balance-account"].value = account;
  pageA.elements["balance-token"].value = "NEO";
  await pageA.fire("connect", "submit");
  await pageA.fire("start");
  const checkA = pageA.fire("check");
  await new Promise((r) => setImmediate(r));
  const start2 = pageA.fire("start");
  await new Promise((r) => setImmediate(r));
  rejectStart2(new Error("inner rpc boom"));
  await start2;
  releaseProof("AQ==");
  await checkA;
  assert.equal(pageA.elements.status.textContent, "inner rpc boom");
  assert.equal(pageA.elements.balance.textContent, "–");

  // Trace B: in-flight check resolves after outer blockCount() failure on start #2.
  let blockCountB = 0;
  let releaseProofB;
  const rpcB = {
    blockCount() {
      blockCountB++;
      if (blockCountB === 5) return Promise.reject(new Error("rpc down"));
      return Promise.resolve(81);
    },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xhash_80"; },
    async stateRoot() { return { index: 80, witnesses: [{}], roothash: "root" }; },
    proof() { return new Promise((resolve) => { releaseProofB = resolve; }); },
  };
  const webB = {
    request(method) {
      if (method === "chain_open") return { chain: nextChain++, index: 80, hash: "0xhash_80" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 80, hash: "0xhash_80" };
      if (method === "script_hash") return { scriptHash: account };
      if (method === "balance") return { balance: "99" };
      throw new Error(`unexpected ${method}`);
    },
  };
  const pageB = loadPage(LightClient, {
    loadNeoWeb: async () => webB,
    NeoRpc: class { constructor() { return rpcB; } },
  });
  pageB.elements["balance-account"].value = account;
  pageB.elements["balance-token"].value = "NEO";
  await pageB.fire("connect", "submit");
  await pageB.fire("start");
  const checkB = pageB.fire("check");
  await new Promise((r) => setImmediate(r));
  await pageB.fire("start");
  releaseProofB("AQ==");
  await checkB;
  assert.equal(pageB.elements.status.textContent, "rpc down");
  assert.equal(pageB.elements.balance.textContent, "–");
});

test("valid-until rejects malformed, hex, and zero values instead of falling back", async () => {
  const seen = [];
  class Client {
    started = true;
    rpc = { async blockCount() { return 16; } };
    close() {}
    async tip() { return { index: 500 }; }
    async buildTransfer(req) {
      seen.push(req.validUntilBlock);
      return { transaction: "u", hash: "0xh" };
    }
  }
  const { elements, fire } = loadPage(Client);
  elements.token.value = "GAS";
  elements.amount.value = "1";
  elements.key.value = "0x" + "11".repeat(32);
  await fire("connect", "submit");
  await fire("import");

  for (const bad of ["1,234,567", "5000o", "0", "0x10", "-5", "4294967296"]) {
    elements["valid-until"].value = bad;
    await fire("build");
    assert.match(elements.status.textContent, /block height/i);
  }
  assert.deepEqual(seen, []);

  elements["valid-until"].value = "";
  await fire("build");
  elements["valid-until"].value = " 1234 ";
  await fire("build");
  assert.deepEqual(seen, [1500, 1234]);
});

test("staleOpen clears prior chain UI and blocks sync while newer start is in flight", async () => {
  let nextChain = 0;
  let blockCountCalls = 0;
  let blockHashCalls = 0;
  let lastHeaderIndex = 0;
  let syncCalls = 0;
  let releaseS1Hash;
  let releaseS2Outer;
  let releaseS2Inner;
  const rpc = {
    blockCount() {
      blockCountCalls++;
      if (blockCountCalls === 7) {
        return new Promise((resolve) => { releaseS2Outer = resolve; });
      }
      if (blockCountCalls === 8) {
        return new Promise((resolve) => { releaseS2Inner = resolve; });
      }
      return Promise.resolve(91);
    },
    async header(h) { lastHeaderIndex = h; return new Uint8Array(112); },
    async designatedByRole() { return []; },
    blockHash(h) {
      blockHashCalls++;
      if (blockHashCalls === 2) {
        return new Promise((resolve) => { releaseS1Hash = () => resolve(`0xhash_${h}`); });
      }
      return Promise.resolve(`0xhash_${h}`);
    },
  };
  const web = {
    request(method) {
      if (method === "chain_open") return { chain: nextChain++, index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      if (method === "chain_close") return {};
      if (method === "chain_tip") { syncCalls++; return { index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` }; }
      if (method === "account_import") return { address: "NImported", scriptHash: account };
      throw new Error(`unexpected ${method}`);
    },
  };
  const { elements, fire } = loadPage(LightClient, {
    loadNeoWeb: async () => web,
    NeoRpc: class { constructor() { return rpc; } },
  });
  await fire("connect", "submit");
  elements.key.value = "0x" + "11".repeat(32);
  await fire("import");
  elements.anchor.value = "10";
  await fire("start"); // S0 at 80 (calls 1..4)
  assert.match(elements["anchor-info"].textContent, /block 80/);
  assert.equal(elements.build.disabled, false);
  elements.follow.checked = true;
  const callsBeforeRace = syncCalls;

  elements.anchor.value = "40";
  const s1 = fire("start"); // S1 at 50 (calls 5..6)
  await new Promise((r) => setImmediate(r));
  elements.anchor.value = "0";
  const s2 = fire("start"); // S2 at 90 (outer call 7, inner call 8)
  await new Promise((r) => setImmediate(r));
  releaseS1Hash();
  releaseS2Outer(91);
  await new Promise((r) => setImmediate(r));
  await s1;

  assert.equal(elements["anchor-info"].textContent, "none");
  assert.equal(elements.sync.disabled, true);
  assert.equal(elements.follow.disabled, true);
  assert.equal(elements.follow.checked, false);
  assert.equal(elements.check.disabled, true);
  assert.equal(elements.build.disabled, true);
  await fire("sync");
  assert.equal(syncCalls, callsBeforeRace);

  releaseS2Inner(91);
  await s2;
  assert.match(elements["anchor-info"].textContent, /block 90/);
  assert.equal(elements.sync.disabled, false);
});

test("anchor rejects negative, fractional, and non-integer values without bumping start", async () => {
  let blockCountCalls = 0;
  let releaseStart;
  const rpc = {
    blockCount() {
      blockCountCalls++;
      if (blockCountCalls === 2) {
        return new Promise((resolve) => { releaseStart = () => resolve(81); });
      }
      return Promise.resolve(81);
    },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xhash_80"; },
  };
  const web = {
    request(method) {
      if (method === "chain_open") return { chain: 0, index: 80, hash: "0xhash_80" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 80, hash: "0xhash_80" };
      throw new Error(`unexpected ${method}`);
    },
  };
  const { elements, fire } = loadPage(LightClient, {
    loadNeoWeb: async () => web,
    NeoRpc: class { constructor() { return rpc; } },
  });
  await fire("connect", "submit");
  elements.anchor.value = "0";
  const pendingStart = fire("start");
  await new Promise((r) => setImmediate(r));

  for (const bad of ["-1", "1.5", "1e3", "abc", "9007199254740993"]) {
    elements.anchor.value = bad;
    await fire("start");
    assert.match(elements.status.textContent, /is not a block offset/);
  }
  assert.equal(blockCountCalls, 2);

  releaseStart();
  await pendingStart;
  assert.match(elements["anchor-info"].textContent, /block 80/);
});

test("close failure still clears stale UI and concurrent connect shares loadNeoWeb", async () => {
  let loadCalls = 0;
  let releaseFirstLoad;
  let failLoad = true;
  let closeThrows = false;
  let blockCountCalls = 0;
  let blockHashCalls = 0;
  let lastHeaderIndex = 0;
  let releaseS1Hash;
  let releaseS2Outer;
  let rejectS2Inner;
  const rpc = {
    blockCount() {
      blockCountCalls++;
      if (blockCountCalls === 7) {
        return new Promise((resolve) => { releaseS2Outer = resolve; });
      }
      if (blockCountCalls === 8) {
        return new Promise((_res, rej) => { rejectS2Inner = rej; });
      }
      return Promise.resolve(91);
    },
    async header(h) { lastHeaderIndex = h; return new Uint8Array(112); },
    async designatedByRole() { return []; },
    blockHash(h) {
      blockHashCalls++;
      if (blockHashCalls === 2) {
        return new Promise((resolve) => { releaseS1Hash = () => resolve(`0xhash_${h}`); });
      }
      return Promise.resolve(`0xhash_${h}`);
    },
  };
  const web = {
    request(method) {
      if (method === "chain_open") return { chain: 0, index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      if (method === "chain_close") {
        if (closeThrows) throw new Error("close boom");
        return {};
      }
      if (method === "chain_tip") return { index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      throw new Error(`unexpected ${method}`);
    },
  };
  const { elements, fire } = loadPage(LightClient, {
    loadNeoWeb: () => {
      loadCalls++;
      if (failLoad) {
        failLoad = false;
        return new Promise((_res, rej) => { releaseFirstLoad = () => rej(new Error("wasm failed")); });
      }
      if (loadCalls === 2) {
        return new Promise((resolve) => { releaseFirstLoad = () => resolve(web); });
      }
      return Promise.resolve(web);
    },
    NeoRpc: class { constructor() { return rpc; } },
  });

  const failedConnect = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  releaseFirstLoad();
  await failedConnect;
  assert.equal(loadCalls, 1);
  assert.equal(elements.status.textContent, "wasm failed");

  const c1 = fire("connect", "submit");
  const c2 = fire("connect", "submit");
  await new Promise((r) => setImmediate(r));
  assert.equal(loadCalls, 2);
  releaseFirstLoad();
  await Promise.all([c1, c2]);

  elements.anchor.value = "10";
  await fire("start"); // S0 at 80 (calls 2..5)
  assert.match(elements["anchor-info"].textContent, /block 80/);

  elements.anchor.value = "40";
  const s1 = fire("start"); // S1 at 50 (calls 6..7)
  await new Promise((r) => setImmediate(r));
  elements.anchor.value = "0";
  const s2 = fire("start"); // S2 (outer call 8, inner call 9)
  await new Promise((r) => setImmediate(r));
  releaseS1Hash();
  releaseS2Outer(91);
  await new Promise((r) => setImmediate(r));
  await s1;

  closeThrows = true;
  rejectS2Inner(new Error("s2 failed"));
  await s2;
  assert.equal(elements["anchor-info"].textContent, "none");
  assert.equal(elements.sync.disabled, true);
  assert.equal(elements.status.textContent, "s2 failed");
});

test("programmatic balance-account fill on import invalidates in-flight check", async () => {
  let rejectRoot;
  const rpc = {
    async blockCount() { return 81; },
    async header() { return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash() { return "0xhash_80"; },
    stateRoot() { return new Promise((_res, rej) => { rejectRoot = rej; }); },
  };
  const web = {
    request(method) {
      if (method === "chain_open") return { chain: 0, index: 80, hash: "0xhash_80" };
      if (method === "chain_close") return {};
      if (method === "chain_tip") return { index: 80, hash: "0xhash_80" };
      if (method === "account_import") return { address: "NImported", scriptHash: account };
      throw new Error(`unexpected ${method}`);
    },
  };
  const { elements, fire } = loadPage(LightClient, {
    loadNeoWeb: async () => web,
    NeoRpc: class { constructor() { return rpc; } },
  });
  await fire("connect", "submit");
  await fire("start");
  elements["balance-account"].value = "";
  const pendingCheck = fire("check");
  await new Promise((r) => setImmediate(r));
  elements.key.value = "0x" + "11".repeat(32);
  await fire("import");
  assert.equal(elements["balance-account"].value, "NImported");
  assert.equal(elements.status.textContent, "Account imported.");
  rejectRoot(new Error("old state root failed"));
  await pendingCheck;
  assert.equal(elements.status.textContent, "Account imported.");
});

test("anchor badInput, leading zeros, blank, and connect snapshot/close resilience", async () => {
  const seenUrls = [];
  const seenNetworks = [];
  let loadCalls = 0;
  let releaseLoad;
  let closeThrows = false;
  let lastHeaderIndex = 0;
  const rpc = {
    async blockCount() { return 11; },
    async header(h) { lastHeaderIndex = h; return new Uint8Array(112); },
    async designatedByRole() { return []; },
    async blockHash(h) { return `0xhash_${h}`; },
  };
  const web = {
    request(method) {
      if (method === "chain_open") return { chain: 0, index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      if (method === "chain_close") {
        if (closeThrows) throw new Error("prev close failed");
        return {};
      }
      if (method === "chain_tip") return { index: lastHeaderIndex, hash: `0xhash_${lastHeaderIndex}` };
      throw new Error(`unexpected ${method}`);
    },
  };
  const OrigLightClient = LightClient;
  const { elements: el2, fire: fire2 } = loadPage(
    class extends OrigLightClient {
      constructor(w, r, net) {
        seenNetworks.push(net);
        super(w, r, net);
      }
    },
    {
      loadNeoWeb: () => {
        if (loadCalls === 1) {
          loadCalls = 2;
          return new Promise((_res, rej) => { releaseLoad = () => rej(new Error("shared load fail")); });
        }
        loadCalls++;
        return new Promise((resolve) => { releaseLoad = () => resolve(web); });
      },
      NeoRpc: class {
        constructor(url) {
          seenUrls.push(url);
          return rpc;
        }
      },
    },
  );
  // Concurrent c1 + c2 sharing a rejected loadNeoWeb; c2 reports error, c3 retries.
  loadCalls = 1;
  el2.rpc.value = "http://peer-a";
  el2.network.value = "mainnet";
  const c1 = fire2("connect", "submit");
  const c2 = fire2("connect", "submit");
  await new Promise((r) => setImmediate(r));
  releaseLoad();
  await Promise.all([c1, c2]);
  assert.equal(el2.status.textContent, "shared load fail");

  // Capture rpc/network before awaiting loadNeoWeb.
  const c3 = fire2("connect", "submit");
  el2.rpc.value = "http://peer-b";
  el2.network.value = "testnet";
  await new Promise((r) => setImmediate(r));
  releaseLoad();
  await c3;
  assert.equal(seenUrls[0], "http://peer-a");
  assert.equal(seenNetworks[0], "mainnet");
  assert.match(el2.status.textContent, /Connected:/);

  // badInput anchor fails without starting.
  el2.anchor.value = "";
  el2.anchor.validity = { badInput: true };
  await fire2("start");
  assert.match(el2.status.textContent, /not a block offset/);
  el2.anchor.validity = { badInput: false };

  // Blank, whitespace, leading zeros, and oversized offset clamp cleanly.
  el2.anchor.value = "   ";
  await fire2("start");
  assert.match(el2["anchor-info"].textContent, /block 10/);
  el2.anchor.value = "007";
  await fire2("start");
  assert.match(el2["anchor-info"].textContent, /block 3/);
  el2.anchor.value = "99";
  await fire2("start");
  assert.match(el2["anchor-info"].textContent, /block 0/);

  // Reconnect ignores prevClient.close() error.
  closeThrows = true;
  await fire2("connect", "submit");
  assert.match(el2.status.textContent, /Connected:/);
});

test("loadNeoWeb rejects non-ok HTTP response before wasm instantiation", async () => {
  const origFetch = globalThis.fetch;
  globalThis.fetch = async () => ({
    ok: false,
    status: 404,
    async arrayBuffer() {
      throw new Error("should not read body");
    },
  });
  try {
    const { loadNeoWeb } = await import("../web/neo-web.js");
    await assert.rejects(() => loadNeoWeb("missing.wasm"), /HTTP 404/);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("estimateFees strips transfer wif and privateKey before probing and stamping", async () => {
  const calls = [];
  const web = {
    request(method, params) {
      if (method === "script_hash") return { scriptHash: account };
      if (method === "transfer_build") {
        calls.push(params);
        return { script: "AQ==", skeleton: "Ag==" };
      }
      throw new Error(`unexpected ${method}`);
    },
  };
  const rpc = {
    async invokeScript() { return { state: "HALT", gasconsumed: "1000000" }; },
    async networkFee() { return "1000000"; },
  };
  const client = new LightClient(web, rpc, "mainnet");
  const realKey = "0x" + "22".repeat(32);
  await client.estimateFees(
    {
      asset: "0x" + "01".repeat(20),
      sender: "NSender",
      recipient: "NRecipient",
      amount: "1",
      validUntilBlock: 100,
      wif: "KwOldWif",
      privateKey: "0x" + "11".repeat(32),
    },
    realKey,
  );
  assert.equal(calls.length, 2);
  assert.equal("wif" in calls[0], false);
  assert.equal("privateKey" in calls[0], false);
  assert.equal("wif" in calls[1], false);
  assert.equal(calls[1].privateKey, realKey);
});
