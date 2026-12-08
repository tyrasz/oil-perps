// @vitest-environment node
// web3.js address derivation fails under jsdom (mixed Buffer/Uint8Array realms).
import { describe, it, expect, beforeEach } from 'vitest';
import { PublicKey } from '@solana/web3.js';
import { BN, EventParser, Program, type AnchorProvider } from '@anchor-lang/core';
import perpsCoreIdl from '../idl/perps_core.json';
import type { PerpsCore } from '../idl/perps_core';
import { PERPS_CORE_PROGRAM_ID } from '../config/program';
import { SECTIONS, evaluate, marketOf, orderVectors, poolOf } from '../test/orderVectors';
import { errorCode, errorName, explainOrderOutcome } from './errors';
import { fetchOrderOutcome, parseProgramEvents } from './transaction';
import {
  AWAITING_KEEPER_SECS,
  ORDER_BAND_BPS,
  defaultMaxCollateral,
  outcomeFromEvents,
  paramsForOrder,
  pendingPhase,
  worstFillPrice,
  type OrderOutcome,
} from './orders';
import { acceptablePrice, houseQuote } from './pool';
import { pollOrdersOnce, trackedFromAccount } from '../hooks/usePendingOrders';
import { liveCloseFor, reservedIn, useOrderStore, type TrackedOrder } from '../stores/orderStore';

const C6 = 1_000_000n;
const f = orderVectors;

describe('shared vectors (programs/perps-core/tests/order_vectors.rs checks the same file)', () => {
  it('cover every section', () => {
    for (const s of SECTIONS) expect((f[s] as unknown[]).length, s).toBeGreaterThan(0);
  });

  for (const section of SECTIONS) {
    it(`match ${section}`, () => {
      for (const c of f[section] as ({ name: string; expect: unknown } & Record<string, unknown>)[]) {
        expect(evaluate[section](c, f), `${section}: ${c.name}`).toEqual(c.expect);
      }
    });
  }

  it('pin the order PDA the program pins (state/order.rs order_and_position_seeds)', () => {
    const first = (f.pdas as { nonce: string; expect: { order: string; position: string } }[])[0];
    expect(first.nonce).toBe('1');
    expect(first.expect).toEqual({ order: '6PRXrpvS1xxEYcW6EpgNAqBa2rt3C1hPfM8R3ahhbSi3', position: 'HDV5FU1bdGwjYRbdZmNv89npf6wrvinSYtbGkFecYzSs' });
  });
});

describe('defaults', () => {
  const m = marketOf(f);
  const pool = poolOf(f);
  const T = 1_794_416_400;

  it('never trip the band: the default worst price and max collateral pass the commit', () => {
    for (const isLong of [true, false]) {
      const q = houseQuote(m, pool, isLong, 100n * C6, 10_000n, 75n * C6, T + 3);
      expect(q.ok).toBe(true);
      if (!q.ok) return;
      const a = acceptablePrice(isLong, q.value.exec, 50);
      const maxc = defaultMaxCollateral(m, pool, 100n * C6, 10_000n, worstFillPrice(isLong, q.value.exec, a, 50), T + 3, T + 48)!;
      // Within 1% of the pinned price, far inside the 10% band
      const off = ((a > 75n * C6 ? a - 75n * C6 : 75n * C6 - a) * 10_000n) / (75n * C6);
      expect(off < ORDER_BAND_BPS / 10n).toBe(true);
      const r = evaluate.commitOpen(
        { isLong, size: (100n * C6).toString(), leverage: 10_000, acceptablePrice: a.toString(), maxCollateral: maxc.toString(), pc: T - 2, tc: T, mark: (75n * C6).toString() },
        f
      ) as Record<string, unknown>;
      expect(r.error, `${isLong ? 'long' : 'short'}`).toBeUndefined();
    }
  });

  it("cover a short's fill above the quote by the slippage", () => {
    const worst = worstFillPrice(false, 75n * C6, 74_625_000n, 50);
    expect(worst).toBe(75_375_000n);
    expect(worstFillPrice(true, 75n * C6, 75_375_000n, 50)).toBe(75_375_000n);
  });

  it('follow the params rule: a due proposal applies, one due before the deadline refuses', () => {
    expect(paramsForOrder({ pendingParamsAt: 0n }, T, T + 48)).toBe('none');
    expect(paramsForOrder({ pendingParamsAt: BigInt(T) }, T, T + 48)).toBe('apply');
    expect(paramsForOrder({ pendingParamsAt: BigInt(T + 47) }, T, T + 48)).toBe('PoolParamsChangePending');
    expect(paramsForOrder({ pendingParamsAt: BigInt(T + 48) }, T, T + 48)).toBe('none');
  });
});

