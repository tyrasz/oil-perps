// The perps-core pieces the lag watcher, the pusher, the executor and the
// relay need (docs/lp-pool.md D55, D57), without the Anchor client: the
// accounts and fields they read, the instructions they send, hand-built, and
// the order events they read back. Offsets, discriminators, account orders
// and flags are checked against the committed IDL
// (frontend/src/idl/perps_core.json) by the self-test, so a layout or
// account-list change in the program fails CI here.
import { PublicKey, SystemProgram, TransactionInstruction } from '@solana/web3.js';

export const PERPS_CORE_PROGRAM_ID = new PublicKey('Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS');

export const CONFIG_DISCRIMINATOR = Uint8Array.from([207, 91, 250, 28, 152, 179, 215, 209]);
export const MARKET_DISCRIMINATOR = Uint8Array.from([219, 190, 213, 55, 0, 227, 198, 154]);
export const PENDING_ORDER_DISCRIMINATOR = Uint8Array.from([37, 33, 135, 93, 153, 120, 206, 95]);
export const USER_ACCOUNT_DISCRIMINATOR = Uint8Array.from([211, 33, 136, 16, 186, 110, 242, 127]);
export const POSITION_DISCRIMINATOR = Uint8Array.from([170, 188, 143, 228, 122, 64, 247, 208]);
export const LP_POSITION_DISCRIMINATOR = Uint8Array.from([105, 241, 37, 200, 224, 2, 252, 90]);
export const LP_POOL_DISCRIMINATOR = Uint8Array.from([185, 127, 131, 141, 197, 198, 170, 147]);

export const PAUSE_MARKET_DISCRIMINATOR = Uint8Array.from([216, 238, 4, 164, 65, 11, 162, 91]);
export const EXECUTE_ORDER_DISCRIMINATOR = Uint8Array.from([115, 61, 180, 24, 168, 32, 215, 20]);
export const EXECUTE_LP_ORDER_DISCRIMINATOR = Uint8Array.from([147, 26, 60, 225, 197, 12, 82, 152]);
export const CANCEL_EXPIRED_DISCRIMINATOR = Uint8Array.from([248, 138, 112, 93, 177, 89, 249, 246]);
export const CANCEL_EXPIRED_LP_DISCRIMINATOR = Uint8Array.from([12, 247, 207, 111, 183, 152, 172, 60]);
export const APPLY_ORACLE_FEED_DISCRIMINATOR = Uint8Array.from([65, 38, 149, 69, 104, 141, 7, 67]);
export const APPLY_POOL_PARAMS_DISCRIMINATOR = Uint8Array.from([197, 30, 246, 222, 220, 111, 43, 25]);
export const INITIALIZE_USER_DISCRIMINATOR = Uint8Array.from([111, 17, 185, 250, 60, 122, 38, 254]);

/** Byte offsets, discriminator included. */
export const CONFIG_OFFSETS = { admin: 8, guardian: 72 } as const;
export const MARKET_OFFSETS = {
  collateralMint: 40,
  pythPriceFeed: 104,
  commodity: 136,
  isPaused: 241,
  settlementPrice: 267,
  pythFeedId: 295,
  oracleProgram: 327,
  pendingPriceFeed: 359,
  pendingFeedId: 391,
  pendingOracleAt: 423,
  minDelaySecs: 431,
  publishWindowSecs: 435,
  keeperFee: 439,
  liqMaxAgeSecs: 447,
  pausedAt: 451,
  pendingLongOi: 459,
  pendingShortOi: 467,
  pendingBuySize: 475,
  pendingSellSize: 483,
  confAdverseFill: 491,
} as const;
/** The account's length up to the last field read here (Market::LEN is 524, with padding). */
export const MARKET_MIN_LEN = MARKET_OFFSETS.confAdverseFill + 1;

