// Order executor (docs/pusher.md#executor; docs/lp-pool.md D57 (7)): fills
// every pending delayed order at the one Pyth update its rule allows, or
// cancels it once nobody can.
//
//   EXECUTOR_KEYPAIR=~/executor.json RPC_URLS=https://a,https://b \
//     PYTH_API_KEY=... npm run execute [-- --dry-run] [--once]
//
// Per order, on the cluster clock (the Clock sysvar, never wall time):
//   1. Price-free cases go straight to cancel_expired (cancel_expired_lp for
//      LP orders), with no update posted: the deadline has passed; the
//      market is settled; an open or LP deposit on a market paused since
//      its commit; a close whose position it no longer closes; an LP claim
//      whose request it no longer claims.
//   2. From t* (t* + FETCH_DELAY_SECS for Hermes), the qualifying update:
//      prev_publish_time < t* <= publish_time <= t* + W, W the order's own
//      window (src/qualify.ts). If the market's pinned account already holds
//      it, execute with that account and post nothing. Otherwise (or once
//      that failed other than by a clock race), on a Pyth Receiver market
//      (the Receiver is the order's snapshotted oracle_program), fetch it
//      from Hermes and post it, Full verification only:
//        tx1: create, init, write and verify the encoded VAA;
//        tx2: post_update into an ephemeral account, execute_order (or
//             execute_lp_order), reclaim_rent and close_encoded_vaa.
//      A non-Receiver (mock) market trusts only its pinned account
//      (oracle.rs read_order_update): there the executor waits for the
//      pinned account to qualify, as on localnet.
//   3. No update in [t*, t* + W] (a break, a halt): nothing can fill; cancel
//      at exec_deadline. A failed attempt is retried until EXEC_MARGIN_SECS
//      before the deadline, then the order is cancelled at the deadline.
// Another executor, the owner or the keeper may resolve an order first: an
// order account found gone is `alreadyHandled`, never an error. An order
// never read yet must be missing from MISSING_READS reads in a row first (a
// lagging RPC), and an order this executor did not act on is restarted by
// any sweep that still lists it.
//
// Also, every SWEEP_MS: due feed rotations (apply_oracle_feed) and pool
// params (apply_pool_params), both permissionless once due, since every
// commit is refused while one is due before its deadline (OracleChangePending,
// PoolParamsChangePending) and nothing else applies them; and stranded
// encoded-VAA and price-update accounts this key left open are closed.
//
// The keeper fee (D57 (5)) is credited to the executor's own UserAccount in
// each market, created on first use (CREATE_FEE_ACCOUNTS); withdrawing it is
// withdraw_collateral, by hand. Output: one JSON object per line
// (src/log.ts); /health and /metrics on METRICS_HOST:METRICS_PORT.
// Exit codes: 0 stopped, 1 fatal, 2 configuration, 3 Hermes refused the key.
import { Wallet } from '@coral-xyz/anchor';
import { PythSolanaReceiver } from '@pythnetwork/pyth-solana-receiver';
import {
  ComputeBudgetProgram,
  Keypair,
  PublicKey,
  SYSVAR_CLOCK_PUBKEY,
  TransactionMessage,
  VersionedTransaction,
  type AddressLookupTableAccount,
  type Signer,
  type TransactionInstruction,
} from '@solana/web3.js';
import { PRICE_UPDATE_V2_DISCRIMINATOR, parsePriceUpdateV2, sameFeedId } from '../../../frontend/src/utils/oracleAccount';
import { defaultKeypairFile, list, loadKeypair, num, type FeeConfig } from './config';
import { HermesAuthError, HermesPool } from './hermes';
import { errMsg, log } from './log';
import { Registry, serve } from './metrics';
import { ClusterClock, OrderWatcher, readClock, receiverSet, type ReceiverSet, type SeenOrder } from './orders';
import {
  CANCEL_CAUSE_NAMES,
  LP_POOL_DISCRIMINATOR,
  MARKET_DISCRIMINATOR,
  ORDER_KIND,
  ORDER_KIND_NAMES,
  PERPS_CORE_PROGRAM_ID,
  applyOracleFeedIx,
  applyPoolParamsIx,
  cancelIx,
  claimLive,
  decodeLpPool,
  decodeLpPosition,
  decodeMarket,
  decodePendingOrder,
  decodePosition,
  executeIx,
  initializeUserIx,
  isLpOrder,
  isPendingOrder,
  orderOutcomes,
  orderWindowSecs,
  pauseCancels,
  stillCloses,
  userAccountAddress,
  type CancelCause,
  type LpPositionView,
  type MarketView,
  type OrderOutcome,
  type OrderRef,
  type PendingOrderView,
  type PositionView,
} from './perps';
import { priorityFee } from './policy';
import { findQualifying, type SignedFeedUpdate, type UpdateSource } from './qualify';
import { AlreadyHandled, DeadlinePassed, Rpcs, errorText, programErrors, sendInOrder, type Sent } from './rpc';
import { inOrderWindow } from './timing';
import * as bs58 from '@coral-xyz/anchor/dist/cjs/utils/bytes/bs58';

// --- Program errors the executor acts on (errors.rs; pinned by the self-test) --

/** Anchor's AccountNotInitialized: the order (or its position) account is gone, so someone resolved it. */
export const ERR_ACCOUNT_NOT_INITIALIZED = 3012;
export const ERR_ORDER_NOT_READY = 6097;
export const ERR_PAST_EXEC_DEADLINE = 6098;
export const ERR_BEFORE_EXEC_DEADLINE = 6099;
export const ERR_PRICE_OUTSIDE_ORDER_WINDOW = 6100;

/**
 * Compute budgets of the order instructions, before CU_MARGIN
 * (docs/pusher.md#transaction-plan-and-costs). Measured on SBF: execute_order
 * up to 107,850 (the sim's stress runs; 95,416 for an open fill on a market
 * with CME hours, skew params and a keeper fee), execute_lp_order up to
 * 84,729; cancels about 16k. The self-test pins each budget above its
 * measured maximum, even at CU_MARGIN 1.
 */
export const EXECUTE_ORDER_CU = 120_000;
export const EXECUTE_LP_ORDER_CU = 100_000;
export const CANCEL_CU = 30_000;
/** The Receiver's reclaim_rent and Wormhole's close_encoded_vaa (the SDK budgets the second at 1,500). */
export const RECLAIM_RENT_CU = 3_000;
/** The Solana transaction size limit. */
export const TX_LIMIT = 1_232;
/**
 * Snapshot reads that may miss an order the subscription or the sweep
 * reported before it counts as gone: a load-balanced RPC, or the next RPC
 * after a failover, can be a slot or two behind the one that reported it.
 */
export const MISSING_READS = 5;
/** RPC_URLS of a dry run when unset: a local validator, never a public cluster. */
export const DRY_RUN_RPC_URL = 'http://127.0.0.1:8899';

const b = (k: PublicKey) => k.toBase58();

// --- Configuration --------------------------------------------------------------

export interface ExecutorConfig {
  program: PublicKey;
  rpcUrls: string[];
  /** websocket endpoint of the first RPC (WS_URL), for the order subscription */
  wsUrl?: string;
  sendOnlyUrls: string[];
  hermesUrls: string[];
  /** optional: a keyless relay (src/relay.ts) needs none */
  apiKey: string;
  keypairFile: string;
  lookupTables: PublicKey[];
  fee: FeeConfig;
  cuMargin: number;
  sweepMs: number;
  fetchDelaySecs: number;
  retryMs: number;
  marginSecs: number;
  maxPosts: number;
  sendCommitment: 'processed' | 'confirmed';
  createFeeAccounts: boolean;
  applyDue: boolean;
  strandedSweepMs: number;
  minBalanceSol: number;
  metricsHost: string;
  metricsPort: number;
  /** EXECUTOR_MARKETS: only these markets' orders (null: every market of the program) */
  markets: Set<string> | null;
  dryRun: boolean;
  once: boolean;
}

