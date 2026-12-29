export class NeoWebError extends Error {
  readonly code: string;
  constructor(code: string, message: string);
}

export type NeoNetwork = "mainnet" | "testnet";

export interface NeoWebRequest {
  method: string;
  network?: NeoNetwork;
  [key: string]: unknown;
}

export declare function loadNeoWeb(url?: string | URL): Promise<NeoWeb>;

export declare class NeoWeb {
  readonly exports: WebAssembly.Exports;
  constructor(exports: WebAssembly.Exports);
  request<T = unknown>(method: string, parameters?: Record<string, unknown>): T;
  call<T = unknown>(request: NeoWebRequest): T;
}

export interface StateRoot {
  version: number;
  index: number;
  roothash: string;
  witnesses: { invocation: string; verification: string }[];
}

export interface InvocationResult {
  state: string;
  gasconsumed: string;
  exception?: string | null;
  stack: unknown[];
  [key: string]: unknown;
}

export declare class NeoRpc {
  constructor(url: string | URL);
  call<T = unknown>(method: string, params?: readonly unknown[]): Promise<T>;
  blockCount(): Promise<number>;
  blockHash(index: number): Promise<string>;
  header(index: number | string): Promise<Uint8Array>;
  stateRoot(index: number): Promise<StateRoot>;
  proof(rootHash: string, scriptHash: string, key: ArrayLike<number>): Promise<string>;
  invokeScript(script: string, signers: readonly unknown[]): Promise<InvocationResult>;
  designatedByRole(role: number, index: number): Promise<string[]>;
  nextBlockValidators(): Promise<string[]>;
  networkFee(transaction: string): Promise<string>;
  relay(transaction: string): Promise<string>;
}

export declare const NATIVE_TOKENS: {
  NEO: { name: "NEO"; id: -5; scriptHash: string; decimals: 0 };
  GAS: { name: "GAS"; id: -6; scriptHash: string; decimals: 8 };
};

export declare function formatAmount(balance: string, decimals: number): string;
export declare function parseAmount(text: string, decimals: number): string;
export declare function toDatoshi(value: string | number | bigint): string;
export declare function toBase64(bytes: ArrayLike<number>): string;
export declare function fromBase64(text: string): Uint8Array;
export declare function toHex(bytes: ArrayLike<number>): string;

export interface ChainTip {
  index: number;
  hash: string;
}

/** Use decimal strings for amounts and fees beyond the safe integer range. */
export interface Transfer {
  asset: string;
  sender: string;
  recipient: string;
  amount: string | number;
  systemFee: string | number;
  networkFee: string | number;
  validUntilBlock: number | string;
  privateKey?: string;
  wif?: string;
}

export interface BuiltTransfer {
  /** Unsigned wire bytes in Base64. */
  transaction: string;
  hash: string;
  script: string;
  /** Fee estimation placeholder, present only if a key was supplied. */
  skeleton?: string;
}

export declare class LightClient {
  readonly neoWeb: NeoWeb;
  readonly rpc: NeoRpc;
  readonly network: NeoNetwork;
  readonly started: boolean;
  constructor(neoWeb: NeoWeb, rpc: NeoRpc, network?: NeoNetwork);
  start(
    anchorHeight?: number,
    verificationScript?: string | Uint8Array | null,
  ): Promise<{ anchor: ChainTip & { chain: number }; peerHeight: number }>;
  close(): void;
  tip(): ChainTip;
  sync(onProgress?: (tip: ChainTip) => void): Promise<ChainTip>;
  /** Resolves to a verified amount in the smallest unit. Missing proofs reject the request. */
  balance(account: string, token: { scriptHash: string; id: number }): Promise<{ balance: string; index: number }>;
  buildTransfer(transfer: Transfer): BuiltTransfer;
  signTransfer(transaction: string, key: string): { transaction: string; hash: string };
  estimateFees(
    transfer: Omit<Transfer, "systemFee" | "networkFee"> & Partial<Pick<Transfer, "systemFee" | "networkFee">>,
    key: string,
  ): Promise<{ systemFee: string; networkFee: string }>;
}
