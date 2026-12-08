import { useCallback, useMemo, useState } from 'react';
import { useConnection } from '@solana/wallet-adapter-react';
import { PublicKey, SystemProgram } from '@solana/web3.js';
import { TOKEN_PROGRAM_ID, getAssociatedTokenAddress } from '@solana/spl-token';
import { BN } from '@anchor-lang/core';
import { usePerpsProgram } from './usePerpsProgram';
import { trackedFromAccount, type RawPendingOrder } from './usePendingOrders';
import {
  getUserAccountPDA,
  getCommodityMarket,
  getVaultPDA,
  getVaultTokenAccountPDA,
  getPendingOrderPDA,
  getOrderPositionPDA,
  getUserReferralPDA,
  getLpPoolPDA,
  commodityForMarket,
  isProgramAccount,
} from '../utils/pda';
import { parseAnchorError, getExplorerUrl } from '../utils/transaction';
import { TradeError, errorCode, errorName, programErrorCode, type ErrorContext } from '../utils/errors';
import {
  acceptablePrice,
  big,
  type IntLike,
  closeExecPrice,
  decodeLpPool,
  decodeMarket,
  houseQuote,
  isSettled,
  profitCloseQuietLeft,
  toUnits,
  triggerAcceptablePrice,
  type LpPoolAccount,
  type MarketState,
} from '../utils/pool';
import { normalizePythPrice, parsePriceUpdateV2 } from '../utils/oracleAccount';
import {
  closeCommitCheck,
  defaultMaxCollateral,
  marginTime,
  openCommitCheck,
  orderTimes,
  validatePrice,
  worstFillPrice,
  type OrderKindName,
  type PriceRejection,
} from '../utils/orders';
import { useMarketStore } from '../stores/marketStore';
import { liveCloseFor, useOrderStore, type TrackedOrder } from '../stores/orderStore';
import {
  PERPS_CORE_PROGRAM_ID,
  USDC_MINT,
  LEVERAGE_DECIMALS,
  DEFAULT_SLIPPAGE_BPS,
  TRIGGER_EXTRA_SLIPPAGE_BPS,
  NETWORK,
} from '../config/program';

export interface TradingState {
  isLoading: boolean;
  error: string | null;
  lastTxSignature: string | null;
}

export { TradeError };

export interface OpenOptions {
  /** Worst execution price to accept (6 dp); default: the house quote ± slippage. */
  acceptablePrice?: bigint;
  /** Most margin to post at the fill price (6 dp); default: `defaultMaxCollateral`. */
  maxCollateral?: bigint;
  slippageBps?: number;
}

export interface CloseOptions {
  /** Price the close is quoted at (USD); default: the app's latest price for the commodity. */
  markPrice?: number;
  /** Worst execution price to accept (6 dp); overrides `slippageBps`. */
  acceptablePrice?: bigint;
  slippageBps?: number;
  /**
   * TP/SL: bound the close at `markPrice` (the trigger's price), `max_impact_bps`
   * plus `TRIGGER_EXTRA_SLIPPAGE_BPS` worse, never 0 (§16.5).
   */
  trigger?: boolean;
  /** The TP/SL trigger committing this close, recorded on the tracked order. */
  triggerId?: string;
}

/** A commit's result: the transaction, and the order now tracked in the order store. */
export interface CommitResult {
  signature: string;
  order: TrackedOrder;
}

/** A close's result: a commit, or on a settled market the immediate close_settled_position. */
export type CloseResult = (CommitResult & { settled?: false }) | { signature: string; settled: true; order?: undefined };

/** The app's latest price (USD) for a commodity, or undefined. */
const latestPrice = (commodity: string | undefined): number | undefined =>
  commodity ? useMarketStore.getState().markets[commodity]?.price || undefined : undefined;

/** USD amount to a u64 BN of 6-dp units, without float artifacts. */
const usdToBn = (amount: number) => new BN(toUnits(amount).toString());
const bn = (x: bigint) => new BN(x.toString());

/** The perps-core error name of a failed call, if any. */
function nameOf(error: unknown): string | undefined {
  const code = programErrorCode(error);
  return code === undefined ? undefined : errorName(code);
}