const key = (name: string, v: string) => {
  try {
    return new PublicKey(v);
  } catch {
    throw new Error(`${name} is not a public key: ${v}`);
  }
};

export function loadExecutorConfig(argv: string[], env: NodeJS.ProcessEnv = process.env): ExecutorConfig {
  const dryRun = argv.includes('--dry-run');
  if (!dryRun && !env.EXECUTOR_KEYPAIR) throw new Error('Set EXECUTOR_KEYPAIR to the executor\'s fee-payer keypair file (or use --dry-run)');
  // An executor that signs sends to the cluster it is told, never to a
  // default one; a dry run signs nothing and reads a local validator unless told
  if (!dryRun && !env.RPC_URLS?.trim()) throw new Error('Set RPC_URLS to the cluster the executor sends to (a dry run defaults to a local validator)');
  const rpcUrls = list(env.RPC_URLS, [DRY_RUN_RPC_URL]);
  if (!rpcUrls.length) throw new Error('RPC_URLS is empty');
  const hermesUrls = list(env.HERMES_URLS ?? env.HERMES_URL, ['https://hermes.pyth.network']);
  if (!hermesUrls.length) throw new Error('HERMES_URLS is empty');
  const fixed = env.PRIORITY_FEE !== undefined && env.PRIORITY_FEE !== '' ? num(env, 'PRIORITY_FEE', 0) : null;
  const fee: FeeConfig = { fixed, min: num(env, 'PRIORITY_FEE_MIN', 1_000), max: num(env, 'PRIORITY_FEE_MAX', 200_000), percentile: num(env, 'PRIORITY_FEE_PERCENTILE', 75) };
  if (fee.min < 0 || fee.max < fee.min) throw new Error(`priority fee bounds [${fee.min}, ${fee.max}] are not a range`);
  if (fixed !== null && fixed > fee.max) throw new Error(`PRIORITY_FEE ${fixed} is above PRIORITY_FEE_MAX ${fee.max}`);
  const cuMargin = num(env, 'CU_MARGIN', 1.3);
  if (cuMargin < 1 || cuMargin > 3) throw new Error(`CU_MARGIN ${cuMargin}: must be in [1, 3]`);
  const sweepMs = num(env, 'SWEEP_MS', 30_000);
  if (sweepMs < 1_000 || sweepMs > 300_000) throw new Error(`SWEEP_MS ${sweepMs}: must be in [1000, 300000]`);
  const fetchDelaySecs = num(env, 'FETCH_DELAY_SECS', 1);
  if (fetchDelaySecs < 0 || fetchDelaySecs > 10) throw new Error(`FETCH_DELAY_SECS ${fetchDelaySecs}: must be in [0, 10]`);
  const marginSecs = num(env, 'EXEC_MARGIN_SECS', 2);
  if (marginSecs < 0 || marginSecs > 15) throw new Error(`EXEC_MARGIN_SECS ${marginSecs}: must be in [0, 15]`);
  const sendCommitment = env.SEND_COMMITMENT ?? 'confirmed';
  if (sendCommitment !== 'confirmed' && sendCommitment !== 'processed') throw new Error(`SEND_COMMITMENT ${sendCommitment}: confirmed or processed`);
  const flag = (name: string, fallback: boolean) => {
    const v = env[name];
    if (v === undefined || v === '') return fallback;
    if (v === '1' || v === 'true') return true;
    if (v === '0' || v === 'false') return false;
    throw new Error(`${name} is not 0 or 1: ${v}`);
  };
  const markets = env.EXECUTOR_MARKETS ? new Set(list(env.EXECUTOR_MARKETS).map((m) => key('EXECUTOR_MARKETS', m).toBase58())) : null;
  return {
    program: env.PERPS_PROGRAM_ID ? key('PERPS_PROGRAM_ID', env.PERPS_PROGRAM_ID) : PERPS_CORE_PROGRAM_ID,
    rpcUrls,
    wsUrl: env.WS_URL || undefined,
    sendOnlyUrls: list(env.JITO_URL),
    hermesUrls,
    apiKey: env.PYTH_API_KEY ?? '',
    keypairFile: env.EXECUTOR_KEYPAIR ?? defaultKeypairFile(env),
    lookupTables: list(env.LOOKUP_TABLES).map((t) => key('LOOKUP_TABLES', t)),
    fee,
    cuMargin,
    sweepMs,
    fetchDelaySecs,
    retryMs: num(env, 'RETRY_MS', 1_000),
    marginSecs,
    maxPosts: num(env, 'MAX_POSTS', 5),
    sendCommitment,
    createFeeAccounts: flag('CREATE_FEE_ACCOUNTS', true),
    applyDue: flag('APPLY_DUE', true),
    strandedSweepMs: num(env, 'STRANDED_SWEEP_MS', 60_000),
    minBalanceSol: num(env, 'MIN_BALANCE_SOL', 0.5),
    metricsHost: env.METRICS_HOST ?? '127.0.0.1',
    metricsPort: num(env, 'METRICS_PORT', 9466),
    markets,
    dryRun,
    once: argv.includes('--once'),
  };
}

// --- Pyth program pairs ---------------------------------------------------------

// receiverSet lives with the order discovery, which the relay shares
export { receiverSet, type ReceiverSet } from './orders';

// --- The decision, free of I/O ----------------------------------------------------

/** What the executor read about an order in one getMultipleAccounts, with the cluster clock. */
export interface OrderSnapshot {
  /** null: the order account is gone (executed or cancelled by someone) */
  order: PendingOrderView | null;
  market: MarketView | null;
  /** a close order's position (null: missing) */
  position: PositionView | null;
  /** an LP claim's LpPosition (null: missing) */
  lpPosition: LpPositionView | null;
  /** the market's pinned feed account */
  pinned: { owner: PublicKey; data: Uint8Array } | null;
  /** the cluster clock */
  now: number;
}

export interface PlanOptions {
  /** seconds after t* before asking Hermes (FETCH_DELAY_SECS) */
  fetchDelaySecs: number;
  /** no post is started this close to exec_deadline (EXEC_MARGIN_SECS) */
  marginSecs: number;
  /** a search proved that no update can qualify (PastWindow): wait for the deadline */
  gaveUp?: boolean;
  /**
   * an execution with the pinned account failed for a reason a retry would
   * not cure (over budget, a refusal): on a Receiver market the update is
   * posted instead; elsewhere the pinned account is the only way
   */
  pinnedFailed?: boolean;
}

export type Plan =
  | { do: 'gone' }
  | { do: 'cancel'; cause: CancelCause }
  | { do: 'wait'; until: number; why: 'target' | 'hermesDelay' | 'margin' | 'pinnedNotYet' | 'pinnedUnusable' }
  | { do: 'executePinned' }
  | { do: 'fetch' }
  | { do: 'giveUp'; until: number; why: string }
  | { do: 'stuck'; why: string };

/** Whether the pinned account holds the order's qualifying update: the window check, or why it cannot. */
export function pinnedWindow(o: PendingOrderView, pinned: OrderSnapshot['pinned']) {
  if (!pinned) return { usable: false as const, why: 'missing' };
  if (!pinned.owner.equals(o.oracleProgram)) return { usable: false as const, why: `owned by ${pinned.owner.toBase58()}` };
  const p = parsePriceUpdateV2(pinned.data);
  if (!p.ok) return { usable: false as const, why: p.reason };
  if (!sameFeedId(p.update.feedId, o.feedId)) return { usable: false as const, why: 'another feed id' };
  const prev = Number(p.update.prevPublishTime);
  const publish = Number(p.update.publishTime);
  return { usable: true as const, prev, publish, check: inOrderWindow(prev, publish, o.targetTime, orderWindowSecs(o)) };
}

