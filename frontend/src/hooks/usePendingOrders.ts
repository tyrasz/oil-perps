import { useEffect, useMemo, useRef } from 'react';
import { PublicKey } from '@solana/web3.js';
import { EventParser } from '@anchor-lang/core';
import { usePerpsProgram } from './usePerpsProgram';
import { clusterUnixTime } from '../utils/fundingCrank';
import { fetchOrderOutcome } from '../utils/transaction';
import { commodityForMarket } from '../utils/pda';
import { big } from '../utils/pool';
import { ORDER_POLL_MS, orderKindName, pendingPhase, type OrderKindName, type OrderOutcome } from '../utils/orders';
import { isLive, useOrderStore, type TrackedOrder } from '../stores/orderStore';

/** How often the owner's PendingOrder accounts are listed (finds orders after a reload, or committed elsewhere). */
const DISCOVERY_MS = 30_000;
/** Polls after an order account vanished with no outcome found before it is marked resolved without one. */
const OUTCOME_ATTEMPTS = 10;

type Int = { toString(): string } | number | bigint;

/** A PendingOrder as Anchor decodes it (camelCase; u64 as BN, keys as PublicKey, enums as `{ variant: {} }`). */
export interface RawPendingOrder {
  owner: { toBase58(): string };
  market: { toBase58(): string };
  kind: Record<string, unknown>;
  side: Record<string, unknown>;
  nonce: Int;
  size: Int;
  position: { toBase58(): string };
  acceptablePrice: Int;
  maxCollateral: Int;
  reserved: Int;
  keeperFee: Int;
  committedAt: Int;
  targetTime: Int;
  execDeadline: Int;
}

const KIND_BY_VARIANT: Record<string, OrderKindName> = { open: 'open', close: 'close', lpDeposit: 'lpDeposit', lpWithdraw: 'lpWithdraw' };

/** A tracked order from its account (found by discovery, or read back after the commit). */
export function trackedFromAccount(address: string, a: RawPendingOrder, nowMs: number, extra: Partial<TrackedOrder> = {}): TrackedOrder {
  const variant = Object.keys(a.kind ?? {})[0] ?? 'open';
  const kind = KIND_BY_VARIANT[variant] ?? orderKindName(Number(variant)) ?? 'open';
  const market = a.market.toBase58();
  return {
    address,
    owner: a.owner.toBase58(),
    market,
    commodity: commodityForMarket(market) ?? 'UNKNOWN',
    kind,
    position: a.position.toBase58(),
    nonce: big(a.nonce).toString(),
    isLong: kind === 'open' || kind === 'close' ? 'long' in (a.side ?? {}) : undefined,
    size: big(a.size),
    acceptablePrice: big(a.acceptablePrice),
    maxCollateral: big(a.maxCollateral),
    reserved: big(a.reserved),
    keeperFee: big(a.keeperFee),
    committedAt: Number(big(a.committedAt)),
    targetTime: Number(big(a.targetTime)),
    execDeadline: Number(big(a.execDeadline)),
    submittedAtMs: nowMs,
    phase: 'committed',
    ...extra,
  };
}

export interface OrderPollDeps {
  /** Whether each order account still exists, in order. */
  exists: (addresses: string[]) => Promise<boolean[]>;
  /** Cluster unix time (the Clock sysvar); null falls back to the browser clock. */
  clusterNow: () => Promise<number | null>;
  /** The outcome of an order whose account is gone, from its closing transaction; null if not found yet. */
  outcome: (o: TrackedOrder) => Promise<OrderOutcome | null>;
  /** When no transaction says (pruned history): whether an open's Position now exists, as a hint. */
  positionOpen?: (o: TrackedOrder) => Promise<boolean | null>;
  nowMs: () => number;
}

/**
 * One poll of the live orders: still on chain, an order is `committed`,
 * `awaitingKeeper` 30 s after its commit, or `expired` once the cluster clock reaches
 * its deadline (cancellable by anyone, the owner included); gone, it is
 * resolved from its closing transaction's event. `misses` counts polls an
 * order has been gone with no outcome found; after OUTCOME_ATTEMPTS it is
 * resolved without one.
 */