/** perps-core's `DEFAULT_LIQ_MAX_AGE_SECS` (state/market.rs, D57 (2)). */
export const DEFAULT_LIQ_MAX_AGE_SECS = 15;
/** `DEFAULT_MIN_DELAY_SECS` and `DEFAULT_PUBLISH_WINDOW_SECS` (D57 (3), (4)): what a 0 reads as. */
export const DEFAULT_MIN_DELAY_SECS = 3;
export const DEFAULT_PUBLISH_WINDOW_SECS = 30;

/**
 * PendingOrder (state/order.rs, D57). `PendingOrder::LEN` is 365: the fields
 * end at 329, then 36 bytes of padding (D57 (13)).
 */
export const PENDING_ORDER_OFFSETS = {
  owner: 8,
  market: 40,
  kind: 72,
  side: 73,
  bump: 74,
  leverage: 75,
  nonce: 79,
  size: 87,
  position: 95,
  acceptablePrice: 127,
  maxCollateral: 135,
  reserved: 143,
  keeperFee: 151,
  feedId: 159,
  oracleProgram: 191,
  anchorPublishTime: 223,
  committedAt: 231,
  targetTime: 239,
  execDeadline: 247,
  referrer: 255,
  referralDiscountBps: 287,
  referralRewardBps: 289,
  openFeeBps: 291,
  minSharesOut: 293,
  skewScale: 301,
  maxImpactBps: 309,
  ddFreezeBps: 311,
  npsPeak: 313,
  npsPeakAt: 321,
} as const;
export const PENDING_ORDER_LEN = 365;
/** The fields end here; the rest is padding. */
export const PENDING_ORDER_FIELDS_END = 329;

/** `OrderKind` tags (byte 72; pinned, D57). */
export const ORDER_KIND = { open: 0, close: 1, lpDeposit: 2, lpWithdraw: 3 } as const;
export type OrderKindName = keyof typeof ORDER_KIND;
export const ORDER_KIND_NAMES: OrderKindName[] = ['open', 'close', 'lpDeposit', 'lpWithdraw'];

/** UserAccount (state/position.rs): LEN 109, fields to 101. */
export const USER_ACCOUNT_OFFSETS = {
  owner: 8,
  collateralBalance: 40,
  houseEntryNotional: 69,
  orderNonce: 77,
  reservedCollateral: 85,
  pendingHouseNotional: 93,
} as const;
export const USER_ACCOUNT_MIN_LEN = 101;

/** Position: what decides whether a close order still closes it (`PendingOrder::still_closes`). */
export const POSITION_OFFSETS = { owner: 8, market: 40, status: 133, closeOrderNonce: 144, lastFillPublishTime: 152 } as const;
export const POSITION_MIN_LEN = 160;
/** `PositionStatus` tags. */
export const POSITION_STATUS = { open: 0, closed: 1, liquidated: 2, opening: 3 } as const;

/** LpPosition: what decides whether an LP claim is still live (lp_orders.rs `claim_live`). */
export const LP_POSITION_OFFSETS = { owner: 8, pool: 40, pendingShares: 80, claimNonce: 134 } as const;
export const LP_POSITION_MIN_LEN = 142;

/** LpPool: its market and the pool-params proposal's due time. */
export const LP_POOL_OFFSETS = { market: 8, pendingParamsAt: 328 } as const;
export const LP_POOL_MIN_LEN = 336;

/** perps-core's `EXEC_GRACE_SECS` (state/order.rs): exec_deadline = t* + publish_window + this. */
export const EXEC_GRACE_SECS = 15;

const view = (data: Uint8Array) => new DataView(data.buffer, data.byteOffset, data.byteLength);
const hasPrefix = (data: Uint8Array, d: Uint8Array) => data.length >= 8 && d.every((b, i) => data[i] === b);
const keyAt = (data: Uint8Array, at: number) => new PublicKey(data.slice(at, at + 32));
const i64 = (data: Uint8Array, at: number) => Number(view(data).getBigInt64(at, true));
const u64 = (data: Uint8Array, at: number) => view(data).getBigUint64(at, true);

