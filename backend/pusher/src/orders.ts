// Pending orders as the executor (src/executor.ts) and the relay
// (src/relay.ts) see them (docs/pusher.md#executor, docs/lp-pool.md D57):
// the cluster clock both schedule on, the discovery of PendingOrder
// accounts, by subscription and by a periodic sweep, and the Pyth program
// pair an order's snapshotted oracle program belongs to.
//
// Discovery uses both, because neither is enough alone:
// - onProgramAccountChange, filtered on the PendingOrder discriminator,
//   delivers a commit within a slot or so; but a closed account no longer
//   matches the filter, so closures are never delivered, and a dropped
//   websocket loses commits silently;
// - getProgramAccounts with the same filter, every SWEEP_MS, catches what the
//   subscription missed and tells which orders are gone.
import { PublicKey, SYSVAR_CLOCK_PUBKEY, type Connection } from '@solana/web3.js';
import { PYTH_PROGRAM_SETS, type PythProgramSet } from '../../../frontend/src/config/pythFeeds';
import { clockUnixTimestamp } from './policy';
import { PENDING_ORDER_DISCRIMINATOR, decodePendingOrder, isPendingOrder, type PendingOrderView } from './perps';
import * as bs58 from '@coral-xyz/anchor/dist/cjs/utils/bytes/bs58';

/**
 * The cluster clock (`Clock::unix_timestamp`), the clock execute_order and
 * cancel_expired compare t* and exec_deadline with, from the last Clock
 * sysvar read, advanced by local elapsed time. Whole seconds, rounded down,
 * so a decision is never early by more than the time since the read: wall
 * time runs about a second ahead of it (D57 (3)) and must not be used.
 */
export class ClusterClock {
  private base: number | null = null;
  private readAtMs = 0;

  constructor(private readonly wallMs: () => number = Date.now) {}

  /** Record a Clock sysvar read (its unix_timestamp) made at local time `atMs`. */
  set(unix: number, atMs = this.wallMs()): void {
    this.base = unix;
    this.readAtMs = atMs;
  }

  /** From the Clock sysvar's data; false if it was too short. */
  setFrom(data: Uint8Array | null | undefined, atMs = this.wallMs()): boolean {
    const t = data ? clockUnixTimestamp(data) : null;
    if (t === null) return false;
    this.set(t, atMs);
    return true;
  }

  get known(): boolean {
    return this.base !== null;
  }

  /** The cluster time now, whole seconds; throws before the first read. */
  now(): number {
    if (this.base === null) throw new Error('the cluster clock has not been read yet');
    return this.base + Math.floor((this.wallMs() - this.readAtMs) / 1000);
  }

  /** Milliseconds of local time until the cluster clock reaches `t` (0 if it has). */
  msUntil(t: number): number {
    if (this.base === null) return 0;
    return Math.max(0, this.readAtMs + (t - this.base) * 1000 - this.wallMs());
  }
}

/** Read the Clock sysvar into `clock`; returns the cluster time. */
export async function readClock(conn: Pick<Connection, 'getAccountInfo'>, clock: ClusterClock): Promise<number> {
  const at = Date.now();
  const info = await conn.getAccountInfo(SYSVAR_CLOCK_PUBKEY);
  if (!clock.setFrom(info?.data, at)) throw new Error('no Clock sysvar');
  return clock.now();
}

export interface SeenOrder {
  address: PublicKey;
  order: PendingOrderView;
}

/** The getProgramAccounts / programSubscribe filter for PendingOrder accounts (optionally one market's: `market` at 40). */
export function pendingOrderFilters(market?: PublicKey) {
  const f: { memcmp: { offset: number; bytes: string } }[] = [{ memcmp: { offset: 0, bytes: bs58.encode(Buffer.from(PENDING_ORDER_DISCRIMINATOR)) } }];
  if (market) f.push({ memcmp: { offset: 40, bytes: market.toBase58() } });
  return f;
}

