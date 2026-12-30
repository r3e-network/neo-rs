/**
 * neo-web: the neo-rs light client for the browser.
 *
 * The WebAssembly module (`neo_web.wasm`) keeps the verified header chain,
 * checks state roots and proofs, and signs transactions. It opens no
 * connection itself: this file and the page talk to an RPC peer, which serves
 * the headers, state roots and proofs that the module verifies.
 *
 * What the light client trusts:
 *  - the anchor header it is started at (`LightClient.start`),
 *  - the state validators the peer reports for that block, which sign the
 *    state roots: the headers do not reveal them,
 *  - nothing about the headers after the anchor: each is checked against the
 *    validator signature of the block before it,
 *  - a state root only with the signature of a quorum of those validators,
 *  - the RPC peer for the fees (`estimateFees`): pricing needs the VM.
 */

const RANDOM_CHUNK = 65536; // `crypto.getRandomValues` takes at most this many bytes at a time
const HEADER_FETCHES = 8; // headers in flight while syncing; they are verified in order
const STATE_ROOT_LOOKBACK = 10; // blocks searched downwards for a validator-signed state root
const DATOSHI_DECIMALS = 8;
const ROLE_MANAGEMENT = "0x49cf4e5378ffcd4dec034fd98a174c5491e395e2"; // the native contract
const STATE_VALIDATOR_ROLE = 4; // the role whose members sign state roots
// A placeholder of realistic size: the network fee is part of the signed
// transaction, so its byte length has to be known before it is calculated.
const NETWORK_FEE_PLACEHOLDER = "1000000";

/** An error reported by the module, with its code (`chain`, `state`, `wallet`, ...). */
export class NeoWebError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "NeoWebError";
    this.code = code;
  }
}

/** Loads `neo_web.wasm` and returns the client for its JSON API. */
export async function loadNeoWeb(url = "neo_web.wasm") {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`failed to load ${url}: HTTP ${response.status}`);
  }
  let memory;
  const { instance } = await WebAssembly.instantiate(await response.arrayBuffer(), {
    env: {
      // Entropy for key generation and transaction nonces; 0 marks success.
      neo_web_random(pointer, length) {
        for (let offset = 0; offset < length; offset += RANDOM_CHUNK) {
          const end = Math.min(offset + RANDOM_CHUNK, length);
          crypto.getRandomValues(new Uint8Array(memory.buffer, pointer + offset, end - offset));
        }
        return 0;
      },
    },
  });
  const exports = instance.exports;
  memory = exports.memory;
  return new NeoWeb(exports);
}

/** The JSON API of the module: `request(method, parameters)`. */
export class NeoWeb {
  constructor(exports) {
    this.exports = exports;
  }

  request(method, parameters = {}) {
    return this.call({ method, ...parameters });
  }

  call(request) {
    const { exports } = this;
    const bytes = new TextEncoder().encode(JSON.stringify(request));
    const requestPointer = exports.neo_web_alloc(bytes.length);
    if (requestPointer === 0 && bytes.length > 0) {
      throw new NeoWebError("ALLOC_FAILED", "request exceeds WASM allocation limit");
    }
    let pointer = 0;
    try {
      new Uint8Array(exports.memory.buffer, requestPointer, bytes.length).set(bytes);
      pointer = exports.neo_web_call(requestPointer, bytes.length);
    } finally {
      if (requestPointer !== 0) {
        exports.neo_web_free(requestPointer, bytes.length);
      }
    }
    if (pointer === 0) {
      throw new NeoWebError("CALL_FAILED", "WASM call returned null response pointer");
    }

    // The response is a `u32` length followed by UTF-8 JSON. The module may have
    // grown its memory while running, so its buffer is read only now.
    const view = new DataView(exports.memory.buffer);
    const length = view.getUint32(pointer, true);
    let response;
    try {
      response = JSON.parse(
        new TextDecoder().decode(new Uint8Array(view.buffer, pointer + 4, length)),
      );
    } finally {
      exports.neo_web_free(pointer, length + 4);
    }

    if (response.error) {
      throw new NeoWebError(response.error.code, response.error.message);
    }
    return response.ok;
  }
}