export function configAddress(program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('config')], program)[0];
}

export function marketAddress(mint: PublicKey, commodity: string, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('market'), mint.toBuffer(), Buffer.from(commodity)], program)[0];
}

/** `[b"user", owner, market]`: a UserAccount is per market. */
export function userAccountAddress(owner: PublicKey, market: PublicKey, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('user'), owner.toBuffer(), market.toBuffer()], program)[0];
}

/** `[b"lp_pool", market]`. */
export function lpPoolAddress(market: PublicKey, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('lp_pool'), market.toBuffer()], program)[0];
}

const le64 = (n: bigint) => {
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(n);
  return b;
};

/** `[PendingOrder::SEED, owner, market, nonce (u64 LE)]`. */
export function orderAddress(owner: PublicKey, market: PublicKey, nonce: bigint, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('order'), owner.toBuffer(), market.toBuffer(), le64(nonce)], program)[0];
}

/** `[PendingOrder::POSITION_SEED, owner, market, nonce]`: the Position an open order creates (D57 (12)). */
export function orderPositionAddress(owner: PublicKey, market: PublicKey, nonce: bigint, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('oposition'), owner.toBuffer(), market.toBuffer(), le64(nonce)], program)[0];
}

export interface ConfigView {
  admin: PublicKey;
  guardian: PublicKey;
}

export function decodeConfig(data: Uint8Array): ConfigView {
  if (data.length < CONFIG_OFFSETS.guardian + 32 || !hasPrefix(data, CONFIG_DISCRIMINATOR)) throw new Error('not a perps-core ProtocolConfig');
  return { admin: keyAt(data, CONFIG_OFFSETS.admin), guardian: keyAt(data, CONFIG_OFFSETS.guardian) };
}

export interface MarketView {
  collateralMint: PublicKey;
  commodity: string;
  pythPriceFeed: PublicKey;
  pythFeedId: Uint8Array;
  oracleProgram: PublicKey;
  isPaused: boolean;
  settled: boolean;
  /** `Market::liq_max_age()`: the oldest pinned price liquidate and adl accept, 0 read as the default. */
  liqMaxAgeSecs: number;
  /** The timelocked feed rotation: the new account and feed id, and when apply_oracle_feed may run (0 = none). */
  pendingPriceFeed: PublicKey;
  pendingFeedId: Uint8Array;
  pendingOracleAt: number;
  /** D57 (3), (4): 0 read as the default, as `Market::min_delay()` and `publish_window()` do. */
  minDelaySecs: number;
  publishWindowSecs: number;
  /** Collateral base units; each order snapshots it at commit. */
  keeperFee: bigint;
  /** Last false -> true change of is_paused; 0 = never. */
  pausedAt: number;
  pendingLongOi: bigint;
  pendingShortOi: bigint;
  pendingBuySize: bigint;
  pendingSellSize: bigint;
  confAdverseFill: boolean;
}

export function decodeMarket(data: Uint8Array): MarketView {
  if (data.length < MARKET_MIN_LEN || !hasPrefix(data, MARKET_DISCRIMINATOR)) throw new Error('not a perps-core Market');
  const o = MARKET_OFFSETS;
  const raw = data.slice(o.commodity, o.commodity + 8);
  const end = raw.indexOf(0);
  const v = view(data);
  return {
    collateralMint: keyAt(data, o.collateralMint),
    commodity: Buffer.from(end < 0 ? raw : raw.slice(0, end)).toString('ascii'),
    pythPriceFeed: keyAt(data, o.pythPriceFeed),
    pythFeedId: data.slice(o.pythFeedId, o.pythFeedId + 32),
    oracleProgram: keyAt(data, o.oracleProgram),
    isPaused: data[o.isPaused] !== 0,
    settled: v.getBigUint64(o.settlementPrice, true) !== 0n,
    liqMaxAgeSecs: v.getUint32(o.liqMaxAgeSecs, true) || DEFAULT_LIQ_MAX_AGE_SECS,
    pendingPriceFeed: keyAt(data, o.pendingPriceFeed),
    pendingFeedId: data.slice(o.pendingFeedId, o.pendingFeedId + 32),
    pendingOracleAt: i64(data, o.pendingOracleAt),
    minDelaySecs: v.getUint32(o.minDelaySecs, true) || DEFAULT_MIN_DELAY_SECS,
    publishWindowSecs: v.getUint32(o.publishWindowSecs, true) || DEFAULT_PUBLISH_WINDOW_SECS,
    keeperFee: u64(data, o.keeperFee),
    pausedAt: i64(data, o.pausedAt),
    pendingLongOi: u64(data, o.pendingLongOi),
    pendingShortOi: u64(data, o.pendingShortOi),
    pendingBuySize: u64(data, o.pendingBuySize),
    pendingSellSize: u64(data, o.pendingSellSize),
    confAdverseFill: data[o.confAdverseFill] !== 0,
  };
}