describe('order phases', () => {
  it('waits, then awaits a keeper 30 s after the commit, then expires at the deadline, all on the cluster clock', () => {
    // Committed at 100, deadline 148
    expect(pendingPhase(101, 100, 148)).toBe('committed');
    expect(pendingPhase(100 + AWAITING_KEEPER_SECS - 1, 100, 148)).toBe('committed');
    expect(pendingPhase(100 + AWAITING_KEEPER_SECS, 100, 148)).toBe('awaitingKeeper');
    expect(pendingPhase(147, 100, 148)).toBe('awaitingKeeper');
    // The deadline makes it cancellable
    expect(pendingPhase(148, 100, 148)).toBe('expired');
    expect(pendingPhase(105, 100, 105)).toBe('expired');
  });
});

// --- Outcomes from real event logs ------------------------------------------

const IDL = { ...perpsCoreIdl, address: PERPS_CORE_PROGRAM_ID.toBase58() } as PerpsCore;
const program = new Program<PerpsCore>(IDL, { connection: {} } as unknown as AnchorProvider);
const parser = new EventParser(program.programId, program.coder);
const PID = PERPS_CORE_PROGRAM_ID.toBase58();

/** "Program data:" for an event, as emit! logs it: its discriminator, then its Borsh fields. */
function eventLog(name: string, data: Record<string, unknown>): string {
  const def = (perpsCoreIdl as { events: { name: string; discriminator: number[] }[] }).events.find((e) => e.name === name)!;
  // Anchor's coder camelCases the IDL's type names
  const body = program.coder.types.encode(name.charAt(0).toLowerCase() + name.slice(1), data);
  return `Program data: ${Buffer.concat([Buffer.from(def.discriminator), body]).toString('base64')}`;
}
const txLogs = (...lines: string[]) => [`Program ${PID} invoke [1]`, 'Program log: Instruction: ExecuteOrder', ...lines, `Program ${PID} success`];

const ORDER = new PublicKey('6PRXrpvS1xxEYcW6EpgNAqBa2rt3C1hPfM8R3ahhbSi3');
const POSITION = new PublicKey('HDV5FU1bdGwjYRbdZmNv89npf6wrvinSYtbGkFecYzSs');
const OWNER = new PublicKey('11111111111111111111111111111112');
const MARKET = new PublicKey('6Chy7k9ArMFQamqogr5jsYVoRTbnP9TaCxvDqRV6ntD9');
const base = { order: ORDER, owner: OWNER, market: MARKET, position: POSITION, nonce: new BN(1), executor: OWNER };

const executed = (kind: number) =>
  eventLog('OrderExecuted', {
    ...base,
    kind,
    targetTime: new BN(1_000),
    publishTime: new BN(1_001),
    prevPublishTime: new BN(999),
    oraclePrice: new BN(75_000_000),
    conf: new BN(10_000),
    fillPrice: new BN(75_000_000),
    execPrice: new BN(75_100_000),
    keeperFee: new BN(100_000),
    refund: new BN(4_000_000),
  });