/** A JSON-RPC client for an RPC peer. */
export class NeoRpc {
  #url;
  #id = 0;

  constructor(url) {
    this.#url = url;
  }

  async call(method, params = []) {
    const response = await fetch(this.#url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: ++this.#id, method, params }),
    });
    if (!response.ok) {
      throw new Error(`${method}: the RPC peer answered ${response.status}`);
    }
    const { result, error } = await response.json();
    if (error) {
      // A peer puts the reason in `message` and a stack trace after it, or in `data`.
      const reason = String(error.message ?? error.data ?? JSON.stringify(error));
      const failure = new Error(`${method}: ${reason.split(/\s+-\s+at\s|\r?\n/)[0]}`);
      failure.code = error.code;
      throw failure;
    }
    return result;
  }

  blockCount() {
    return this.call("getblockcount");
  }

  blockHash(index) {
    return this.call("getblockhash", [index]);
  }

  /** The wire form of a block header. */
  async header(index) {
    return fromBase64(await this.call("getblockheader", [index, false]));
  }

  stateRoot(index) {
    return this.call("getstateroot", [index]);
  }

  /** A proof for the storage `key` (bytes) of the contract `scriptHash` at `rootHash`. */
  proof(rootHash, scriptHash, key) {
    return this.call("getproof", [rootHash, scriptHash, toBase64(key)]);
  }

  invokeScript(script, signers) {
    return this.call("invokescript", [script, signers]);
  }

  /** The active consensus validator public keys (hex) for the next block. */
  async nextBlockValidators() {
    const entries = await this.call("getnextblockvalidators");
    return entries.map(({ publickey }) => publickey);
  }

  /** The public keys (hex) the chain designates for `role` at `index`,
   * `getDesignatedByRole` of the RoleManagement contract. */
  async designatedByRole(role, index) {
    const parameter = (value) => ({ type: "Integer", value: String(value) });
    const { state, stack } = await this.call("invokefunction", [
      ROLE_MANAGEMENT,
      "getDesignatedByRole",
      [parameter(role), parameter(index)],
    ]);
    if (state !== "HALT") {
      throw new Error(`getDesignatedByRole: ${state}`);
    }
    return stack[0].value.map(({ value }) => toHex(fromBase64(value)));
  }

  /** The network fee a peer charges for a transaction in its signed wire form (base64), in datoshi. */
  async networkFee(transaction) {
    const { networkfee } = await this.call("calculatenetworkfee", [transaction]);
    return networkfee;
  }

  /** Hands a signed transaction (base64) to the peer; returns its hash. */
  async relay(transaction) {
    const { hash } = await this.call("sendrawtransaction", [transaction]);
    return hash;
  }
}

/** The native tokens. `id` is the storage prefix a balance proof is checked with. */
export const NATIVE_TOKENS = {
  NEO: { name: "NEO", id: -5, scriptHash: "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5", decimals: 0 },
  GAS: { name: "GAS", id: -6, scriptHash: "0xd2a4cff31913016155e38e474a2c06d08be276cf", decimals: 8 },
};

function assertDecimals(decimals) {
  if (!Number.isInteger(decimals) || decimals < 0 || decimals > 255) {
    throw new Error(`Invalid decimals: ${decimals}`);
  }
}

function expandScientific(text) {
  const match = /^(\d+)(?:\.(\d+))?[eE]([+-]?\d+)$/.exec(text);
  if (!match) return null;
  const intPart = match[1];
  const fracPart = match[2] ?? "";
  const exp = Number(match[3]);
  if (!Number.isSafeInteger(exp)) return null;
  const digits = intPart + fracPart;
  const point = intPart.length + exp;
  if (point <= 0) {
    return `0.${"0".repeat(-point)}${digits}`;
  }
  if (point >= digits.length) {
    if (point > 30) return null;
    return digits + "0".repeat(point - digits.length);
  }
  return `${digits.slice(0, point)}.${digits.slice(point)}`;
}