/**
 * What to do with an order now. The price-free causes come first, in
 * cancel_expired's order (expired, settled, then the kind's own), so an
 * order that could only be cancelled never costs a post; then readiness,
 * then the update.
 */
export function planOrder(s: OrderSnapshot, opts: PlanOptions): Plan {
  const o = s.order;
  if (!o) return { do: 'gone' };
  const m = s.market;
  if (!m) return { do: 'stuck', why: 'market account missing' };
  const now = s.now;
  if (now >= o.execDeadline) return { do: 'cancel', cause: 'expired' };
  if (m.settled) return { do: 'cancel', cause: 'settled' };
  switch (o.kind) {
    case ORDER_KIND.open:
    case ORDER_KIND.lpDeposit:
      if (pauseCancels(m, o.committedAt)) return { do: 'cancel', cause: 'paused' };
      break;
    case ORDER_KIND.close:
      if (!s.position) return { do: 'stuck', why: 'position account missing' };
      if (!stillCloses(o, s.position)) return { do: 'cancel', cause: 'positionGone' };
      break;
    case ORDER_KIND.lpWithdraw:
      if (!s.lpPosition) return { do: 'stuck', why: 'LP position account missing' };
      if (!claimLive(o, s.lpPosition)) return { do: 'cancel', cause: 'claimGone' };
      break;
    default:
      return { do: 'stuck', why: `unknown order kind ${o.kind}` };
  }
  if (opts.gaveUp) return { do: 'giveUp', until: o.execDeadline, why: 'no update can qualify' };
  if (now < o.targetTime) return { do: 'wait', until: o.targetTime, why: 'target' };
  // The pinned account may already hold the qualifying update: executing
  // with it posts nothing, so it is tried up to the deadline itself, unless
  // it failed already on a market where the update can be posted instead
  const pin = pinnedWindow(o, s.pinned);
  const receiver = receiverSet(o.oracleProgram) !== null;
  if (pin.usable && pin.check.ok && !(receiver && opts.pinnedFailed)) return { do: 'executePinned' };
  if (!receiver) {
    // Pinned only: wait for it to reach t*; once it has moved past the
    // qualifying update (or the first after t* is too late), nothing can fill
    if (!pin.usable) return { do: 'wait', until: now + 1, why: 'pinnedUnusable' };
    if (!pin.check.ok && pin.check.reason === 'BeforeTarget') return { do: 'wait', until: now + 1, why: 'pinnedNotYet' };
    return { do: 'giveUp', until: o.execDeadline, why: `pinned update ${pin.check.ok ? 'ok' : pin.check.reason}` };
  }
  // A post takes two transactions: none is started this close to the deadline
  if (now >= o.execDeadline - opts.marginSecs) return { do: 'wait', until: o.execDeadline, why: 'margin' };
  if (now < o.targetTime + opts.fetchDelaySecs) return { do: 'wait', until: o.targetTime + opts.fetchDelaySecs, why: 'hermesDelay' };
  return { do: 'fetch' };
}

// --- Transactions -------------------------------------------------------------------

/** The instructions posting one update with Pyth's SDK, split into the executor's two transactions. */
export interface PostPlan {
  /** create, init, write(s) and verify of the encoded VAA */
  tx1: TransactionInstruction[];
  tx1Signers: Signer[];
  tx1Units: number;
  /** post_update into a fresh ephemeral account */
  post: TransactionInstruction;
  postSigners: Signer[];
  postUnits: number;
  /** close_encoded_vaa and reclaim_rent */
  closes: TransactionInstruction[];
  closeUnits: number;
  updateAccount: PublicKey;
  encodedVaa: PublicKey;
}

/**
 * Pyth's own post instructions for `b64` (one feed's update), Full
 * verification only (buildPostPriceUpdateInstructions; never the
 * partially verified path, which perps-core refuses), split as the module
 * comment says.
 */
export async function planPost(sdk: PythSolanaReceiver, b64: string): Promise<PostPlan> {
  const r = await sdk.buildPostPriceUpdateInstructions([b64]);
  const receiver = sdk.receiver.programId;
  const posts = r.postInstructions.filter((i) => i.instruction.programId.equals(receiver));
  if (posts.length !== 1) throw new Error(`expected one post_update for one update, got ${posts.length}`);
  const vaa = r.postInstructions.filter((i) => !i.instruction.programId.equals(receiver));
  const updateAccount = Object.values(r.priceFeedIdToPriceUpdateAccount)[0];
  const encodedVaa = vaa.flatMap((i) => i.signers ?? [])[0]?.publicKey;
  if (!updateAccount || !encodedVaa) throw new Error('the SDK returned no update or encoded VAA account');
  const units = (xs: { computeUnits?: number }[], dflt: number) => xs.reduce((a, i) => a + (i.computeUnits ?? dflt), 0);
  return {
    tx1: vaa.map((i) => i.instruction),
    tx1Signers: vaa.flatMap((i) => (i.signers ?? []) as Signer[]),
    // createAccount has no SDK budget: a system call, ~150 CU
    tx1Units: units(vaa, 300),
    post: posts[0].instruction,
    postSigners: (posts[0].signers ?? []) as Signer[],
    postUnits: posts[0].computeUnits ?? 35_000,
    closes: r.closeInstructions.map((i) => i.instruction),
    closeUnits: units(r.closeInstructions, RECLAIM_RENT_CU),
    updateAccount,
    encodedVaa,
  };
}

/** SetComputeUnitLimit (with `margin` and 1,000 CU for the budget instructions) and SetComputeUnitPrice. */
export function computeBudget(units: number, margin: number, microLamports: number): TransactionInstruction[] {
  const ixs = [ComputeBudgetProgram.setComputeUnitLimit({ units: Math.min(1_400_000, Math.ceil(units * margin) + 1_000) })];
  if (microLamports > 0) ixs.push(ComputeBudgetProgram.setComputeUnitPrice({ microLamports }));
  return ixs;
}

/** A v0 transaction of `ixs`, compiled with `alts` (none: no lookup tables). Throws if it would not fit 1,232 bytes. */
export function v0(payer: PublicKey, blockhash: string, ixs: TransactionInstruction[], alts: AddressLookupTableAccount[] = []): VersionedTransaction {
  const msg = new TransactionMessage({ payerKey: payer, recentBlockhash: blockhash, instructions: ixs }).compileToV0Message(alts);
  return new VersionedTransaction(msg);
}

/** The serialized size of a transaction once signed (signatures are fixed-size), or Infinity if it does not fit. */
export function txSize(tx: VersionedTransaction): number {
  try {
    return tx.serialize().length;
  } catch {
    return Number.POSITIVE_INFINITY;
  }
}

/** The execute instruction's budget, by kind. */
export function executeUnits(o: Pick<PendingOrderView, 'kind'>): number {
  return isLpOrder(o) ? EXECUTE_LP_ORDER_CU : EXECUTE_ORDER_CU;
}

/**
 * The executor's two transactions for an order and a posted update: tx1 the
 * encoded VAA, tx2 post_update + execute + both closes, each with its compute
 * budget. post_update and execute share tx2, so the update account never
 * outlives the transaction and a failed execute strands only the encoded
 * VAA (closed by the stranded sweep, or at once).
 */