/** A local refusal, explained as the program's error would be. */
function refuse(name: string, ctx: ErrorContext): never {
  throw new TradeError(parseAnchorError({ code: errorCode(name) ?? 0 }, ctx), name);
}

/**
 * Seconds a commit may land after the cluster time it was checked at: the
 * local pre-check is repeated this much later, so an order whose t* would
 * fall past a close by the time the transaction lands is refused before
 * signing rather than on chain.
 */
export const COMMIT_SLACK_SECS = 5;

const SYSVAR_CLOCK = new PublicKey('SysvarC1ock11111111111111111111111111111111');

/** What every commit reads first: the market, its pool, the owner's account, the pinned feed and the cluster clock. */
interface OrderContext {
  marketPda: PublicKey;
  poolPda: PublicKey;
  market: MarketState;
  pool: LpPoolAccount;
  pythPriceFeed: PublicKey;
  /** The owner's UserAccount, null if it does not exist. */
  user: {
    pda: PublicKey;
    orderNonce: bigint;
    collateralBalance: bigint;
    houseEntryNotional: bigint;
    pendingHouseNotional: bigint;
  } | null;
  /** The pinned feed's publish time (p_c) and price (6 dp). */
  anchorPublishTime: number;
  mark: bigint;
  /**
   * Why the program would refuse the pinned price (`read_pinned_anchor`
   * runs `validate_price` under the market's limits right after the
   * account constraints, before the times or any rule), null if it accepts
   * it. commit_order and commit_close refuse with it in that place;
   * close_settled_position reads no price.
   */
  priceRejection: PriceRejection | null;
  /** Cluster unix time (the Clock sysvar). */
  now: number;
}

type Program = NonNullable<ReturnType<typeof usePerpsProgram>['program']>;

async function readOrderContext(program: Program, owner: PublicKey, marketPda: PublicKey): Promise<OrderContext> {
  const [poolPda] = getLpPoolPDA(marketPda);
  const [userPda] = getUserAccountPDA(owner, marketPda);
  const [rawMarket, rawPool, rawUser] = await Promise.all([
    program.account.market.fetch(marketPda),
    program.account.lpPool.fetch(poolPda),
    program.account.userAccount.fetchNullable(userPda),
  ]);
  // The market's pinned feed (Market.pyth_price_feed; perps-core refuses any other key)
  const pythPriceFeed = (rawMarket as { pythPriceFeed: PublicKey }).pythPriceFeed;
  const [feedInfo, clockInfo] = await program.provider.connection.getMultipleAccountsInfo([pythPriceFeed, SYSVAR_CLOCK]);
  const parsed = feedInfo ? parsePriceUpdateV2(feedInfo.data) : null;
  const mark = parsed?.ok ? normalizePythPrice(parsed.update.price, parsed.update.exponent) : null;
  if (!parsed?.ok || mark === null) throw new TradeError("The market's price feed cannot be read; try again shortly.");
  const now = clockInfo && clockInfo.data.length >= 40
    ? Number(new DataView(clockInfo.data.buffer, clockInfo.data.byteOffset, clockInfo.data.byteLength).getBigInt64(32, true))
    : Math.floor(Date.now() / 1000);
  const u = rawUser as Record<string, unknown> | null;
  const market = decodeMarket(rawMarket as Record<string, unknown>);
  const checked = validatePrice(parsed.update.price, parsed.update.conf, parsed.update.exponent, market);
  return {
    marketPda,
    poolPda,
    market,
    pool: decodeLpPool(rawPool as Record<string, unknown>),
    pythPriceFeed,
    user: u
      ? {
          pda: userPda,
          orderNonce: big(u.orderNonce as IntLike),
          collateralBalance: big(u.collateralBalance as IntLike),
          houseEntryNotional: big(u.houseEntryNotional as IntLike),
          pendingHouseNotional: big(u.pendingHouseNotional as IntLike),
        }
      : null,
    anchorPublishTime: Number(parsed.update.publishTime),
    mark,
    priceRejection: checked.ok ? null : checked.error,
    now,
  };
}