/** A token amount (`balance`, an integer in the smallest unit) as a decimal string. */
export function formatAmount(balance, decimals) {
  assertDecimals(decimals);
  if (typeof balance !== "string") {
    throw new Error(`"${balance}" is not an integer amount`);
  }
  const trimmed = balance.trim();
  if (!/^-?\d+$/.test(trimmed)) {
    throw new Error(`"${balance}" is not an integer amount`);
  }
  const negative = trimmed.startsWith("-");
  const abs = negative ? trimmed.slice(1) : trimmed;
  if (/^0+$/.test(abs)) return "0";
  const sign = negative ? "-" : "";
  if (decimals === 0) return sign + abs.replace(/^0+/, "");
  const digits = abs.padStart(decimals + 1, "0");
  const whole = digits.slice(0, -decimals).replace(/^0+/, "") || "0";
  const fraction = digits.slice(-decimals).replace(/0+$/, "");
  return fraction ? `${sign}${whole}.${fraction}` : `${sign}${whole}`;
}

/** The smallest-unit integer of a token amount typed by a user, e.g. `"1.5"` with 8 decimals. */
export function parseAmount(text, decimals) {
  assertDecimals(decimals);
  if (typeof text !== "string") {
    throw new Error(`"${text}" is not a token amount`);
  }
  const [whole, fraction = "", extra] = text.trim().split(".");
  if (
    extra !== undefined ||
    (!whole && !fraction) ||
    !/^\d*$/.test(whole) ||
    !/^\d*$/.test(fraction) ||
    fraction.length > decimals
  ) {
    throw new Error(`"${text}" is not a token amount`);
  }
  const units = BigInt(whole || "0") * 10n ** BigInt(decimals) + BigInt(fraction.padEnd(decimals, "0") || "0");
  return units.toString();
}

/** An integer in datoshi from what an RPC reports as GAS, e.g. `"0.0104293"`. */
export function toDatoshi(value) {
  if (typeof value === "number") {
    if (!Number.isFinite(value) || value < 0) {
      throw new Error(`"${value}" is not a datoshi amount`);
    }
    const raw = String(value);
    const text = /[eE]/.test(raw) ? expandScientific(raw) : raw;
    if (text === null) {
      throw new Error(`"${value}" is not a datoshi amount`);
    }
    if (text.includes(".")) return parseAmount(text, DATOSHI_DECIMALS);
    if (!/^\d+$/.test(text)) {
      throw new Error(`"${value}" is not a datoshi amount`);
    }
    return BigInt(text).toString();
  }
  const text = String(value).trim();
  if (text.includes(".")) return parseAmount(text, DATOSHI_DECIMALS);
  if (!/^\d+$/.test(text)) {
    throw new Error(`"${value}" is not a datoshi amount`);
  }
  return BigInt(text).toString();
}

export function toBase64(bytes) {
  return btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join(""));
}

export function fromBase64(text) {
  return Uint8Array.from(atob(text), (character) => character.charCodeAt(0));
}