export function buildPostAndExecute(
  plan: PostPlan,
  execute: TransactionInstruction,
  executeCu: number,
  payer: PublicKey,
  blockhash: string,
  o: { cuMargin: number; microLamports: number; alts?: AddressLookupTableAccount[] }
): { tx1: VersionedTransaction; tx2: VersionedTransaction; tx1Signers: Signer[]; tx2Signers: Signer[] } {
  // tx1 gains nothing from a table: it invokes most of its keys, and program ids cannot be looked up
  const tx1 = v0(payer, blockhash, [...computeBudget(plan.tx1Units, o.cuMargin, o.microLamports), ...plan.tx1]);
  const units2 = plan.postUnits + executeCu + plan.closeUnits;
  const tx2 = v0(payer, blockhash, [...computeBudget(units2, o.cuMargin, o.microLamports), plan.post, execute, ...plan.closes], o.alts);
  return { tx1, tx2, tx1Signers: plan.tx1Signers, tx2Signers: plan.postSigners };
}

/** A due timelocked change: a feed rotation (apply_oracle_feed) or a pool-params proposal (apply_pool_params). */
export interface DueChange {
  what: 'oracle' | 'params';
  market: PublicKey;
  ix: TransactionInstruction;
  /** when it became due */
  at: number;
  fields: Record<string, unknown>;
}

/**
 * The changes due at cluster time `now` among `markets` (Market accounts)
 * and `pools` (LpPool accounts, at least their first 336 bytes): a rotation
 * with `pending_oracle_at <= now` on a market that is not settled
 * (apply_oracle_feed refuses a settled one), and a proposal with
 * `pending_params_at <= now`. Both instructions are permissionless. A due
 * rotation or proposal refuses every commit until it is applied
 * (OracleChangePending, PoolParamsChangePending; a commit applies a due
 * proposal itself, but not a rotation), so the executor applies them.
 */
export function dueChanges(
  markets: { pubkey: PublicKey; data: Uint8Array }[],
  pools: { pubkey: PublicKey; data: Uint8Array }[],
  now: number,
  program = PERPS_CORE_PROGRAM_ID,
  only: Set<string> | null = null
): DueChange[] {
  const out: DueChange[] = [];
  for (const a of markets) {
    let mv: MarketView;
    try {
      mv = decodeMarket(a.data);
    } catch {
      continue;
    }
    if (only && !only.has(b(a.pubkey))) continue;
    if (!mv.settled && mv.pendingOracleAt !== 0 && now >= mv.pendingOracleAt) {
      out.push({ what: 'oracle', market: a.pubkey, ix: applyOracleFeedIx(a.pubkey, mv.pendingPriceFeed, program), at: mv.pendingOracleAt, fields: { newPriceFeed: b(mv.pendingPriceFeed) } });
    }
  }
  for (const a of pools) {
    let pv;
    try {
      pv = decodeLpPool(a.data);
    } catch {
      continue;
    }
    if (only && !only.has(b(pv.market))) continue;
    if (pv.pendingParamsAt !== 0 && now >= pv.pendingParamsAt) out.push({ what: 'params', market: pv.market, ix: applyPoolParamsIx(pv.market, program), at: pv.pendingParamsAt, fields: { lpPool: b(a.pubkey) } });
  }
  return out;
}

// --- The process ----------------------------------------------------------------------

interface OrderTask {
  address: PublicKey;
  order: PendingOrderView;
  gaveUp: boolean;
  posts: number;
  lastPlan: string;
  acted: boolean;
  stuckLogged: boolean;
  /** a snapshot has read the order account (a later miss means someone closed it) */
  seenOnChain: boolean;
  /** snapshot reads in a row that missed an order never read yet (MISSING_READS) */
  missingReads: number;
  /** PlanOptions.pinnedFailed */
  pinnedFailed: boolean;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

export function executorMetrics(reg = new Registry()) {
  return {
    reg,
    live: reg.gauge('executor_orders_live', 'Pending orders being worked on'),
    orders: reg.counter('executor_orders_total', 'Orders by what happened: seen, filled, notFilled, cancelled, alreadyHandled, noQualifyingUpdate'),
    txs: reg.counter('executor_transactions_total', 'Transactions confirmed, by kind: vaa, execute, executePinned, cancel, apply, feeAccount, stranded'),
    failures: reg.counter('executor_failures_total', 'Failed attempts, by kind'),
    cu: reg.counter('executor_compute_units_total', 'Compute units of confirmed transactions'),
    fees: reg.counter('executor_fee_lamports_total', 'Fees paid by confirmed transactions (lamports)'),
    keeperFees: reg.counter('executor_keeper_fees_total', 'Keeper fees earned (collateral base units), by market'),
    fillDelay: reg.gauge('executor_fill_delay_seconds', 'Cluster time of the last fill minus its t*'),
    balance: reg.gauge('executor_balance_sol', 'Fee payer balance'),
    balanceLow: reg.gauge('executor_balance_low', '1 while the fee payer is below MIN_BALANCE_SOL'),
    sweep: reg.gauge('executor_last_sweep_timestamp_seconds', 'Unix time of the last completed order sweep'),
  };
}

export class Executor {
  readonly rpcs: Rpcs;
  readonly clock = new ClusterClock();
  readonly watcher: OrderWatcher;
  readonly m = executorMetrics();
  readonly payer: Keypair;
  private hermes: UpdateSource;
  private tasks = new Map<string, OrderTask>();
  private sdks = new Map<string, PythSolanaReceiver>();
  private alts: AddressLookupTableAccount[] = [];
  private feeAccounts = new Map<string, Promise<PublicKey | null>>();
  private markets = new Map<string, MarketView>();
  /** encoded VAA and update accounts of attempts in flight: the stranded sweep leaves them alone */
  private inFlight = new Set<string>();
  /** receivers whose stranded accounts are swept (the pairs of orders seen) */
  private receivers = new Map<string, ReceiverSet>();
  private applied = new Map<string, number>();
  /**
   * orders this executor executed or cancelled (or found resolved by another
   * transaction it sent), until the sweep sees them gone: never restarted. A
   * task that ends without having acted is not here, so a sweep that still
   * lists its order restarts it.
   */
  private resolved = new Set<string>();
  private lastFee = { at: 0, value: 0 };
  private lastSweepAt = 0;
  private stopping = false;
  private fatal: string | null = null;

  constructor(readonly cfg: ExecutorConfig, deps: { hermes?: UpdateSource; payer?: Keypair } = {}) {
    this.rpcs = new Rpcs(cfg.rpcUrls, cfg.sendOnlyUrls, 'confirmed', cfg.wsUrl);
    // A dry run never loads the key: it builds with a throwaway payer and signs nothing
    this.payer = deps.payer ?? (cfg.dryRun ? Keypair.generate() : loadKeypair(cfg.keypairFile));
    this.hermes = deps.hermes ?? new HermesPool(cfg.hermesUrls, cfg.apiKey);
    // The subscription is the first RPC's (its websocket); the sweep fails over
    this.watcher = new OrderWatcher(
      this.rpcs.subscriber,
      cfg.program,
      {
        onOrder: (s, via) => this.onOrder(s, via),
        onGone: (a) => this.resolved.delete(b(a)),
        onError: (where, e) => log('error', { where, message: errMsg(e) }),
      },
      (f) => this.rpcs.read(f)
    );
  }

  /** The Receiver SDK for a pair, with the fixed treasury 0 (so the treasury can sit in a lookup table). */
  private sdk(set: ReceiverSet): PythSolanaReceiver {
    let s = this.sdks.get(b(set.receiver));
    if (!s) {
      s = new PythSolanaReceiver({ connection: this.rpcs.primary, wallet: new Wallet(this.payer), receiverProgramId: set.receiver, pushOracleProgramId: set.pushOracle, wormholeProgramId: set.wormhole, treasuryId: 0 });
      this.sdks.set(b(set.receiver), s);
    }
    return s;
  }