describe('outcomes from the closing transaction', () => {
  it('reads a fill', () => {
    const o = outcomeFromEvents(parseProgramEvents(txLogs(executed(0)), parser), ORDER.toBase58(), errorName)!;
    expect(o).toMatchObject({ outcome: 'filled', kind: 'open', execPrice: 75_100_000n, keeperFee: 100_000n, refund: 4_000_000n, publishTime: 1_001 });
    expect(explainOrderOutcome(o)).toBe('Filled at $75.10. Keeper fee $0.10. $4.00 of the reserve came back to your balance.');
  });

  it("reads a close's payout from PositionClosed in the same transaction", () => {
    const closed = eventLog('PositionClosed', {
      position: POSITION,
      owner: OWNER,
      mark: new BN(80_000_000),
      execPrice: new BN(79_900_000),
      pnl: new BN(490_000_000),
      funding: new BN(0),
      solvencyHc: new BN(0),
      badDebtHc: new BN(0),
      fee: new BN(3_750_000),
      referralPaid: new BN(0),
      payout: new BN(1_236_250_000),
      deficit: new BN(0),
      settledClose: false,
    });
    const o = outcomeFromEvents(parseProgramEvents(txLogs(closed, executed(1)), parser), ORDER.toBase58(), errorName)!;
    expect(o).toMatchObject({ outcome: 'filled', kind: 'close', payout: 1_236_250_000n });
    expect(explainOrderOutcome(o)).toBe('Closed at $75.10; $1,236.15 credited to your collateral balance. Keeper fee $0.10.');
  });

  it('reads a miss with its reason and whether the fee was charged', () => {
    const missed = (reason: string, traderCaused: boolean, keeperFee: number) =>
      eventLog('OrderNotFilled', {
        ...base,
        kind: 0,
        reason: errorCode(reason)!,
        traderCaused,
        targetTime: new BN(1_000),
        publishTime: new BN(1_002),
        oraclePrice: new BN(76_000_000),
        execPrice: new BN(76_200_000),
        keeperFee: new BN(keeperFee),
        refund: new BN(803_775_000),
      });
    const price = outcomeFromEvents(parseProgramEvents(txLogs(missed('SlippageExceeded', true, 100_000)), parser), ORDER.toBase58(), errorName)!;
    expect(price).toMatchObject({ outcome: 'notFilled', reason: 'SlippageExceeded', traderCaused: true, keeperFee: 100_000n });
    expect(explainOrderOutcome(price)).toBe(
      'Not filled: the price at the fill time ($76.20) was past your worst price. Keeper fee $0.10 charged; the rest of the reserve came back.'
    );
    const freeze = outcomeFromEvents(parseProgramEvents(txLogs(missed('PoolAdlPending', false, 0)), parser), ORDER.toBase58(), errorName)!;
    expect(explainOrderOutcome(freeze)).toBe(
      'Not filled: the pool had bad debt awaiting auto-deleveraging at the fill time. No fee; the whole reserve came back.'
    );
  });

  it('reads a cancellation and ignores other orders', () => {
    const cancelled = eventLog('OrderCancelled', { ...base, kind: 1, by: OWNER, cause: 3, refund: new BN(100_000) });
    const events = parseProgramEvents(txLogs(cancelled), parser);
    const o = outcomeFromEvents(events, ORDER.toBase58(), errorName)!;
    expect(o).toEqual({ outcome: 'cancelled', kind: 'close', cause: 'positionGone', refund: 100_000n });
    expect(explainOrderOutcome(o)).toMatch(/^Cancelled: the position was liquidated, deleveraged or closed before the close executed\. The whole reserve \(\$0\.10\) came back, no fee\.$/);
    expect(outcomeFromEvents(events, POSITION.toBase58(), errorName)).toBeNull();
    expect(parseProgramEvents(['not a log'], parser)).toEqual([]);
  });

  it('finds the outcome among the order address signatures', async () => {
    const connection = {
      getSignaturesForAddress: async () => [
        { signature: 'failed', err: { InstructionError: [0, 'x'] } },
        { signature: 'exec', err: null },
      ],
      getTransaction: async (sig: string) => (sig === 'exec' ? { meta: { logMessages: txLogs(executed(0)) } } : null),
    };
    const o = await fetchOrderOutcome(connection as never, ORDER, parser);
    expect(o).toMatchObject({ outcome: 'filled', signature: 'exec' });
  });
});

// --- The store and the poller ------------------------------------------------

