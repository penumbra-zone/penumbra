/* tslint:disable */
/* eslint-disable */

/**
 * Initialize or derive a `penumbra-2` PQ wallet (`seed_hex` empty => random 32-byte seed).
 */
export function pq_init_wallet(seed_hex: string): string;

/**
 * Prove a `pZEC` (Orchard) or `pBTC` (Taproot) validator FROST custody mint in browser WASM.
 */
export function pq_prove_frost_mint(seed_hex: string, chain: string, asset: string, amount: bigint, anchor_hex: string, epoch: bigint, qrom: boolean): string;

/**
 * Prove a `penumbra-1 -> penumbra-2` turnstile migration in browser WASM.
 */
export function pq_prove_migrate(seed_hex: string, asset: string, amount: bigint, anchor_hex: string, epoch: bigint, qrom: boolean): string;

/**
 * Prove a shielded `penumbra-2` send (ONE Ligerito HVZK proof + 272 B per-note WOTS+C) in WASM.
 */
export function pq_prove_send(seed_hex: string, note_json: string, witness_hex: string, to_addr: string, amount: bigint, fee: bigint, anchor_hex: string, epoch: bigint, qrom: boolean): string;

/**
 * Prove a shielded `penumbra-2` DEX batch swap in browser WASM.
 */
export function pq_prove_swap(seed_hex: string, note_json: string, witness_hex: string, to_asset: string, amount: bigint, fee: bigint, anchor_hex: string, epoch: bigint, qrom: boolean): string;

/**
 * Prove a `pZEC` or `pBTC` FROST bridge burn/withdrawal in browser WASM.
 */
export function pq_prove_withdraw(seed_hex: string, note_json: string, witness_hex: string, chain: string, dest_hex: string, amount: bigint, fee: bigint, anchor_hex: string, epoch: bigint, qrom: boolean): string;

/**
 * Standalone zero-trust independent verifier in browser WASM (zero witness / prover access!).
 */
export function pq_verify_tx_standalone(tx_hex: string, anchor_hex: string): string;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly pq_init_wallet: (a: number, b: number) => [number, number, number, number];
    readonly pq_prove_frost_mint: (a: number, b: number, c: number, d: number, e: number, f: number, g: bigint, h: number, i: number, j: bigint, k: number) => [number, number, number, number];
    readonly pq_prove_migrate: (a: number, b: number, c: number, d: number, e: bigint, f: number, g: number, h: bigint, i: number) => [number, number, number, number];
    readonly pq_prove_send: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: bigint, j: bigint, k: number, l: number, m: bigint, n: number) => [number, number, number, number];
    readonly pq_prove_swap: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: bigint, j: bigint, k: number, l: number, m: bigint, n: number) => [number, number, number, number];
    readonly pq_prove_withdraw: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: number, j: number, k: bigint, l: bigint, m: number, n: number, o: bigint, p: number) => [number, number, number, number];
    readonly pq_verify_tx_standalone: (a: number, b: number, c: number, d: number) => [number, number, number, number];
    readonly __wbindgen_exn_store: (a: number) => void;
    readonly __externref_table_alloc: () => number;
    readonly __wbindgen_externrefs: WebAssembly.Table;
    readonly __wbindgen_malloc: (a: number, b: number) => number;
    readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
    readonly __externref_table_dealloc: (a: number) => void;
    readonly __wbindgen_free: (a: number, b: number, c: number) => void;
    readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