  health() {
    const sweepAge = this.lastSweepAt ? (Date.now() - this.lastSweepAt) / 1000 : null;
    return {
      ok: !this.fatal && sweepAge !== null && sweepAge < (3 * this.cfg.sweepMs) / 1000 + 5,
      fatal: this.fatal,
      dryRun: this.cfg.dryRun,
      payer: this.cfg.dryRun ? null : b(this.payer.publicKey),
      clusterClock: this.clock.known ? this.clock.now() : null,
      sweepAgeSecs: sweepAge,
      orders: [...this.tasks.values()].map((t) => ({ order: b(t.address), kind: ORDER_KIND_NAMES[t.order.kind], targetTime: t.order.targetTime, execDeadline: t.order.execDeadline, plan: t.lastPlan, posts: t.posts })),
    };
  }

  stop(): void {
    this.stopping = true;
  }

  async run(): Promise<void> {
    await this.rpcs.read((c) => readClock(c, this.clock));
    for (const t of this.cfg.lookupTables) {
      const r = await this.rpcs.read((c) => c.getAddressLookupTable(t));
      if (!r.value) throw new Error(`lookup table ${b(t)} not found`);
      this.alts.push(r.value);
    }
    log('start', {
      program: b(this.cfg.program),
      payer: this.cfg.dryRun ? null : b(this.payer.publicKey),
      rpcs: this.cfg.rpcUrls.length,
      hermes: this.cfg.hermesUrls,
      keyless: !this.cfg.apiKey,
      lookupTables: this.cfg.lookupTables.map(b),
      markets: this.cfg.markets ? [...this.cfg.markets] : 'all',
      clusterClock: this.clock.now(),
      dryRun: this.cfg.dryRun,
    });
    if (!this.cfg.once) this.watcher.subscribe();
    let lastStranded = 0;
    let lastBalance = 0;
    // Each part of a pass fails alone: an order sweep that every RPC refused
    // does not stop due changes, the stranded sweep or the balance check
    const part = async (where: string, f: () => Promise<void>) => {
      try {
        await f();
      } catch (e) {
        if (e instanceof HermesAuthError) throw e;
        log('error', { where, message: errMsg(e) });
      }
    };
    while (!this.stopping) {
      const started = Date.now();
      await part('sweep', async () => {
        await this.rpcs.read((c) => readClock(c, this.clock));
        await this.watcher.sweep();
        // An order whose task ended without resolving it (an error it could
        // not retry, an order a lagging read missed) is picked up again
        for (const o of this.watcher.known.values()) {
          if (!this.tasks.has(b(o.address)) && !this.resolved.has(b(o.address))) this.onOrder(o, 'sweep');
        }
        this.lastSweepAt = Date.now();
        this.m.sweep.set(Math.floor(this.lastSweepAt / 1000));
      });
      if (this.cfg.applyDue) await part('applyDue', () => this.applyDue());
      if (Date.now() - lastStranded >= this.cfg.strandedSweepMs) {
        lastStranded = Date.now();
        await part('stranded', () => this.sweepStranded());
      }
      if (Date.now() - lastBalance >= 30_000) {
        lastBalance = Date.now();
        await part('balance', () => this.checkBalance());
      }
      if (this.cfg.once) {
        while (this.tasks.size && !this.stopping) await sleep(200);
        break;
      }
      await this.pause(Math.max(0, this.cfg.sweepMs - (Date.now() - started)));
    }
    await this.watcher.stop();
    if (this.fatal) throw new Error(this.fatal);
    log('stop', { reason: this.cfg.once ? 'once' : 'signal' });
  }

  private async pause(ms: number): Promise<void> {
    const end = Date.now() + ms;
    while (!this.stopping && Date.now() < end) await sleep(Math.min(250, end - Date.now()));
  }

  private onOrder(s: SeenOrder, via: 'subscription' | 'sweep'): void {
    const k = b(s.address);
    if (this.tasks.has(k)) return;
    if (this.cfg.markets && !this.cfg.markets.has(b(s.order.market))) return;
    const o = s.order;
    log('orderSeen', {
      order: k, via, owner: b(o.owner), market: b(o.market), kind: ORDER_KIND_NAMES[o.kind] ?? o.kind, nonce: o.nonce,
      committedAt: o.committedAt, targetTime: o.targetTime, execDeadline: o.execDeadline, window: orderWindowSecs(o), keeperFee: o.keeperFee,
    });
    this.m.orders.inc({ event: 'seen' });
    const rs = receiverSet(o.oracleProgram);
    if (rs) this.receivers.set(b(rs.receiver), rs);
    // The keeper-fee account, ready before t* (not for the owner's own orders)
    if (!o.owner.equals(this.payer.publicKey)) void this.feeAccount(o.market);
    const task: OrderTask = { address: s.address, order: o, gaveUp: false, posts: 0, lastPlan: '', acted: false, stuckLogged: false, seenOnChain: false, missingReads: 0, pinnedFailed: false };
    this.tasks.set(k, task);
    this.m.live.set(this.tasks.size);
    this.runOrder(task)
      .then((resolved) => {
        // Only an order this executor acted on is never restarted: one found
        // gone may have been missed by a lagging read, and the sweep decides
        if (resolved && task.acted) this.resolved.add(k);
      })
      .catch((e) => {
        if (e instanceof HermesAuthError) {
          this.fatal = e.message;
          log('hermesAuth', { status: e.status, endpoint: e.url, message: e.message });
          this.stop();
          return;
        }
        log('error', { where: 'order', order: k, message: errMsg(e) });
      })
      .finally(() => {
        this.tasks.delete(k);
        this.m.live.set(this.tasks.size);
      });
  }

  /** The order, its market, its position or LP position, the pinned feed and the clock, in one read. */
  async snapshot(t: OrderTask): Promise<OrderSnapshot> {
    const o = t.order;
    let m = this.markets.get(b(o.market));
    const extra = o.kind === ORDER_KIND.close || o.kind === ORDER_KIND.lpWithdraw ? [o.position] : [];
    const keys = [t.address, o.market, SYSVAR_CLOCK_PUBKEY, ...extra, ...(m ? [m.pythPriceFeed] : [])];
    const at = Date.now();
    const infos = await this.rpcs.read((c) => c.getMultipleAccountsInfo(keys));
    this.clock.setFrom(infos[2]?.data, at);
    const order = infos[0] && infos[0].owner.equals(this.cfg.program) && isPendingOrder(infos[0].data) ? decodePendingOrder(infos[0].data) : null;
    m = infos[1] && infos[1].owner.equals(this.cfg.program) ? decodeMarket(infos[1].data) : undefined;
    if (m) this.markets.set(b(o.market), m);
    let pinned: OrderSnapshot['pinned'] = null;
    const pinnedInfo = infos[3 + extra.length];
    if (m && keys.length > 3 + extra.length && keys[3 + extra.length].equals(m.pythPriceFeed)) {
      pinned = pinnedInfo ? { owner: pinnedInfo.owner, data: pinnedInfo.data } : null;
    } else if (m) {
      const p = await this.rpcs.read((c) => c.getAccountInfo(m!.pythPriceFeed));
      pinned = p ? { owner: p.owner, data: p.data } : null;
    }
    const extraInfo = extra.length ? infos[3] : null;
    const decodeOr = <T>(f: () => T): T | null => {
      try {
        return f();
      } catch {
        return null;
      }
    };
    return {
      order,
      market: m ?? null,
      position: o.kind === ORDER_KIND.close && extraInfo ? decodeOr(() => decodePosition(extraInfo.data)) : null,
      lpPosition: o.kind === ORDER_KIND.lpWithdraw && extraInfo ? decodeOr(() => decodeLpPosition(extraInfo.data)) : null,
      pinned,
      now: this.clock.now(),
    };
  }