/**
 * `Market::pause_cancels(committed_at)`: a pending open or LP deposit is
 * cancelled, with no fee, once the market is paused, or was paused at or
 * after the commit (even if unpaused since).
 */
export function pauseCancels(m: Pick<MarketView, 'isPaused' | 'pausedAt'>, committedAt: number): boolean {
  return m.isPaused || (m.pausedAt !== 0 && m.pausedAt >= committedAt);
}

export interface PendingOrderView {
  owner: PublicKey;
  market: PublicKey;
  /** ORDER_KIND */
  kind: number;
  /** 0 long, 1 short; a close: the position's side */
  side: number;
  bump: number;
  leverage: number;
  nonce: bigint;
  /** opens and closes: contracts; LpDeposit: the amount; LpWithdraw: the shares */
  size: bigint;
  /** the Position, or the LpPosition of an LP order */
  position: PublicKey;
  acceptablePrice: bigint;
  maxCollateral: bigint;
  reserved: bigint;
  keeperFee: bigint;
  feedId: Uint8Array;
  oracleProgram: PublicKey;
  /** p_c */
  anchorPublishTime: number;
  /** t_c */
  committedAt: number;
  /** t* */
  targetTime: number;
  execDeadline: number;
  /** default = none */
  referrer: PublicKey;
  referralDiscountBps: number;
  referralRewardBps: number;
  openFeeBps: number;
  minSharesOut: bigint;
  skewScale: bigint;
  maxImpactBps: number;
  ddFreezeBps: number;
  npsPeak: bigint;
  npsPeakAt: number;
}

export function isPendingOrder(data: Uint8Array): boolean {
  return data.length >= PENDING_ORDER_FIELDS_END && hasPrefix(data, PENDING_ORDER_DISCRIMINATOR);
}

export function decodePendingOrder(data: Uint8Array): PendingOrderView {
  if (!isPendingOrder(data)) throw new Error('not a perps-core PendingOrder');
  const o = PENDING_ORDER_OFFSETS;
  const v = view(data);
  return {
    owner: keyAt(data, o.owner),
    market: keyAt(data, o.market),
    kind: data[o.kind],
    side: data[o.side],
    bump: data[o.bump],
    leverage: v.getUint32(o.leverage, true),
    nonce: u64(data, o.nonce),
    size: u64(data, o.size),
    position: keyAt(data, o.position),
    acceptablePrice: u64(data, o.acceptablePrice),
    maxCollateral: u64(data, o.maxCollateral),
    reserved: u64(data, o.reserved),
    keeperFee: u64(data, o.keeperFee),
    feedId: data.slice(o.feedId, o.feedId + 32),
    oracleProgram: keyAt(data, o.oracleProgram),
    anchorPublishTime: i64(data, o.anchorPublishTime),
    committedAt: i64(data, o.committedAt),
    targetTime: i64(data, o.targetTime),
    execDeadline: i64(data, o.execDeadline),
    referrer: keyAt(data, o.referrer),
    referralDiscountBps: v.getUint16(o.referralDiscountBps, true),
    referralRewardBps: v.getUint16(o.referralRewardBps, true),
    openFeeBps: v.getUint16(o.openFeeBps, true),
    minSharesOut: u64(data, o.minSharesOut),
    skewScale: u64(data, o.skewScale),
    maxImpactBps: v.getUint16(o.maxImpactBps, true),
    ddFreezeBps: v.getUint16(o.ddFreezeBps, true),
    npsPeak: u64(data, o.npsPeak),
    npsPeakAt: i64(data, o.npsPeakAt),
  };
}