export interface OrderWatcherHooks {
  /** A PendingOrder seen for the first time (by subscription or sweep). */
  onOrder: (o: SeenOrder, via: 'subscription' | 'sweep') => void;
  /** An order the last sweep no longer found: executed, cancelled or expired by someone. */
  onGone?: (address: PublicKey) => void;
  onError?: (where: string, e: unknown) => void;
}

/** Runs a read on some connection: `Rpcs.read`, which fails over across RPC_URLS. */
export type SweepReader = <T>(f: (c: Pick<Connection, 'getProgramAccounts'>) => Promise<T>) => Promise<T>;

/**
 * Discovers PendingOrder accounts of `program` as the module comment says.
 * The subscription lives on `conn` (the RPC whose websocket is configured);
 * the sweep goes through `read`, so it fails over to the other RPCs when
 * that one is down (by default it uses `conn` too).
 */
export class OrderWatcher {
  readonly known = new Map<string, SeenOrder>();
  private sub: number | null = null;
  private readonly read: SweepReader;

  constructor(
    private readonly conn: Pick<Connection, 'getProgramAccounts' | 'onProgramAccountChange' | 'removeProgramAccountChangeListener'>,
    readonly program: PublicKey,
    private readonly hooks: OrderWatcherHooks,
    read?: SweepReader
  ) {
    this.read = read ?? ((f) => f(this.conn));
  }

  private add(address: PublicKey, data: Uint8Array, via: 'subscription' | 'sweep'): void {
    if (!isPendingOrder(data)) return;
    const k = address.toBase58();
    if (this.known.has(k)) return;
    let order: PendingOrderView;
    try {
      order = decodePendingOrder(data);
    } catch (e) {
      this.hooks.onError?.(`decoding order ${k}`, e);
      return;
    }
    const seen = { address, order };
    this.known.set(k, seen);
    this.hooks.onOrder(seen, via);
  }

  /** One getProgramAccounts pass: new orders are reported, missing ones forgotten (onGone). */
  async sweep(): Promise<number> {
    const accounts = await this.read((c) => c.getProgramAccounts(this.program, { commitment: 'confirmed', filters: pendingOrderFilters() }));
    const present = new Set<string>();
    for (const a of accounts) {
      present.add(a.pubkey.toBase58());
      this.add(a.pubkey, a.account.data, 'sweep');
    }
    for (const [k, s] of this.known) {
      if (!present.has(k)) {
        this.known.delete(k);
        this.hooks.onGone?.(s.address);
      }
    }
    return accounts.length;
  }

  subscribe(): void {
    if (this.sub !== null) return;
    this.sub = this.conn.onProgramAccountChange(
      this.program,
      (k) => {
        try {
          this.add(k.accountId, k.accountInfo.data, 'subscription');
        } catch (e) {
          this.hooks.onError?.('subscription', e);
        }
      },
      { commitment: 'confirmed', filters: pendingOrderFilters() }
    );
  }

  /** Forget an order (its task is done), so a sweep does not report it gone later. */
  forget(address: PublicKey): void {
    this.known.delete(address.toBase58());
  }

  async stop(): Promise<void> {
    if (this.sub !== null) {
      const s = this.sub;
      this.sub = null;
      await this.conn.removeProgramAccountChangeListener(s).catch(() => {});
    }
  }
}

export interface ReceiverSet {
  name: PythProgramSet;
  receiver: PublicKey;
  pushOracle: PublicKey;
  wormhole: PublicKey;
}

/**
 * The Pyth program pair whose Receiver is `oracleProgram` (an order's
 * snapshotted oracle_program), or null: a mock or other oracle program,
 * under which perps-core trusts only the pinned account
 * (oracle.rs read_order_update).
 */
export function receiverSet(oracleProgram: PublicKey): ReceiverSet | null {
  for (const [name, p] of Object.entries(PYTH_PROGRAM_SETS)) {
    if (p.receiver === oracleProgram.toBase58()) {
      return { name: name as PythProgramSet, receiver: new PublicKey(p.receiver), pushOracle: new PublicKey(p.pushOracle), wormhole: new PublicKey(p.wormhole) };
    }
  }
  return null;
}
