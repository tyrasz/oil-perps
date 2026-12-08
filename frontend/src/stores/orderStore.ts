// The owner's delayed orders (docs/lp-pool.md D57), shared by the order
// entry, the positions table, the LP vault and the TP/SL monitor. An order
// is tracked from its commit (or, after a reload, from its PendingOrder
// account) until the outcome its closing transaction reports: filled, not
// filled with a reason, or cancelled. hooks/usePendingOrders.ts discovers
// and polls them; nothing here talks to the chain.

import { create } from 'zustand';
import type { OrderKindName, OrderOutcome, OrderPhase } from '../utils/orders';

export interface TrackedOrder {
  /** The PendingOrder address. */
  address: string;
  owner: string;
  market: string;
  commodity: string;
  kind: OrderKindName;
  /** The Position the order opens or closes, or the LpPosition of an LP order. */
  position: string;
  nonce: string;
  isLong?: boolean;
  /** Contracts (opens and closes), the amount (LP deposits) or shares (LP claims), 6 dp. */
  size: bigint;
  acceptablePrice: bigint;
  maxCollateral: bigint;
  /** Moved from the free balance into `reserved_collateral` at commit; back (less any keeper fee) at the outcome. */
  reserved: bigint;
  keeperFee: bigint;
  /** Cluster clock at commit (t_c). */
  committedAt: number;
  targetTime: number;
  execDeadline: number;
  /** Browser time the commit was sent (or the order found), for ordering the lists. */
  submittedAtMs: number;
  phase: OrderPhase;
  outcome?: OrderOutcome;
  /** The commit transaction. */
  signature?: string;
  /** The TP/SL trigger that committed this close. */
  triggerId?: string;
}

interface OrderStoreState {
  orders: Record<string, TrackedOrder>;
  /**
   * Add an order, or refresh one already tracked: a resolved one keeps its
   * outcome, and a live one keeps the phase the poll gave it (discovery
   * re-reads every live account, always as `committed`).
   */
  track: (order: TrackedOrder) => void;
  setPhase: (address: string, phase: OrderPhase) => void;
  resolve: (address: string, outcome: OrderOutcome) => void;
  dismiss: (address: string) => void;
  /** Forget everything (wallet change). */
  reset: () => void;
}

export const useOrderStore = create<OrderStoreState>((set) => ({
  orders: {},
  track: (order) =>
    set((s) => {
      const prev = s.orders[order.address];
      if (prev?.phase === 'resolved') return s;
      // Keep what the commit knew (its signature, trigger and send time) and
      // the phase the poll has moved it to since (awaitingKeeper, expired)
      const merged = prev
        ? {
            ...prev,
            ...order,
            signature: prev.signature ?? order.signature,
            triggerId: prev.triggerId ?? order.triggerId,
            submittedAtMs: Math.min(prev.submittedAtMs, order.submittedAtMs),
            phase: prev.phase === 'signing' || prev.phase === 'failed' ? order.phase : prev.phase,
          }
        : order;
      return { orders: { ...s.orders, [order.address]: merged } };
    }),
  setPhase: (address, phase) =>
    set((s) => {
      const o = s.orders[address];
      if (!o || o.phase === phase || o.phase === 'resolved') return s;
      return { orders: { ...s.orders, [address]: { ...o, phase } } };
    }),
  resolve: (address, outcome) =>
    set((s) => {
      const o = s.orders[address];
      if (!o) return s;
      return { orders: { ...s.orders, [address]: { ...o, phase: 'resolved', outcome } } };
    }),
  dismiss: (address) =>
    set((s) => {
      const rest = { ...s.orders };
      delete rest[address];
      return { orders: rest };
    }),
  reset: () => set({ orders: {} }),
}));

/** Orders still open on chain (committed, waiting, or expired and not yet cancelled). */
export const isLive = (o: TrackedOrder) => o.phase !== 'resolved' && o.phase !== 'failed';

export function liveOrders(orders: Record<string, TrackedOrder>, market?: string): TrackedOrder[] {
  return Object.values(orders)
    .filter((o) => isLive(o) && (market === undefined || o.market === market))
    .sort((a, b) => a.submittedAtMs - b.submittedAtMs);
}

/** The live close order on a position, if any: the position is close-pending. */
export function liveCloseFor(orders: Record<string, TrackedOrder>, position: string): TrackedOrder | undefined {
  return Object.values(orders).find((o) => isLive(o) && o.kind === 'close' && o.position === position);
}

/** Collateral held by the live orders, per market or in total. */
export function reservedIn(orders: Record<string, TrackedOrder>, market?: string): bigint {
  return liveOrders(orders, market).reduce((s, o) => s + o.reserved, 0n);
}