export async function pollOrdersOnce(deps: OrderPollDeps, misses: Map<string, number> = new Map()): Promise<void> {
  const store = useOrderStore.getState();
  const live = Object.values(store.orders).filter((o) => isLive(o) && o.phase !== 'signing');
  if (live.length === 0) return;
  const [present, chainNow] = await Promise.all([deps.exists(live.map((o) => o.address)), deps.clusterNow()]);
  const nowMs = deps.nowMs();
  const now = chainNow ?? Math.floor(nowMs / 1000);
  await Promise.all(
    live.map(async (o, i) => {
      if (present[i]) {
        useOrderStore.getState().setPhase(o.address, pendingPhase(now, o.committedAt, o.execDeadline));
        return;
      }
      const outcome = await deps.outcome(o).catch(() => null);
      if (outcome) {
        misses.delete(o.address);
        useOrderStore.getState().resolve(o.address, outcome);
        return;
      }
      const n = (misses.get(o.address) ?? 0) + 1;
      misses.set(o.address, n);
      if (n >= OUTCOME_ATTEMPTS) {
        const filled = o.kind === 'open' && deps.positionOpen ? await deps.positionOpen(o).catch(() => null) : null;
        misses.delete(o.address);
        useOrderStore.getState().resolve(o.address, { outcome: 'resolved', kind: o.kind, filled });
      }
    })
  );
}

/**
 * Tracks the connected wallet's delayed orders (docs/lp-pool.md D57). Lists
 * its PendingOrder accounts (owner memcmp at offset 8) on connect and every
 * 30 s, so orders survive a reload, and polls the live ones about every
 * second against the cluster clock until each is resolved. Mounted once
 * (App); components read `useOrderStore`.
 */
export function usePendingOrders() {
  const { program, publicKey } = usePerpsProgram();
  const parser = useMemo(() => (program ? new EventParser(program.programId, program.coder) : null), [program]);
  const misses = useRef(new Map<string, number>());

  // A new wallet starts from its own orders
  useEffect(() => {
    useOrderStore.getState().reset();
    misses.current.clear();
  }, [publicKey]);

  useEffect(() => {
    if (!program || !publicKey) return;
    let stopped = false;
    const discover = async () => {
      try {
        const all = (await program.account.pendingOrder.all([{ memcmp: { offset: 8, bytes: publicKey.toBase58() } }])) as unknown as {
          publicKey: PublicKey;
          account: RawPendingOrder;
        }[];
        if (stopped) return;
        for (const { publicKey: address, account } of all) {
          useOrderStore.getState().track(trackedFromAccount(address.toBase58(), account, Date.now()));
        }
      } catch (err) {
        console.warn('Failed to list pending orders:', err);
      }
    };
    discover();
    const id = setInterval(discover, DISCOVERY_MS);
    return () => {
      stopped = true;
      clearInterval(id);
    };
  }, [program, publicKey]);

  useEffect(() => {
    if (!program || !parser) return;
    const connection = program.provider.connection;
    const deps: OrderPollDeps = {
      exists: async (addresses) => {
        const infos = await connection.getMultipleAccountsInfo(addresses.map((a) => new PublicKey(a)));
        return infos.map((i) => !!i && i.data.length > 0);
      },
      clusterNow: () => clusterUnixTime(connection),
      outcome: (o) => fetchOrderOutcome(connection, new PublicKey(o.address), parser),
      positionOpen: async (o) => {
        const p = (await program.account.position.fetchNullable(new PublicKey(o.position))) as { status?: Record<string, unknown> } | null;
        return p ? 'open' in (p.status ?? {}) : false;
      },
      nowMs: () => Date.now(),
    };
    let busy = false;
    const id = setInterval(async () => {
      if (busy) return;
      busy = true;
      try {
        await pollOrdersOnce(deps, misses.current);
      } catch (err) {
        console.warn('Order poll failed:', err);
      } finally {
        busy = false;
      }
    }, ORDER_POLL_MS);
    return () => clearInterval(id);
  }, [program, parser]);
}