/**
 * The order just committed, read back from its account (its t*, deadline and
 * reserve as the program set them). An order already executed by the time
 * this runs is tracked from the commit's own estimate; the poller resolves it.
 */
async function trackCommitted(
  program: Program,
  orderPda: PublicKey,
  fallback: Omit<TrackedOrder, 'phase' | 'submittedAtMs'>,
  submittedAtMs: number
): Promise<TrackedOrder> {
  let order: TrackedOrder = { ...fallback, phase: 'committed', submittedAtMs };
  try {
    const raw = (await program.account.pendingOrder.fetchNullable(orderPda)) as unknown as RawPendingOrder | null;
    if (raw) order = trackedFromAccount(orderPda.toBase58(), raw, submittedAtMs, { signature: fallback.signature, triggerId: fallback.triggerId });
  } catch (err) {
    console.warn('Could not read the committed order back:', err);
  }
  useOrderStore.getState().track(order);
  return order;
}

export function useTrading() {
  const { connection } = useConnection();
  const { program, publicKey, connected } = usePerpsProgram();
  const { selectedCommodity } = useMarketStore();
  // Deposits, withdrawals and new positions go to the selected commodity's market
  const marketPda = useMemo(() => getCommodityMarket(selectedCommodity.id), [selectedCommodity.id]);

  const [state, setState] = useState<TradingState>({
    isLoading: false,
    error: null,
    lastTxSignature: null,
  });

  /**
   * Check if user account exists on-chain
   */
  const checkUserAccountExists = useCallback(async (): Promise<boolean> => {
    if (!publicKey || !connection) return false;

    const [userAccountPda] = getUserAccountPDA(publicKey, marketPda);
    return isProgramAccount(await connection.getAccountInfo(userAccountPda));
  }, [publicKey, connection, marketPda]);

  /**
   * Check if market exists on-chain
   */
  const checkMarketExists = useCallback(async (): Promise<boolean> => {
    if (!connection) return false;

    return isProgramAccount(await connection.getAccountInfo(marketPda));
  }, [connection, marketPda]);

  /**
   * Initialize user account if it doesn't exist
   */
  const initializeUserIfNeeded = useCallback(async (): Promise<void> => {
    if (!program || !publicKey) {
      throw new Error('Wallet not connected');
    }

    const exists = await checkUserAccountExists();
    if (exists) return;

    const [userAccountPda] = getUserAccountPDA(publicKey, marketPda);

    await program.methods
      .initializeUser()
      .accounts({
        owner: publicKey,
        market: marketPda,
        userAccount: userAccountPda,
        systemProgram: SystemProgram.programId,
      })
      .rpc();
  }, [program, publicKey, marketPda, checkUserAccountExists]);

  /**
   * Deposit collateral (USDC) to user account
   */
  const depositCollateral = useCallback(
    async (amount: number): Promise<string> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));

      try {
        await initializeUserIfNeeded();

        const [userAccountPda] = getUserAccountPDA(publicKey, marketPda);
        const [vaultPda] = getVaultPDA(marketPda);
        const [vaultTokenAccountPda] = getVaultTokenAccountPDA(marketPda);

        const userTokenAccount = await getAssociatedTokenAddress(
          USDC_MINT,
          publicKey
        );

        const signature = await program.methods
          .depositCollateral(usdToBn(amount))
          .accounts({
            owner: publicKey,
            userAccount: userAccountPda,
            market: marketPda,
            vault: vaultPda,
            vaultTokenAccount: vaultTokenAccountPda,
            userTokenAccount,
            tokenProgram: TOKEN_PROGRAM_ID,
            lpPool: getLpPoolPDA(marketPda)[0],
          })
          .rpc();

        setState(prev => ({
          ...prev,
          isLoading: false,
          lastTxSignature: signature,
        }));

        return signature;
      } catch (error) {
        const errorMessage = parseAnchorError(error, { action: 'deposit' });
        console.error('Deposit failed:', error);
        setState(prev => ({
          ...prev,
          isLoading: false,
          error: errorMessage,
        }));
        throw new Error(errorMessage);
      }
    },
    [program, publicKey, marketPda, initializeUserIfNeeded]
  );

  /**
   * Withdraw collateral (USDC) from user account. Collateral reserved by
   * pending orders is not in the free balance and cannot be withdrawn.
   */
  const withdrawCollateral = useCallback(
    async (amount: number): Promise<string> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));

      try {
        const [userAccountPda] = getUserAccountPDA(publicKey, marketPda);
        const [vaultPda] = getVaultPDA(marketPda);
        const [vaultTokenAccountPda] = getVaultTokenAccountPDA(marketPda);

        const userTokenAccount = await getAssociatedTokenAddress(
          USDC_MINT,
          publicKey
        );

        const signature = await program.methods
          .withdrawCollateral(usdToBn(amount))
          .accounts({
            owner: publicKey,
            userAccount: userAccountPda,
            market: marketPda,
            vault: vaultPda,
            vaultTokenAccount: vaultTokenAccountPda,
            userTokenAccount,
            tokenProgram: TOKEN_PROGRAM_ID,
            lpPool: getLpPoolPDA(marketPda)[0],
          })
          .rpc();

        setState(prev => ({
          ...prev,
          isLoading: false,
          lastTxSignature: signature,
        }));

        return signature;
      } catch (error) {
        const errorMessage = parseAnchorError(error, { action: 'withdraw' });
        console.error('Withdraw failed:', error);
        setState(prev => ({
          ...prev,
          isLoading: false,
          error: errorMessage,
        }));
        throw new Error(errorMessage);
      }
    },
    [program, publicKey, marketPda]
  );

  /**
   * Commit an open against the house (the market's LP pool; docs/lp-pool.md
   * D57). It fills later, at the first Pyth update published at or after its
   * target time t*, executed by a keeper, never by the trader. The order and
   * its Opening Position are seeded by the account's next order nonce, never
   * by `Market.total_positions`. Defaults: the worst price is the house quote
   * at the app's latest price, `slippageBps` worse; the max collateral covers
   * every fill up to it (`defaultMaxCollateral`). The program's commit
   * refusals are checked first, at the cluster clock and again a few
   * seconds later (`COMMIT_SLACK_SECS`), so a refusal shows before signing.
   */
  const commitOpen = useCallback(
    async (side: 'long' | 'short', size: number, leverage: number, options: OpenOptions = {}): Promise<CommitResult> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));

      try {
        const ctx = await readOrderContext(program, publicKey, marketPda);
        // No account in this market means no collateral to reserve
        if (!ctx.user) refuse('InsufficientCollateral', { action: 'open' });
        const { market: m, pool } = ctx;
        // The market's constraints, then the pinned price (read_pinned_anchor),
        // before the times and the quote below: commit_order's order
        const first = isSettled(m) ? 'MarketSettled' : m.isPaused ? 'MarketPaused' : ctx.priceRejection;
        if (first) refuse(first, { action: 'open' });
        const isLong = side === 'long';
        const sizeUnits = toUnits(size);
        const lev = BigInt(Math.round(leverage * Math.pow(10, LEVERAGE_DECIMALS)));
        const slippage = options.slippageBps ?? DEFAULT_SLIPPAGE_BPS;

        const times = orderTimes(m, ctx.now, ctx.anchorPublishTime);
        if (!times.ok) refuse('ClockBehindFeed', { action: 'open' });
        const at = marginTime(m, times.tStar, times.execDeadline);
        let bound = options.acceptablePrice;
        let maxCollateral = options.maxCollateral;
        if (bound === undefined || maxCollateral === undefined) {
          const price = latestPrice(selectedCommodity.id);
          const quote = houseQuote(m, pool, isLong, sizeUnits, lev, price ? toUnits(price) : ctx.mark, at);
          if (!quote.ok) refuse(quote.error, { action: 'open' });
          bound ??= acceptablePrice(isLong, quote.value.exec, slippage);
          const worst = worstFillPrice(isLong, quote.value.exec, bound, slippage);
          maxCollateral ??= defaultMaxCollateral(m, pool, sizeUnits, lev, worst, times.tStar, times.execDeadline) ?? undefined;
          if (maxCollateral === undefined) refuse('ExcessiveLeverage', { action: 'open' });
        }

        const params = { isLong, size: sizeUnits, leverage: lev, acceptablePrice: bound, maxCollateral };
        let reserved = 0n;
        for (const t of [ctx.now, ctx.now + COMMIT_SLACK_SECS]) {
          const check = openCommitCheck(m, pool, ctx.user, params, ctx.anchorPublishTime, ctx.mark, t, ctx.priceRejection);
          if (!check.ok) refuse(check.error, { action: 'open' });
          if (t === ctx.now) reserved = check.reserved;
        }

        const nonce = ctx.user.orderNonce + 1n;
        const [orderPda] = getPendingOrderPDA(publicKey, marketPda, nonce);
        const [positionPda] = getOrderPositionPDA(publicKey, marketPda, nonce);
        const submittedAtMs = Date.now();
        const signature = await program.methods
          .commitOrder({
            nonce: bn(nonce),
            side: isLong ? 0 : 1,
            size: bn(sizeUnits),
            leverage: Number(lev),
            acceptablePrice: bn(bound),
            maxCollateral: bn(maxCollateral),
          })
          .accounts({
            owner: publicKey,
            userAccount: ctx.user.pda,
            market: marketPda,
            lpPool: ctx.poolPda,
            pythPriceFeed: ctx.pythPriceFeed,
            order: orderPda,
            position: positionPda,
            systemProgram: SystemProgram.programId,
          })
          .rpc();

        const order = await trackCommitted(
          program,
          orderPda,
          {
            address: orderPda.toBase58(),
            owner: publicKey.toBase58(),
            market: marketPda.toBase58(),
            commodity: selectedCommodity.id,
            kind: 'open',
            position: positionPda.toBase58(),
            nonce: nonce.toString(),
            isLong,
            size: sizeUnits,
            acceptablePrice: bound,
            maxCollateral,
            reserved,
            keeperFee: m.keeperFee,
            committedAt: ctx.now,
            targetTime: times.tStar,
            execDeadline: times.execDeadline,
            signature,
          },
          submittedAtMs
        );

        setState(prev => ({ ...prev, isLoading: false, lastTxSignature: signature }));
        return { signature, order };
      } catch (error) {
        const errorMessage = error instanceof TradeError ? error.message : parseAnchorError(error, { action: 'open' });
        console.error('Open order failed:', error);
        setState(prev => ({ ...prev, isLoading: false, error: errorMessage }));
        throw error instanceof TradeError ? error : new TradeError(errorMessage, nameOf(error));
      }
    },
    [program, publicKey, selectedCommodity, marketPda]
  );

  /**
   * Add collateral from the trader's free balance to an open position.
   */
  const addMargin = useCallback(
    async (positionAddress: string, amount: number): Promise<string> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));

      try {
        const positionPubkey = new PublicKey(positionAddress);
        const positionAccount = await program.account.position.fetch(positionPubkey);
        const positionMarket = positionAccount.market as PublicKey;
        const [userAccountPda] = getUserAccountPDA(publicKey, positionMarket);

        const signature = await program.methods
          .addMargin(usdToBn(amount))
          .accounts({
            owner: publicKey,
            userAccount: userAccountPda,
            market: positionMarket,
            position: positionPubkey,
            lpPool: getLpPoolPDA(positionMarket)[0],
          })
          .rpc();

        setState(prev => ({ ...prev, isLoading: false, lastTxSignature: signature }));
        return signature;
      } catch (error) {
        const errorMessage = parseAnchorError(error, { action: 'margin' });
        console.error('Add margin failed:', error);
        setState(prev => ({ ...prev, isLoading: false, error: errorMessage }));
        throw new TradeError(errorMessage, nameOf(error));
      }
    },
    [program, publicKey]
  );

  /**
   * Close a whole position. On a settled market it closes at once at the
   * settlement price (close_settled_position, credited to the collateral
   * balance). Otherwise it commits a close order (commit_close, D57): the
   * position is close-pending until an executor fills it at the first
   * update at or after t*, and the payout goes to the collateral balance,
   * never to a token account. The owner's UserReferral is always passed, and
   * the code it names when there is one, so the referral is snapshotted at
   * commit; the executor passes the referrer's account (D57 (9)).
   */
  const commitClose = useCallback(
    async (positionAddress: string, options: CloseOptions = {}): Promise<CloseResult> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));
      // For explaining a failure: the market and pool as fetched for the close
      let fetched: { market: MarketState; pool: LpPoolAccount; now: number } | null = null;

      try {
        const positionPubkey = new PublicKey(positionAddress);
        const positionAccount = (await program.account.position.fetch(positionPubkey)) as Record<string, unknown>;
        const posMarket = positionAccount.market as PublicKey;
        const ctx = await readOrderContext(program, publicKey, posMarket);
        const { market: m, pool } = ctx;
        fetched = { market: m, pool, now: ctx.now };
        if (!ctx.user) throw new TradeError('Your account in this market could not be read; try again.');

        if (isSettled(m)) {
          const signature = await program.methods
            .closeSettledPosition()
            .accounts({
              signer: publicKey,
              market: posMarket,
              lpPool: ctx.poolPda,
              position: positionPubkey,
              positionOwner: publicKey,
              userAccount: ctx.user.pda,
            })
            .rpc();
          setState(prev => ({ ...prev, isLoading: false, lastTxSignature: signature }));
          return { signature, settled: true };
        }

        // Closing a long sells into the skew, closing a short buys
        const isLong = 'long' in ((positionAccount.side as object) ?? {});
        const status = Object.keys((positionAccount.status as object) ?? {})[0] as 'open' | 'opening' | 'closed' | 'liquidated';
        const size = big(positionAccount.size as IntLike);
        const closeOrderNonce = big(positionAccount.closeOrderNonce as IntLike);
        if (liveCloseFor(useOrderStore.getState().orders, positionAddress)) refuse('ClosePending', { action: 'close' });

        let bound = options.acceptablePrice;
        if (bound === undefined) {
          const price = options.markPrice ?? latestPrice(commodityForMarket(posMarket));
          const oracle = price ? toUnits(price) : ctx.mark;
          if (options.trigger) {
            bound = triggerAcceptablePrice(m, pool, isLong, oracle, TRIGGER_EXTRA_SLIPPAGE_BPS);
          } else {
            const exec = closeExecPrice(m, pool, isLong, size, oracle);
            if (exec === null || exec <= 0n) throw new TradeError('Cannot price this close.');
            bound = acceptablePrice(!isLong, exec, options.slippageBps ?? DEFAULT_SLIPPAGE_BPS);
          }
        }

        const position = { isLong, size, status, closeOrderNonce };
        let checked: { tStar: number; execDeadline: number; reserved: bigint } | null = null;
        for (const t of [ctx.now, ctx.now + COMMIT_SLACK_SECS]) {
          const check = closeCommitCheck(m, pool, position, ctx.user.collateralBalance, ctx.anchorPublishTime, ctx.mark, t, ctx.priceRejection);
          if (!check.ok) refuse(check.error, { action: 'close' });
          checked ??= check;
        }

        // The referral is the owner's to declare, not the executor's: the
        // UserReferral PDA always, and the code it names when it exists
        const [userReferral] = getUserReferralPDA(publicKey);
        const applied = (await program.account.userReferral.fetchNullable(userReferral)) as { referralCode: PublicKey } | null;

        const nonce = ctx.user.orderNonce + 1n;
        const [orderPda] = getPendingOrderPDA(publicKey, posMarket, nonce);
        const submittedAtMs = Date.now();
        const signature = await program.methods
          .commitClose({ nonce: bn(nonce), acceptablePrice: bn(bound) })
          .accounts({
            owner: publicKey,
            userAccount: ctx.user.pda,
            market: posMarket,
            lpPool: ctx.poolPda,
            position: positionPubkey,
            pythPriceFeed: ctx.pythPriceFeed,
            order: orderPda,
            userReferral,
            // Anchor encodes an absent optional account as the program's own id
            referralCode: applied?.referralCode ?? PERPS_CORE_PROGRAM_ID,
            systemProgram: SystemProgram.programId,
          })
          .rpc();

        const order = await trackCommitted(
          program,
          orderPda,
          {
            address: orderPda.toBase58(),
            owner: publicKey.toBase58(),
            market: posMarket.toBase58(),
            commodity: commodityForMarket(posMarket) ?? 'UNKNOWN',
            kind: 'close',
            position: positionAddress,
            nonce: nonce.toString(),
            isLong,
            size,
            acceptablePrice: bound,
            maxCollateral: 0n,
            reserved: checked!.reserved,
            keeperFee: m.keeperFee,
            committedAt: ctx.now,
            targetTime: checked!.tStar,
            execDeadline: checked!.execDeadline,
            signature,
            triggerId: options.triggerId,
          },
          submittedAtMs
        );

        setState(prev => ({ ...prev, isLoading: false, lastTxSignature: signature }));
        return { signature, order };
      } catch (error) {
        const name = error instanceof TradeError ? error.programError : nameOf(error);
        const context: ErrorContext = { action: 'close' };
        if (name === 'ProfitCloseQuiet' && fetched) {
          context.quietLeft = profitCloseQuietLeft(fetched.market, fetched.pool, fetched.now);
        }
        const errorMessage = error instanceof TradeError ? error.message : parseAnchorError(error, context);
        console.error('Close order failed:', error);
        setState(prev => ({ ...prev, isLoading: false, error: errorMessage }));
        throw error instanceof TradeError ? error : new TradeError(errorMessage, name, context.quietLeft);
      }
    },
    [program, publicKey]
  );

  /**
   * Cancel an order nobody executed (cancel_expired, or cancel_expired_lp
   * for the LP kinds): anyone may, the owner included, once the cluster
   * clock reaches its deadline, or earlier when the market was settled
   * (and, for opens and deposits, paused) since the commit, or a close's
   * position is gone. The whole reserve returns, with no fee. The outcome
   * arrives through the order store like any other.
   */
  const cancelOrder = useCallback(
    async (order: Pick<TrackedOrder, 'address' | 'owner' | 'market' | 'position'> & { kind: OrderKindName }): Promise<string> => {
      if (!program || !publicKey) {
        throw new Error('Wallet not connected');
      }

      setState(prev => ({ ...prev, isLoading: true, error: null }));
      try {
        const owner = new PublicKey(order.owner);
        const market = new PublicKey(order.market);
        const [userAccount] = getUserAccountPDA(owner, market);
        const lp = order.kind === 'lpDeposit' || order.kind === 'lpWithdraw';
        const signature = lp
          ? await program.methods
              .cancelExpiredLp()
              .accounts({
                signer: publicKey,
                owner,
                userAccount,
                market,
                lpPosition: new PublicKey(order.position),
                order: new PublicKey(order.address),
              })
              .rpc()
          : await program.methods
              .cancelExpired()
              .accounts({
                signer: publicKey,
                owner,
                userAccount,
                market,
                position: new PublicKey(order.position),
                order: new PublicKey(order.address),
              })
              .rpc();
        setState(prev => ({ ...prev, isLoading: false, lastTxSignature: signature }));
        return signature;
      } catch (error) {
        const errorMessage = parseAnchorError(error, { action: 'cancel' });
        console.error('Cancel failed:', error);
        setState(prev => ({ ...prev, isLoading: false, error: errorMessage }));
        throw new TradeError(errorMessage, nameOf(error));
      }
    },
    [program, publicKey]
  );

  /**
   * Clear error state
   */
  const clearError = useCallback(() => {
    setState(prev => ({ ...prev, error: null }));
  }, []);

  return {
    // State
    isLoading: state.isLoading,
    error: state.error,
    lastTxSignature: state.lastTxSignature,
    connected,

    // Actions
    checkUserAccountExists,
    checkMarketExists,
    initializeUserIfNeeded,
    depositCollateral,
    withdrawCollateral,
    commitOpen,
    commitClose,
    cancelOrder,
    addMargin,
    clearError,

    // Helpers
    getExplorerUrl: (signature: string) => getExplorerUrl(signature, NETWORK),
  };
}