  private ref(t: OrderTask): OrderRef {
    return { ...t.order, address: t.address };
  }

  /** Works an order until it is resolved (true) or the executor stops (false). */
  private async runOrder(t: OrderTask): Promise<boolean> {
    const k = b(t.address);
    while (!this.stopping) {
      const s = await this.snapshot(t).catch((e) => {
        log('error', { where: 'snapshot', order: k, message: errMsg(e) });
        return null;
      });
      if (!s) {
        await sleep(this.cfg.retryMs);
        continue;
      }
      if (s.order) {
        t.order = s.order;
        t.seenOnChain = true;
        t.missingReads = 0;
      } else if (!t.seenOnChain && !t.acted && ++t.missingReads < MISSING_READS) {
        // Reported by the subscription or the sweep, but not in this read
        // yet: read again before taking it as resolved by someone else
        await sleep(this.cfg.retryMs);
        continue;
      }
      const p = planOrder(s, { fetchDelaySecs: this.cfg.fetchDelaySecs, marginSecs: this.cfg.marginSecs, gaveUp: t.gaveUp, pinnedFailed: t.pinnedFailed });
      const label = p.do === 'wait' ? `wait:${p.why}` : p.do;
      if (label !== t.lastPlan && p.do !== 'gone') log('plan', { order: k, plan: label, ...('cause' in p ? { cause: p.cause } : {}), ...('why' in p ? { why: p.why } : {}), clusterClock: s.now });
      t.lastPlan = label;
      // Whatever fails here (Hermes down, an RPC error) is retried until the
      // deadline; only a refused Hermes key ends the task (and the process)
      try {
        if (await this.step(t, s, p)) return true;
      } catch (e) {
        if (e instanceof HermesAuthError) throw e;
        log('error', { where: p.do, order: k, message: errorText(e).slice(0, 300) });
        await sleep(this.cfg.retryMs);
      }
    }
    return false;
  }

  /** One step of an order's plan; true once the order is resolved (by us or anyone). */
  private async step(t: OrderTask, s: OrderSnapshot, p: Plan): Promise<boolean> {
    const k = b(t.address);
    switch (p.do) {
      case 'gone':
        if (!t.acted) {
          log('alreadyHandled', { order: k, via: 'gone' });
          this.m.orders.inc({ event: 'alreadyHandled' });
        }
        return true;
      case 'stuck':
        if (!t.stuckLogged) {
          log('orderStuck', { order: k, why: p.why });
          t.stuckLogged = true;
        }
        await sleep(5_000);
        break;
      case 'wait':
      case 'giveUp':
        await sleep(Math.max(100, Math.min(this.clock.msUntil(p.until) + 50, 2_000)));
        break;
      case 'cancel':
        if (await this.cancel(t, p.cause)) return true;
        await sleep(this.cfg.retryMs);
        break;
      case 'executePinned':
        if (await this.execute(t, s.market!.pythPriceFeed, null)) return true;
        await sleep(this.cfg.retryMs);
        break;
      case 'fetch': {
        if (t.posts >= this.cfg.maxPosts) {
          log('executeFailing', { order: k, posts: t.posts, message: 'MAX_POSTS reached: waiting for the deadline to cancel' });
          t.gaveUp = true;
          break;
        }
        const found = await findQualifying(this.hermes, Buffer.from(t.order.feedId).toString('hex'), t.order.targetTime, orderWindowSecs(t.order));
        if (found.ok) {
          log('updateFetched', { order: k, publishTime: found.update.publishTime, prevPublishTime: found.update.prevPublishTime, price: found.update.price, expo: found.update.expo, endpoint: found.update.endpoint, requests: found.requests });
          if (await this.execute(t, null, found.update)) return true;
          await sleep(this.cfg.retryMs);
        } else if (found.reason === 'PastWindow') {
          t.gaveUp = true;
          this.m.orders.inc({ event: 'noQualifyingUpdate' });
          log('noQualifyingUpdate', { order: k, targetTime: t.order.targetTime, window: orderWindowSecs(t.order), firstAfter: found.update?.publishTime, prev: found.update?.prevPublishTime });
        } else {
          await sleep(Math.min(this.cfg.retryMs, 500));
        }
        break;
      }
    }
    return false;
  }

  private async fee(market: PublicKey): Promise<number> {
    if (this.cfg.fee.fixed !== null) return this.cfg.fee.fixed;
    if (Date.now() - this.lastFee.at < 10_000) return this.lastFee.value;
    const recent = await this.rpcs.recentFees([market]).catch(() => [] as number[]);
    const v = priorityFee(recent, this.cfg.fee.percentile, this.cfg.fee.min, this.cfg.fee.max);
    this.lastFee = { at: Date.now(), value: v };
    return v;
  }

  /**
   * The executor's UserAccount in `market`, created when missing
   * (CREATE_FEE_ACCOUNTS); null: no fee account. Asked for when an order is
   * first seen, so the creation does not delay its fill; one lookup per
   * market (a failed creation is retried at the next order).
   */
  private feeAccount(market: PublicKey): Promise<PublicKey | null> {
    const k = b(market);
    let p = this.feeAccounts.get(k);
    if (!p) {
      p = this.findOrCreateFeeAccount(market).catch((e) => {
        log('error', { where: 'feeAccount', market: k, message: errMsg(e) });
        this.feeAccounts.delete(k);
        return null;
      });
      this.feeAccounts.set(k, p);
    }
    return p;
  }

  private async findOrCreateFeeAccount(market: PublicKey): Promise<PublicKey | null> {
    const ua = userAccountAddress(this.payer.publicKey, market, this.cfg.program);
    const info = await this.rpcs.read((c) => c.getAccountInfo(ua));
    if (info && info.owner.equals(this.cfg.program)) return ua;
    if (!this.cfg.createFeeAccounts || this.cfg.dryRun) return null;
    const sent = await this.sendIxs([initializeUserIx(this.payer.publicKey, market, this.cfg.program)], 20_000, market, 'feeAccount');
    log('feeAccountCreated', { market: b(market), account: b(ua), signature: sent[0].signature });
    return ua;
  }

  /** One transaction of `ixs` with a compute budget, signed by the payer (and `signers`), sent and confirmed. */
  private async sendIxs(ixs: TransactionInstruction[], units: number, market: PublicKey, kind: string, extra: { signers?: Signer[]; deadline?: number; isDone?: (e: string) => boolean } = {}): Promise<Sent[]> {
    const fee = await this.fee(market);
    const { blockhash } = await this.rpcs.read((c) => c.getLatestBlockhash('confirmed'));
    const tx = v0(this.payer.publicKey, blockhash, [...computeBudget(units, this.cfg.cuMargin, fee), ...ixs], this.alts);
    tx.sign([this.payer, ...(extra.signers ?? [])]);
    const sent = await sendInOrder([tx], this.rpcs, {
      isDone: extra.isDone,
      deadline: extra.deadline !== undefined ? { at: extra.deadline, now: () => this.clock.now() } : undefined,
    });
    this.m.txs.inc({ kind }, sent.length);
    return sent;
  }

  private gone = (e: string) => programErrors(e).includes(ERR_ACCOUNT_NOT_INITIALIZED);