/**
 * The order's publish window as its commit fixed it: `PendingOrder::
 * publish_deadline() - t*`, i.e. exec_deadline - EXEC_GRACE_SECS - t*, the
 * window execute_order checks. A config change after the commit does not
 * move it.
 */
export function orderWindowSecs(o: Pick<PendingOrderView, 'targetTime' | 'execDeadline'>): number {
  return o.execDeadline - EXEC_GRACE_SECS - o.targetTime;
}

/** Whether the order is one of the LP kinds, which go through execute_lp_order and cancel_expired_lp. */
export function isLpOrder(o: Pick<PendingOrderView, 'kind'>): boolean {
  return o.kind === ORDER_KIND.lpDeposit || o.kind === ORDER_KIND.lpWithdraw;
}

export interface UserAccountView {
  owner: PublicKey;
  collateralBalance: bigint;
  houseEntryNotional: bigint;
  orderNonce: bigint;
  reservedCollateral: bigint;
  pendingHouseNotional: bigint;
}

export function decodeUserAccount(data: Uint8Array): UserAccountView {
  if (data.length < USER_ACCOUNT_MIN_LEN || !hasPrefix(data, USER_ACCOUNT_DISCRIMINATOR)) throw new Error('not a perps-core UserAccount');
  const o = USER_ACCOUNT_OFFSETS;
  return {
    owner: keyAt(data, o.owner),
    collateralBalance: u64(data, o.collateralBalance),
    houseEntryNotional: u64(data, o.houseEntryNotional),
    orderNonce: u64(data, o.orderNonce),
    reservedCollateral: u64(data, o.reservedCollateral),
    pendingHouseNotional: u64(data, o.pendingHouseNotional),
  };
}

export interface PositionView {
  owner: PublicKey;
  market: PublicKey;
  status: number;
  closeOrderNonce: bigint;
  lastFillPublishTime: number;
}

export function decodePosition(data: Uint8Array): PositionView {
  if (data.length < POSITION_MIN_LEN || !hasPrefix(data, POSITION_DISCRIMINATOR)) throw new Error('not a perps-core Position');
  const o = POSITION_OFFSETS;
  return {
    owner: keyAt(data, o.owner),
    market: keyAt(data, o.market),
    status: data[o.status],
    closeOrderNonce: u64(data, o.closeOrderNonce),
    lastFillPublishTime: i64(data, o.lastFillPublishTime),
  };
}

export interface LpPositionView {
  owner: PublicKey;
  pool: PublicKey;
  pendingShares: bigint;
  claimNonce: bigint;
}

export function decodeLpPosition(data: Uint8Array): LpPositionView {
  if (data.length < LP_POSITION_MIN_LEN || !hasPrefix(data, LP_POSITION_DISCRIMINATOR)) throw new Error('not a perps-core LpPosition');
  const o = LP_POSITION_OFFSETS;
  return { owner: keyAt(data, o.owner), pool: keyAt(data, o.pool), pendingShares: u64(data, o.pendingShares), claimNonce: u64(data, o.claimNonce) };
}

export interface LpPoolView {
  market: PublicKey;
  /** 0 = no pool-params proposal */
  pendingParamsAt: number;
}

