export class NeoWebError extends Error {
  readonly code: string;
  constructor(code: string, message: string);
}

export interface NeoWebRequest {
  method: string;
  network?: "mainnet" | "testnet";
  [key: string]: unknown;
}

export declare function loadNeoWeb(url?: string): Promise<NeoWeb>;

export declare class NeoWeb {
  readonly exports: WebAssembly.Exports;
  constructor(exports: WebAssembly.Exports);
  request<T = unknown>(method: string, parameters?: Record<string, unknown>): T;
  call<T = unknown>(request: NeoWebRequest): T;
}