  private async cancel(t: OrderTask, cause: CancelCause): Promise<boolean> {
    const k = b(t.address);
    const ix = cancelIx(this.payer.publicKey, this.ref(t), this.cfg.program);
    if (this.cfg.dryRun) {
      log('wouldCancel', { order: k, cause, instruction: isLpOrder(t.order) ? 'cancel_expired_lp' : 'cancel_expired' });
      t.acted = true;
      return true;
    }
    try {
      const sent = await this.sendIxs([ix], CANCEL_CU, t.order.market, 'cancel', { isDone: this.gone });
      t.acted = true;
      const rec = await this.record(sent[0].signature);
      const ev = rec?.outcomes.find((x) => x.order.equals(t.address));
      log('cancelled', { order: k, cause, onChainCause: ev?.event === 'OrderCancelled' ? CANCEL_CAUSE_NAMES[ev.cause] : undefined, refund: ev && 'refund' in ev ? ev.refund : undefined, signature: sent[0].signature, cu: rec?.cu, feeLamports: rec?.fee });
      this.m.orders.inc({ event: 'cancelled' });
      return true;
    } catch (e) {
      if (e instanceof AlreadyHandled) {
        t.acted = true;
        log('alreadyHandled', { order: k, via: 'cancel', message: e.error.slice(0, 200) });
        this.m.orders.inc({ event: 'alreadyHandled' });
        return true;
      }
      const codes = programErrors(errorText(e));
      // BeforeExecDeadline: our clock read ran ahead of the slot's; the next try lands after it
      this.m.failures.inc({ kind: 'cancel' });
      log(codes.includes(ERR_BEFORE_EXEC_DEADLINE) ? 'cancelEarly' : 'cancelFailed', { order: k, cause, codes, message: errorText(e).slice(0, 300) });
      return false;
    }
  }

  /** Confirmed transaction's CU, fee and order outcomes (null while the RPC has no record). */
  private async record(signature: string): Promise<{ cu: number; fee: number; outcomes: OrderOutcome[] } | null> {
    for (let i = 0; i < 5; i++) {
      const tx = await this.rpcs.read((c) => c.getTransaction(signature, { commitment: 'confirmed', maxSupportedTransactionVersion: 0 })).catch(() => null);
      if (tx?.meta) {
        const cu = tx.meta.computeUnitsConsumed ?? 0;
        this.m.cu.inc({}, cu);
        this.m.fees.inc({}, tx.meta.fee);
        return { cu, fee: tx.meta.fee, outcomes: orderOutcomes(tx.meta.logMessages) };
      }
      await sleep(400);
    }
    return null;
  }

  /**
   * Execute with `pinnedFeed` (the market's pinned account, nothing posted)
   * or by posting `update` (tx1, tx2). Returns true once the order is
   * resolved, by us or by someone else.
   */
  private async execute(t: OrderTask, pinnedFeed: PublicKey | null, update: SignedFeedUpdate | null): Promise<boolean> {
    const k = b(t.address);
    const o = t.order;
    const keeperFeeAccount = o.owner.equals(this.payer.publicKey) ? null : await this.feeAccount(o.market);
    const deadline = { at: o.execDeadline, now: () => this.clock.now() };
    const microLamports = await this.fee(o.market);
    const { blockhash } = await this.rpcs.read((c) => c.getLatestBlockhash('confirmed'));
    let txs: VersionedTransaction[];
    let plan: PostPlan | null = null;
    if (pinnedFeed) {
      const ix = executeIx({ executor: this.payer.publicKey, order: this.ref(t), priceUpdate: pinnedFeed, keeperFeeAccount }, this.cfg.program);
      const tx = v0(this.payer.publicKey, blockhash, [...computeBudget(executeUnits(o), this.cfg.cuMargin, microLamports), ix], this.alts);
      tx.sign([this.payer]);
      txs = [tx];
    } else {
      const set = receiverSet(o.oracleProgram);
      if (!set || !update) throw new Error('posting needs a Receiver market and an update');
      plan = await planPost(this.sdk(set), update.b64);
      const ix = executeIx({ executor: this.payer.publicKey, order: this.ref(t), priceUpdate: plan.updateAccount, keeperFeeAccount }, this.cfg.program);
      const built = buildPostAndExecute(plan, ix, executeUnits(o), this.payer.publicKey, blockhash, { cuMargin: this.cfg.cuMargin, microLamports, alts: this.alts });
      built.tx1.sign([this.payer, ...built.tx1Signers]);
      built.tx2.sign([this.payer, ...built.tx2Signers]);
      txs = [built.tx1, built.tx2];
    }
    const sizes = txs.map(txSize);
    if (sizes.some((s) => s > TX_LIMIT)) {
      log('executeFailed', { order: k, message: `transactions too large: ${sizes.join(', ')} bytes (set LOOKUP_TABLES)` });
      t.gaveUp = true;
      return false;
    }
    if (this.cfg.dryRun) {
      log('wouldExecute', { order: k, via: pinnedFeed ? 'pinned' : 'post', bytes: sizes, publishTime: update?.publishTime });
      t.acted = true;
      return true;
    }
    if (plan) {
      this.inFlight.add(b(plan.encodedVaa));
      this.inFlight.add(b(plan.updateAccount));
      t.posts++;
    }
    let sent: Sent[] = [];
    try {
      if (plan) {
        sent = await sendInOrder([txs[0]], this.rpcs, { commitment: this.cfg.sendCommitment, deadline });
        this.m.txs.inc({ kind: 'vaa' });
        sent.push(...(await sendInOrder([txs[1]], this.rpcs, { deadline, isDone: this.gone })));
        this.m.txs.inc({ kind: 'execute' });
      } else {
        sent = await sendInOrder(txs, this.rpcs, { deadline, isDone: this.gone });
        this.m.txs.inc({ kind: 'executePinned' });
      }
    } catch (e) {
      if (plan) await this.closeVaa(plan, o).catch(() => {});
      if (e instanceof AlreadyHandled) {
        t.acted = true;
        log('alreadyHandled', { order: k, via: 'execute', message: e.error.slice(0, 200) });
        this.m.orders.inc({ event: 'alreadyHandled' });
        return true;
      }
      const text = errorText(e);
      const codes = programErrors(text);
      this.m.failures.inc({ kind: 'execute' });
      if (e instanceof DeadlinePassed || codes.includes(ERR_PAST_EXEC_DEADLINE)) {
        log('executeFailed', { order: k, message: 'the deadline passed: cancelling', codes });
        return false;
      }
      // OrderNotReady: the slot's clock had not reached t* (our read ran
      // ahead), so the same attempt is retried. Anything else from the pinned
      // account (over the compute budget, a refusal) would fail the same way
      // again: on a Receiver market the update is posted instead
      // (PlanOptions.pinnedFailed). PriceOutsideOrderWindow on a post: the
      // update did not qualify on chain after all; the next search starts
      // from scratch
      if (pinnedFeed && !codes.includes(ERR_ORDER_NOT_READY)) t.pinnedFailed = true;
      log('executeFailed', { order: k, via: pinnedFeed ? 'pinned' : 'post', attempt: t.posts, codes, message: text.slice(0, 400) });
      return false;
    } finally {
      if (plan) {
        this.inFlight.delete(b(plan.encodedVaa));
        this.inFlight.delete(b(plan.updateAccount));
      }
    }
    t.acted = true;
    const last = sent[sent.length - 1];
    const rec = await this.record(last.signature);
    const ev = rec?.outcomes.find((x) => x.order.equals(t.address));
    const now = this.clock.now();
    const fields: Record<string, unknown> = {
      order: k, kind: ORDER_KIND_NAMES[o.kind], via: pinnedFeed ? 'pinned' : 'post', targetTime: o.targetTime, clusterClock: now,
      signatures: sent.map((s) => s.signature), bytes: sizes, cu: rec?.cu, feeLamports: rec?.fee,
    };
    if (ev?.event === 'OrderExecuted') {
      this.m.orders.inc({ event: 'filled' });
      this.m.keeperFees.inc({ market: b(o.market) }, Number(ev.keeperFee));
      this.m.fillDelay.set(now - o.targetTime);
      log('executed', { ...fields, outcome: 'filled', publishTime: ev.publishTime, prevPublishTime: ev.prevPublishTime, oraclePrice: ev.oraclePrice, fillPrice: ev.fillPrice, keeperFee: ev.keeperFee });
    } else if (ev?.event === 'OrderNotFilled') {
      this.m.orders.inc({ event: 'notFilled' });
      this.m.keeperFees.inc({ market: b(o.market) }, Number(ev.keeperFee));
      log('executed', { ...fields, outcome: 'notFilled', reason: ev.reason, traderCaused: ev.traderCaused, publishTime: ev.publishTime, keeperFee: ev.keeperFee });
    } else if (ev?.event === 'OrderCancelled') {
      this.m.orders.inc({ event: 'cancelled' });
      log('executed', { ...fields, outcome: 'cancelled', cause: CANCEL_CAUSE_NAMES[ev.cause] });
    } else {
      log('executed', { ...fields, outcome: 'unknown' });
    }
    return true;
  }