export function decodeLpPool(data: Uint8Array): LpPoolView {
  if (data.length < LP_POOL_MIN_LEN || !hasPrefix(data, LP_POOL_DISCRIMINATOR)) throw new Error('not a perps-core LpPool');
  return { market: keyAt(data, LP_POOL_OFFSETS.market), pendingParamsAt: i64(data, LP_POOL_OFFSETS.pendingParamsAt) };
}

/**
 * `PendingOrder::still_closes`: a close order still closes its position
 * while the position is Open and its pending close is this order. A missing
 * account does not.
 */
export function stillCloses(o: Pick<PendingOrderView, 'nonce'>, p: PositionView | null): boolean {
  return p !== null && p.status === POSITION_STATUS.open && p.closeOrderNonce === o.nonce;
}

/** lp_orders.rs `claim_live`: the LpPosition still names this claim, with the same pending shares. */
export function claimLive(o: Pick<PendingOrderView, 'nonce' | 'size'>, p: LpPositionView | null): boolean {
  return p !== null && p.claimNonce === o.nonce && p.pendingShares === o.size;
}

// --- Instructions -------------------------------------------------------------

const meta = (pubkey: PublicKey, isSigner: boolean, isWritable: boolean) => ({ pubkey, isSigner, isWritable });
/** An absent `Option<Account>`: Anchor 1.x reads the program id in its slot as None. */
const absent = (program: PublicKey) => meta(program, false, false);

/** pause_market: signer (admin or guardian), config, market (writable). No arguments. */
export function pauseMarketIx(signer: PublicKey, market: PublicKey, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [meta(signer, true, false), meta(configAddress(program), false, false), meta(market, false, true)],
    data: Buffer.from(PAUSE_MARKET_DISCRIMINATOR),
  });
}

/** What every order instruction needs of the order: its address and the fields its accounts derive from. */
export type OrderRef = Pick<PendingOrderView, 'owner' | 'market' | 'position' | 'referrer' | 'kind'> & { address: PublicKey };

export interface ExecuteAccounts {
  executor: PublicKey;
  order: OrderRef;
  /** The qualifying update: an ephemeral Receiver account, or the market's pinned feed */
  priceUpdate: PublicKey;
  /**
   * The executor's UserAccount in the order's market, credited the keeper
   * fee; null passes none (no fee). Never the owner's own: Anchor refuses a
   * second mutable copy of it (2040), and the program charges no fee when
   * the owner executes.
   */
  keeperFeeAccount: PublicKey | null;
}

/**
 * execute_order (opens and closes), 10 accounts: executor (signer), owner,
 * user_account, market, lp_pool, position, order, price_update,
 * keeper_fee_account (optional), referrer_user (optional). referrer_user is
 * the referrer's UserAccount in the market when the order has a referrer
 * (required and address-checked, D57 (9)); otherwise the program id.
 */
export function executeOrderIx(a: ExecuteAccounts, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  const { order: o } = a;
  const referred = !o.referrer.equals(PublicKey.default);
  return new TransactionInstruction({
    programId: program,
    keys: [
      meta(a.executor, true, false),
      meta(o.owner, false, true),
      meta(userAccountAddress(o.owner, o.market, program), false, true),
      meta(o.market, false, true),
      meta(lpPoolAddress(o.market, program), false, true),
      meta(o.position, false, true),
      meta(o.address, false, true),
      meta(a.priceUpdate, false, false),
      a.keeperFeeAccount ? meta(a.keeperFeeAccount, false, true) : absent(program),
      referred ? meta(userAccountAddress(o.referrer, o.market, program), false, true) : absent(program),
    ],
    data: Buffer.from(EXECUTE_ORDER_DISCRIMINATOR),
  });
}

/**
 * execute_lp_order (LP deposits and claims), 9 accounts: executor (signer),
 * owner, user_account, market, lp_pool, lp_position, order, price_update,
 * keeper_fee_account (optional). No referral.
 */