export function toHex(bytes) {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function fromHex(text) {
  if (text.length % 2 !== 0 || !/^[0-9a-f]*$/i.test(text)) {
    throw new Error(`"${text}" is not a hex string`);
  }
  return Uint8Array.from(text.match(/../g) ?? [], (pair) => parseInt(pair, 16));
}

const WIF = /^[KL][1-9A-HJ-NP-Za-km-z]{51}$/;

function isV1WithoutVerificationScript(headerBytes) {
  if (headerBytes.length < 112) return false;
  const view = new DataView(headerBytes.buffer, headerBytes.byteOffset, headerBytes.byteLength);
  if (view.getUint32(0, true) !== 1) return false;
  // Unsigned header: version(4)+prev(32)+merkle(32)+time(8)+nonce(8)+index(4)+primary(1)+nextConsensus(20) = 109.
  let offset = 109;
  const readVarInt = () => {
    if (offset >= headerBytes.length) return null;
    const prefix = headerBytes[offset++];
    if (prefix < 0xfd) return prefix;
    if (prefix === 0xfd) {
      if (offset + 2 > headerBytes.length) return null;
      const value = view.getUint16(offset, true);
      offset += 2;
      return value;
    }
    if (prefix === 0xfe) {
      if (offset + 4 > headerBytes.length) return null;
      const value = view.getUint32(offset, true);
      offset += 4;
      return value;
    }
    return null;
  };
  if (readVarInt() !== 1) return false;
  const invocationLen = readVarInt();
  if (invocationLen === null || offset + invocationLen >= headerBytes.length) return false;
  offset += invocationLen;
  return readVarInt() === 0;
}

/** The signing key of `key` (a WIF or a `0x…` private key), as the module takes it. */
function signingKey(key) {
  return WIF.test(key) ? { wif: key } : { privateKey: key };
}

/** A light client over one RPC peer: the verified header chain and, on top of it, balances and transfers. */
export class LightClient {
  #chain;
  #startSeq = 0;
  #syncing = null;

  constructor(neoWeb, rpc, network = "mainnet") {
    this.neoWeb = neoWeb;
    this.rpc = rpc;
    this.network = network;
  }

  /** Whether a chain is open. */
  get started() {
    return this.#chain !== undefined;
  }

  /**
   * Starts the chain at `anchorHeight`, a header taken as given and trusted by
   * the user; the default is the latest block of the peer. Every header after
   * the anchor is verified, so the further back the anchor lies, the less is
   * trusted and the longer `sync` takes. The state validators of that block
   * come from the peer too and are trusted the same way.
   */
  async start(anchorHeight, verificationScript) {
    const seq = ++this.#startSeq;
    this.#syncing = null;
    const peerHeight = (await this.rpc.blockCount()) - 1;
    if (seq !== this.#startSeq) {
      throw new Error("start superseded by a newer start call");
    }
    const index = Math.max(0, Math.min(anchorHeight ?? peerHeight, peerHeight));
    const [anchor, stateValidators] = await Promise.all([
      this.rpc.header(index),
      this.rpc.designatedByRole(STATE_VALIDATOR_ROLE, index),
    ]);
    if (seq !== this.#startSeq) {
      throw new Error("start superseded by a newer start call");
    }
    const params = {
      anchor: toBase64(anchor),
      network: this.network,
    };
    if (Array.isArray(stateValidators) && stateValidators.length > 0) {
      params.stateValidators = stateValidators;
    }
    let opened;
    if (verificationScript !== undefined && verificationScript !== null) {
      params.verificationScript =
        verificationScript instanceof Uint8Array
          ? toBase64(verificationScript)
          : verificationScript;
      opened = this.neoWeb.request("chain_open", params);
    } else if (
      isV1WithoutVerificationScript(anchor) &&
      typeof this.rpc.nextBlockValidators === "function"
    ) {
      let committeeValidators = null;
      try {
        committeeValidators = await this.rpc.nextBlockValidators();
      } catch {
        committeeValidators = null;
      }
      if (seq !== this.#startSeq) {
        throw new Error("start superseded by a newer start call");
      }
      if (Array.isArray(committeeValidators) && committeeValidators.length > 0) {
        try {
          opened = this.neoWeb.request("chain_open", {
            ...params,
            committeeValidators,
          });
        } catch (error) {
          if (error?.code !== "chain") {
            throw error;
          }
          opened = this.neoWeb.request("chain_open", params);
        }
      } else {
        opened = this.neoWeb.request("chain_open", params);
      }
    } else {
      opened = this.neoWeb.request("chain_open", params);
    }
    const closeOpened = () => {
      try {
        this.neoWeb.request("chain_close", { chain: opened.chain });
      } catch {
        // Ignore cleanup failures when rejecting a newly opened handle.
      }
    };
    // The peer has to agree with itself: the header it served must hash to the
    // block hash it reports.
    let reportedHash;
    try {
      reportedHash = await this.rpc.blockHash(index);
    } catch (error) {
      closeOpened();
      throw error;
    }
    if (seq !== this.#startSeq) {
      closeOpened();
      throw new Error("start superseded by a newer start call");
    }
    if (opened.hash !== reportedHash) {
      closeOpened();
      throw new Error(`the header of block ${index} does not match the block hash of the peer`);
    }
    try {
      this.close();
    } catch (error) {
      closeOpened();
      throw error;
    }
    this.#chain = opened.chain;
    return { anchor: opened, peerHeight };
  }

  close() {
    this.#startSeq++;
    this.#syncing = null;
    if (this.started) {
      const chain = this.#chain;
      this.#chain = undefined;
      this.neoWeb.request("chain_close", { chain });
    }
  }

  /** The verified tip as `{index, hash}`. */
  tip() {
    return this.neoWeb.request("chain_tip", { chain: this.#chain });
  }

  /**
   * Verifies every header between the tip and the height of the peer and
   * returns the new tip. `onProgress` is called with each new tip.
   */
  async sync(onProgress = () => {}) {
    const sub = typeof onProgress === "function" ? { fn: onProgress } : null;
    if (this.#syncing && this.#syncing.seq === this.#startSeq) {
      const entry = this.#syncing;
      if (sub) entry.listeners.add(sub);
      try {
        return await entry.promise;
      } finally {
        if (sub) entry.listeners.delete(sub);
      }
    }
    const seq = this.#startSeq;
    const listeners = new Set();
    if (sub) listeners.add(sub);
    const ensureCurrent = () => {
      if (seq !== this.#startSeq) {
        throw new Error("sync superseded by close or start");
      }
    };
    const run = (async () => {
      const height = (await this.rpc.blockCount()) - 1;
      ensureCurrent();
      const next = (await this.tip()).index + 1;
      ensureCurrent();
      // Headers are fetched in parallel but verified in order, each against the
      // tip before it. Attach rejection handlers immediately on enqueue so a
      // later header rejecting before an earlier fetch settles never raises an
      // unhandledRejection across event-loop turns.
      const queue = [];
      for (let index = next; index <= height; index++) {
        const pending = this.rpc.header(index);
        pending.catch(() => {});
        queue.push(pending);
        if (queue.length === HEADER_FETCHES) {
          await this.#addHeader(queue.shift(), ensureCurrent, listeners);
        }
      }
      while (queue.length > 0) {
        await this.#addHeader(queue.shift(), ensureCurrent, listeners);
      }
      ensureCurrent();
      return this.tip();
    })();
    const entry = { seq, promise: run, listeners };
    this.#syncing = entry;
    try {
      return await run;
    } finally {
      if (sub) listeners.delete(sub);
      if (this.#syncing === entry) {
        this.#syncing = null;
      }
    }
  }

  async #addHeader(header, ensureCurrent, listeners) {
    const raw = await header;
    ensureCurrent();
    let tip;
    try {
      tip = this.neoWeb.request("chain_add_header", {
        chain: this.#chain,
        header: toBase64(raw),
      });
    } catch (error) {
      throw new Error(`the light client rejected a header: ${error.message}`, {
        cause: error,
      });
    }
    for (const item of Array.from(listeners)) {
      try {
        item.fn(tip);
      } catch {
        // Ignore progress listener errors so other listeners and sync continue.
      }
    }
  }

  /**
   * The NEP-17 balance of `account` (an address or `0x…` script hash) in
   * `token`, proven against a validator-signed state root. Returns the balance
   * as an integer in the smallest unit and the block it holds at. Missing
   * proofs cannot establish a zero balance and are reported as errors.
   */
  async balance(account, token) {
    const seq = this.#startSeq;
    const chain = this.#chain;
    const ensureCurrent = () => {
      if (seq !== this.#startSeq) {
        throw new Error("balance superseded by close or start");
      }
    };
    const { index } = await this.tip();
    ensureCurrent();
    const stateRoot = await this.#validatedStateRoot(index, ensureCurrent);
    ensureCurrent();
    const key = await this.#balanceKey(account);
    ensureCurrent();
    const proof = await this.rpc.proof(stateRoot.roothash, token.scriptHash, key);
    ensureCurrent();
    if (typeof proof !== "string" || !proof.trim()) {
      throw new NeoWebError("state", "The peer returned no proof for this balance.");
    }
    const { balance } = this.neoWeb.request("balance", {
      chain,
      stateRoot,
      proof,
      contract: token.id ?? token.scriptHash,
      account,
      network: this.network,
    });
    return { balance, index: stateRoot.index };
  }

  /** The storage key of a balance entry: `0x14` and the script hash of the account. */
  async #balanceKey(account) {
    const { scriptHash } = this.neoWeb.request("script_hash", {
      account,
      network: this.network,
    });
    // A script hash is written big-endian; a trie key holds the bytes of storage.
    return Uint8Array.from([0x14, ...fromHex(scriptHash.slice(2)).reverse()]);
  }

  /** The newest state root at or below `index` that the state validators have signed. */
  async #validatedStateRoot(index, ensureCurrent) {
    for (
      let candidate = index;
      candidate >= 0 && index - candidate < STATE_ROOT_LOOKBACK;
      candidate--
    ) {
      const root = await this.rpc.stateRoot(candidate);
      ensureCurrent();
      if (root.index !== candidate) {
        throw new NeoWebError("state", "The peer returned a state root for a different height.");
      }
      if (root.witnesses?.length > 0) {
        return root;
      }
    }
    throw new Error(`the peer has no signed state root near block ${index}`);
  }

  /**
   * Builds an unsigned transfer. `amount` is an integer in the smallest unit
   * of the asset, the fees are integers in datoshi. The result carries the
   * transaction in its unsigned wire form and its hash.
   */
  buildTransfer(transfer) {
    return this.neoWeb.request("transfer_build", { ...transfer, network: this.network });
  }

  /** Installs the signature of `key` (a WIF or a `0x…` private key). */
  signTransfer(transaction, key) {
    return this.neoWeb.request("transfer_sign", {
      transaction,
      ...signingKey(key),
      network: this.network,
    });
  }

  /**
   * Asks the peer what a transfer costs, as the VM that prices it is not part
   * of the light client: the system fee is what the script consumes, the
   * network fee is read off the transaction with that system fee in place.
   * `key` (a WIF or a `0x…` private key) is the sender's: the peer prices only
   * a transaction with a witness per signer, so the module stamps a placeholder one.
   * Returns `{systemFee, networkFee}` as integers in datoshi.
   */
  async estimateFees(transfer, key) {
    // Signers travel as script hashes, the form every RPC peer reads.
    const { scriptHash } = this.neoWeb.request("script_hash", {
      account: transfer.sender,
      network: this.network,
    });
    const { wif: _wif, privateKey: _privateKey, ...base } = transfer;
    const build = (systemFee, networkFee, extra = {}) =>
      this.buildTransfer({ ...base, sender: scriptHash, systemFee, networkFee, ...extra });
    const probe = await build("0", "0");
    const invocation = await this.rpc.invokeScript(probe.script, [
      { account: scriptHash, scopes: "CalledByEntry" },
    ]);
    if (invocation.state !== "HALT") {
      throw new Error(
        `the transfer script does not run: ${invocation.exception ?? invocation.state}`,
      );
    }
    const systemFee = toDatoshi(invocation.gasconsumed);
    // The network fee is part of the bytes it is charged for, so the fee read
    // off the placeholder is put in place and priced once more: the two agree
    // unless the fee changed the length of its own encoding.
    let networkFee = NETWORK_FEE_PLACEHOLDER;
    for (let round = 0; round < 3; round++) {
      const priced = await build(systemFee, networkFee, signingKey(key));
      const next = String(await this.rpc.networkFee(priced.skeleton));
      const settled = next === String(networkFee);
      networkFee = next;
      if (settled) break;
    }
    return { systemFee, networkFee };
  }
}