  /** Close an encoded VAA a failed tx2 left open (its rent back). */
  private async closeVaa(plan: PostPlan, o: PendingOrderView): Promise<void> {
    const close = plan.closes.find((i) => !i.keys.some((k) => k.pubkey.equals(plan.updateAccount)));
    if (!close) return;
    const sent = await this.sendIxs([close], 3_000, o.market, 'stranded');
    log('strandedClosed', { account: b(plan.encodedVaa), kind: 'encodedVaa', signature: sent[0].signature });
  }

  /**
   * apply_oracle_feed for every market whose rotation is due, and
   * apply_pool_params for every pool whose proposal is due (`dueChanges`).
   * Both are permissionless; each due change is tried at most once a minute.
   */
  async applyDue(): Promise<void> {
    const now = this.clock.now();
    const disc = (d: Uint8Array) => [{ memcmp: { offset: 0, bytes: bs58.encode(Buffer.from(d)) } }];
    const [markets, pools] = await Promise.all([
      this.rpcs.read((c) => c.getProgramAccounts(this.cfg.program, { commitment: 'confirmed', filters: disc(MARKET_DISCRIMINATOR) })),
      this.rpcs.read((c) => c.getProgramAccounts(this.cfg.program, { commitment: 'confirmed', filters: disc(LP_POOL_DISCRIMINATOR), dataSlice: { offset: 0, length: 336 } })),
    ]);
    for (const d of dueChanges(markets.map((a) => ({ pubkey: a.pubkey, data: a.account.data })), pools.map((a) => ({ pubkey: a.pubkey, data: a.account.data })), now, this.cfg.program, this.cfg.markets)) {
      const k = `${d.what}:${b(d.market)}:${d.at}`;
      if (Date.now() - (this.applied.get(k) ?? 0) < 60_000) continue;
      this.applied.set(k, Date.now());
      const event = d.what === 'oracle' ? 'oracleFeedApplied' : 'poolParamsApplied';
      if (this.cfg.dryRun) {
        log('wouldApply', { what: d.what, market: b(d.market), dueAt: d.at, ...d.fields });
        continue;
      }
      try {
        const sent = await this.sendIxs([d.ix], 50_000, d.market, 'apply');
        log(event, { market: b(d.market), dueAt: d.at, signature: sent[0].signature, ...d.fields });
      } catch (e) {
        log('applyFailed', { what: d.what, market: b(d.market), dueAt: d.at, codes: programErrors(errorText(e)), message: errorText(e).slice(0, 300) });
      }
    }
  }

  /**
   * Close encoded VAAs and reclaim price-update accounts this key left open
   * (a failed tx2 whose immediate close failed too, a crash between tx1 and
   * tx2), for every Receiver pair an order named, skipping attempts in flight.
   */
  async sweepStranded(): Promise<void> {
    if (this.cfg.dryRun) return;
    for (const set of this.receivers.values()) {
      const sdk = this.sdk(set);
      const vaas = (await sdk.findOwnedEncodedVaaAccounts().catch(() => [] as PublicKey[])).filter((v) => !this.inFlight.has(b(v)));
      const updates = await this.rpcs
        .read((c) =>
          c.getProgramAccounts(set.receiver, {
            commitment: 'confirmed',
            dataSlice: { offset: 0, length: 0 },
            filters: [{ memcmp: { offset: 0, bytes: bs58.encode(Buffer.from(PRICE_UPDATE_V2_DISCRIMINATOR)) } }, { memcmp: { offset: 8, bytes: this.payer.publicKey.toBase58() } }],
          })
        )
        .then((xs) => xs.map((x) => x.pubkey).filter((u) => !this.inFlight.has(b(u))))
        .catch(() => [] as PublicKey[]);
      const ixs: { ix: TransactionInstruction; account: PublicKey; kind: string }[] = [];
      for (const v of vaas) ixs.push({ ix: (await sdk.buildCloseEncodedVaaInstruction(v)).instruction, account: v, kind: 'encodedVaa' });
      for (const u of updates) ixs.push({ ix: (await sdk.buildClosePriceUpdateInstruction(u)).instruction, account: u, kind: 'priceUpdate' });
      // A few closes a transaction
      for (let i = 0; i < ixs.length; i += 6) {
        const batch = ixs.slice(i, i + 6);
        try {
          const sent = await this.sendIxs(batch.map((x) => x.ix), 3_000 * batch.length, set.receiver, 'stranded');
          for (const x of batch) log('strandedClosed', { account: b(x.account), kind: x.kind, receiver: set.name, signature: sent[0].signature });
        } catch (e) {
          log('error', { where: 'stranded', receiver: set.name, message: errorText(e).slice(0, 300) });
        }
      }
    }
  }

  private async checkBalance(): Promise<void> {
    if (this.cfg.dryRun) return;
    const sol = (await this.rpcs.read((c) => c.getBalance(this.payer.publicKey))) / 1e9;
    this.m.balance.set(sol);
    const low = sol < this.cfg.minBalanceSol;
    this.m.balanceLow.set(low ? 1 : 0);
    if (low) log('lowBalance', { payer: b(this.payer.publicKey), sol, min: this.cfg.minBalanceSol });
  }
}

export async function main(argv: string[]): Promise<number> {
  let cfg: ExecutorConfig;
  try {
    cfg = loadExecutorConfig(argv);
  } catch (e) {
    console.error(errMsg(e));
    return 2;
  }
  const ex = new Executor(cfg);
  if (!cfg.apiKey) log('hermesKeyless', { hermes: cfg.hermesUrls, message: 'PYTH_API_KEY unset: Hermes requires a key since 2026-08-26 unless HERMES_URLS is a keyless relay (docs/pusher.md#public-relay)' });
  const server = serve(ex.m.reg, () => ex.health(), cfg.metricsHost, cfg.once ? 0 : cfg.metricsPort);
  let signals = 0;
  const onSignal = (sig: string) => {
    signals++;
    if (signals > 1) process.exit(1);
    log('signal', { signal: sig, message: 'finishing the current pass, then stopping' });
    ex.stop();
  };
  process.on('SIGTERM', () => onSignal('SIGTERM'));
  process.on('SIGINT', () => onSignal('SIGINT'));
  try {
    await ex.run();
    return 0;
  } catch (e) {
    if (e instanceof HermesAuthError || /Hermes .* (refused the API key|requires an API key)/.test(errMsg(e))) {
      log('fatal', { message: errMsg(e), exitCode: 3 });
      return 3;
    }
    log('fatal', { message: errMsg(e) });
    return 1;
  } finally {
    server?.close();
  }
}

if (require.main === module) {
  main(process.argv.slice(2)).then((code) => process.exit(code));
}