export function executeLpOrderIx(a: ExecuteAccounts, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  const { order: o } = a;
  return new TransactionInstruction({
    programId: program,
    keys: [
      meta(a.executor, true, false),
      meta(o.owner, false, true),
      meta(userAccountAddress(o.owner, o.market, program), false, true),
      meta(o.market, false, true),
      meta(lpPoolAddress(o.market, program), false, true),
      meta(o.position, false, true),
      meta(o.address, false, true),
      meta(a.priceUpdate, false, false),
      a.keeperFeeAccount ? meta(a.keeperFeeAccount, false, true) : absent(program),
    ],
    data: Buffer.from(EXECUTE_LP_ORDER_DISCRIMINATOR),
  });
}

/** execute_order or execute_lp_order, by the order's kind. */
export function executeIx(a: ExecuteAccounts, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return isLpOrder(a.order) ? executeLpOrderIx(a, program) : executeOrderIx(a, program);
}

/** cancel_expired (opens and closes): signer, owner, user_account, market (writable), position, order. */
export function cancelExpiredIx(signer: PublicKey, o: OrderRef, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [
      meta(signer, true, false),
      meta(o.owner, false, true),
      meta(userAccountAddress(o.owner, o.market, program), false, true),
      meta(o.market, false, true),
      meta(o.position, false, true),
      meta(o.address, false, true),
    ],
    data: Buffer.from(CANCEL_EXPIRED_DISCRIMINATOR),
  });
}

/** cancel_expired_lp (LP orders): signer, owner, user_account, market (read-only), lp_position, order. */
export function cancelExpiredLpIx(signer: PublicKey, o: OrderRef, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [
      meta(signer, true, false),
      meta(o.owner, false, true),
      meta(userAccountAddress(o.owner, o.market, program), false, true),
      meta(o.market, false, false),
      meta(o.position, false, true),
      meta(o.address, false, true),
    ],
    data: Buffer.from(CANCEL_EXPIRED_LP_DISCRIMINATOR),
  });
}

/** cancel_expired or cancel_expired_lp, by the order's kind. */
export function cancelIx(signer: PublicKey, o: OrderRef, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return isLpOrder(o) ? cancelExpiredLpIx(signer, o, program) : cancelExpiredIx(signer, o, program);
}

/**
 * apply_oracle_feed: market (writable), config, new_price_feed (the market's
 * pending_price_feed). No signer: anyone may apply a rotation once
 * `pending_oracle_at` has passed (oracle_admin.rs). Every commit is refused
 * with OracleChangePending while a rotation is due before its deadline, so
 * the executor applies due rotations.
 */
export function applyOracleFeedIx(market: PublicKey, newPriceFeed: PublicKey, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [meta(market, false, true), meta(configAddress(program), false, false), meta(newPriceFeed, false, false)],
    data: Buffer.from(APPLY_ORACLE_FEED_DISCRIMINATOR),
  });
}

/** apply_pool_params: market, lp_pool (writable). No signer: anyone may apply a proposal once `pending_params_at` has passed (pool_admin.rs). */
export function applyPoolParamsIx(market: PublicKey, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [meta(market, false, false), meta(lpPoolAddress(market, program), false, true)],
    data: Buffer.from(APPLY_POOL_PARAMS_DISCRIMINATOR),
  });
}

/** initialize_user: owner (signer, writable, pays the rent), market, user_account (writable), system_program. */
export function initializeUserIx(owner: PublicKey, market: PublicKey, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [meta(owner, true, true), meta(market, false, false), meta(userAccountAddress(owner, market, program), false, true), meta(SystemProgram.programId, false, false)],
    data: Buffer.from(INITIALIZE_USER_DISCRIMINATOR),
  });
}

// --- Events -------------------------------------------------------------------

/** Anchor event discriminators (IDL `events`), for the "Program data:" log lines. */
export const EVENT_DISCRIMINATORS = {
  OrderExecuted: Uint8Array.from([74, 135, 231, 5, 168, 106, 194, 117]),
  OrderNotFilled: Uint8Array.from([148, 238, 198, 193, 208, 196, 39, 54]),
  OrderCancelled: Uint8Array.from([108, 56, 128, 68, 168, 113, 168, 239]),
} as const;