function tracked(over: Partial<TrackedOrder> = {}): TrackedOrder {
  return {
    address: ORDER.toBase58(),
    owner: OWNER.toBase58(),
    market: MARKET.toBase58(),
    commodity: 'OIL',
    kind: 'open',
    position: POSITION.toBase58(),
    nonce: '1',
    isLong: true,
    size: 100n * C6,
    acceptablePrice: 75_500_000n,
    maxCollateral: 800n * C6,
    reserved: 803_875_000n,
    keeperFee: 100_000n,
    committedAt: 1_000,
    targetTime: 1_003,
    execDeadline: 1_048,
    submittedAtMs: 5_000_000,
    phase: 'committed',
    ...over,
  };
}

describe('order store and poller', () => {
  beforeEach(() => useOrderStore.getState().reset());

  const deps = (over: Partial<Parameters<typeof pollOrdersOnce>[0]> = {}) => ({
    exists: async (a: string[]) => a.map(() => true),
    clusterNow: async () => 1_010,
    outcome: async () => null,
    nowMs: () => 5_000_000 + 1_000,
    ...over,
  });

  it('marks a live order awaiting a keeper 30 s after its commit, and expired at the deadline (cluster clock)', async () => {
    useOrderStore.getState().track(tracked());
    await pollOrdersOnce(deps());
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('committed');
    await pollOrdersOnce(deps({ clusterNow: async () => 1_029, nowMs: () => 5_000_000 + 40_000 }));
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('committed');
    await pollOrdersOnce(deps({ clusterNow: async () => 1_030 }));
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('awaitingKeeper');
    await pollOrdersOnce(deps({ clusterNow: async () => 1_048 }));
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('expired');
  });

  it('resolves a vanished order from its outcome, and gives up after repeated misses', async () => {
    useOrderStore.getState().track(tracked());
    const outcome: OrderOutcome = { outcome: 'cancelled', kind: 'open', cause: 'expired', refund: 803_875_000n };
    await pollOrdersOnce(deps({ exists: async () => [false], outcome: async () => outcome }));
    expect(useOrderStore.getState().orders[ORDER.toBase58()]).toMatchObject({ phase: 'resolved', outcome });
    // Tracking it again (a late discovery) keeps the outcome
    useOrderStore.getState().track(tracked());
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('resolved');

    useOrderStore.getState().reset();
    useOrderStore.getState().track(tracked());
    const misses = new Map<string, number>();
    for (let i = 0; i < 9; i++) await pollOrdersOnce(deps({ exists: async () => [false] }), misses);
    expect(useOrderStore.getState().orders[ORDER.toBase58()].phase).toBe('committed');
    await pollOrdersOnce(deps({ exists: async () => [false], positionOpen: async () => true }), misses);
    expect(useOrderStore.getState().orders[ORDER.toBase58()].outcome).toEqual({ outcome: 'resolved', kind: 'open', filled: true });
  });

  it('rediscovers an order from its account after a reload', () => {
    const raw = {
      owner: OWNER,
      market: MARKET,
      kind: { close: {} },
      side: { short: {} },
      nonce: new BN(7),
      size: new BN(5_000_000),
      position: POSITION,
      acceptablePrice: new BN(76_000_000),
      maxCollateral: new BN(0),
      reserved: new BN(100_000),
      keeperFee: new BN(100_000),
      committedAt: new BN(1_000),
      targetTime: new BN(1_003),
      execDeadline: new BN(1_048),
    };
    const o = trackedFromAccount(ORDER.toBase58(), raw, 42);
    expect(o).toMatchObject({ kind: 'close', isLong: false, nonce: '7', size: 5_000_000n, reserved: 100_000n, targetTime: 1_003, execDeadline: 1_048, commodity: 'OIL' });
    useOrderStore.getState().track(o);
    const orders = useOrderStore.getState().orders;
    expect(liveCloseFor(orders, POSITION.toBase58())?.address).toBe(ORDER.toBase58());
    expect(reservedIn(orders, MARKET.toBase58())).toBe(100_000n);
    useOrderStore.getState().resolve(ORDER.toBase58(), { outcome: 'filled', kind: 'close', fillPrice: 1n, execPrice: 1n, publishTime: 1, keeperFee: 0n, refund: 0n });
    expect(liveCloseFor(useOrderStore.getState().orders, POSITION.toBase58())).toBeUndefined();
  });
});