/** `OrderCancelled::CAUSE_*` (events.rs). */
export const CANCEL_CAUSE = { expired: 0, paused: 1, settled: 2, positionGone: 3, claimGone: 4 } as const;
export type CancelCause = keyof typeof CANCEL_CAUSE;
export const CANCEL_CAUSE_NAMES: CancelCause[] = ['expired', 'paused', 'settled', 'positionGone', 'claimGone'];

interface OutcomeHead {
  order: PublicKey;
  owner: PublicKey;
  market: PublicKey;
  position: PublicKey;
  nonce: bigint;
  kind: number;
}

/** An order's outcome as its closing transaction's events tell it. */
export type OrderOutcome =
  | (OutcomeHead & { event: 'OrderExecuted'; executor: PublicKey; targetTime: number; publishTime: number; prevPublishTime: number; oraclePrice: bigint; conf: bigint; fillPrice: bigint; execPrice: bigint; keeperFee: bigint; refund: bigint })
  | (OutcomeHead & { event: 'OrderNotFilled'; executor: PublicKey; reason: number; traderCaused: boolean; targetTime: number; publishTime: number; oraclePrice: bigint; execPrice: bigint; keeperFee: bigint; refund: bigint })
  | (OutcomeHead & { event: 'OrderCancelled'; by: PublicKey; cause: number; refund: bigint });

/** Each event's serialized length, discriminator included (IDL field order; pinned by the self-test). */
export const ORDER_EVENT_LEN = { OrderExecuted: 249, OrderNotFilled: 230, OrderCancelled: 186 } as const;

/**
 * The order events in a transaction's log lines (Anchor's `Program data:
 * <base64>` lines, emitted with `emit!`). Field layouts are the IDL's,
 * pinned by the self-test. Other lines and events are skipped.
 */
export function orderOutcomes(logs: readonly string[] | null | undefined): OrderOutcome[] {
  const out: OrderOutcome[] = [];
  for (const line of logs ?? []) {
    const m = /^Program data: ([A-Za-z0-9+/=]+)$/.exec(line);
    if (!m) continue;
    const d = Buffer.from(m[1], 'base64');
    const is = (disc: Uint8Array, len: number) => d.length >= len && disc.every((b, i) => d[i] === b);
    const key = (at: number) => new PublicKey(d.subarray(at, at + 32));
    const I = (at: number) => Number(d.readBigInt64LE(at));
    const U = (at: number) => d.readBigUInt64LE(at);
    // order, owner, market, position (32 each from 8), nonce (136), kind (144)
    const head = (): OutcomeHead => ({ order: key(8), owner: key(40), market: key(72), position: key(104), nonce: U(136), kind: d[144] });
    if (is(EVENT_DISCRIMINATORS.OrderExecuted, ORDER_EVENT_LEN.OrderExecuted)) {
      out.push({
        ...head(), event: 'OrderExecuted', executor: key(145), targetTime: I(177), publishTime: I(185), prevPublishTime: I(193),
        oraclePrice: U(201), conf: U(209), fillPrice: U(217), execPrice: U(225), keeperFee: U(233), refund: U(241),
      });
    } else if (is(EVENT_DISCRIMINATORS.OrderNotFilled, ORDER_EVENT_LEN.OrderNotFilled)) {
      out.push({
        ...head(), event: 'OrderNotFilled', executor: key(145), reason: d.readUInt32LE(177), traderCaused: d[181] !== 0, targetTime: I(182), publishTime: I(190),
        oraclePrice: U(198), execPrice: U(206), keeperFee: U(214), refund: U(222),
      });
    } else if (is(EVENT_DISCRIMINATORS.OrderCancelled, ORDER_EVENT_LEN.OrderCancelled)) {
      out.push({ ...head(), event: 'OrderCancelled', by: key(145), cause: d[177], refund: U(178) });
    }
  }
  return out;
}
