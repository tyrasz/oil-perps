import { useCallback, useEffect, useMemo, useState } from 'react';
import { PublicKey, SystemProgram, type TransactionInstruction } from '@solana/web3.js';
import { clusterUnixTime, ensureFundingCurrent } from '../utils/fundingCrank';
import { TOKEN_PROGRAM_ID, getAssociatedTokenAddress } from '@solana/spl-token';
import { BN } from '@anchor-lang/core';
import { usePerpsProgram } from './usePerpsProgram';
import { useLpPool } from './useLpPool';
import { trackedFromAccount, type RawPendingOrder } from './usePendingOrders';
import { useMarketStore } from '../stores/marketStore';
import { useOrderStore, type TrackedOrder } from '../stores/orderStore';
import {
  getLpPositionPDA,
  getPendingOrderPDA,
  getUserAccountPDA,
  getVaultPDA,
  getVaultTokenAccountPDA,
  LP_CLASS_COMMON,
} from '../utils/pda';
import {
  big,
  type IntLike,
  decodeLpPool,
  decodeLpPosition,
  decodeMarket,
  depositShares,
  isSettled,
  lpGates,
  poolView,
  toUnits,
  withdrawalRequest,
  type LpGates,
  type LpPositionAccount,
  type WithdrawalRequest,
} from '../utils/pool';
import { navPerShare, redeemValue, type PoolView } from '../utils/poolMath';
import { normalizePythPrice, parsePriceUpdateV2 } from '../utils/oracleAccount';
import { lpClaimCommitCheck, lpDepositCommitCheck, minDelay, validatePrice } from '../utils/orders';
import { COMMIT_SLACK_SECS } from './useTrading';
import { parseAnchorError } from '../utils/transaction';
import { LP_DEPOSIT_SLIPPAGE_BPS } from '../config/program';
import { TradeError, errorCode, type ErrorContext } from '../utils/errors';

const nowSecs = () => Math.floor(Date.now() / 1000);

/** A local refusal, explained as the program's error would be. */
function refuse(name: string, ctx: ErrorContext): never {
  throw new TradeError(parseAnchorError({ code: errorCode(name) ?? 0 }, ctx), name);
}

/**
 * The selected market's LP pool (perps-core, docs/lp-pool.md §9): the house
 * counterparty of every trade. LPs deposit at NAV_mint, request a withdrawal
 * (which starts the delay and fixes its value), then claim it at the lower of
 * that value and the value at claim time, within the claim window.
 *
 * Deposits and claims are delayed orders through the LP's UserAccount in the
 * market (D57 (8)): a deposit moves USDC into the collateral balance and
 * reserves it, and mints shares at the first price update at or after its t*
 * (a miss returns the reserve to the balance); a claim pays into the
 * collateral balance, which the Collateral panel withdraws. A keeper
 * executes both. Only the pool's seed deposit (no LPs yet) and a settled
 * market's claim stay immediate (lp_deposit, lp_withdraw).
 */
export function useVault() {
  const { program, publicKey } = usePerpsProgram();
  const selectedCommodity = useMarketStore((s) => s.selectedCommodity);
  const feedPrice = useMarketStore((s) => s.markets[s.selectedCommodity.id]?.price);
  const { data, error: poolError, refresh: refreshPool } = useLpPool(selectedCommodity.id);
  const [lpPosition, setLpPosition] = useState<LpPositionAccount | null>(null);
  const [lpPositionExists, setLpPositionExists] = useState(false);
  const [isLoading, setIsLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [now, setNow] = useState(nowSecs);

  useEffect(() => {
    const id = setInterval(() => setNow(nowSecs()), 15_000);
    return () => clearInterval(id);
  }, []);

  const lpPositionPda = useMemo(
    () => (data && publicKey ? getLpPositionPDA(data.poolAddress, publicKey, LP_CLASS_COMMON)[0] : null),
    [data, publicKey]
  );

  const fetchLpPosition = useCallback(async () => {
    if (!program || !lpPositionPda) {
      setLpPosition(null);
      setLpPositionExists(false);
      return;
    }
    try {
      const raw = await program.account.lpPosition.fetchNullable(lpPositionPda);
      setLpPositionExists(!!raw);
      setLpPosition(raw ? decodeLpPosition(raw as Record<string, unknown>) : null);
    } catch (err) {
      console.error('Error fetching LP position:', err);
    }
  }, [program, lpPositionPda]);

  useEffect(() => {
    fetchLpPosition();
    const id = setInterval(fetchLpPosition, 15_000);
    return () => clearInterval(id);
  }, [fetchLpPosition]);

  const refresh = useCallback(async () => {
    await Promise.all([refreshPool(), fetchLpPosition()]);
  }, [refreshPool, fetchLpPosition]);

  // Valuation at the settlement price once settled, else the latest price
  const market = data?.market ?? null;
  const pool = data?.pool ?? null;
  const mark = market && isSettled(market) ? market.settlementPrice : feedPrice ? toUnits(feedPrice) : null;
  const view: PoolView | null = useMemo(
    () => (market && pool && mark ? poolView(pool, market, mark, now) : null),
    [market, pool, mark, now]
  );
  // The flows' gates now and at the fill time of an order committed now
  // (its t* is a few seconds later, D57): an order is refused when either
  // fails. Funding is no gate for orders (execution cranks it) but stays one
  // for the immediate request.
  const gates: LpGates | null = useMemo(() => {
    if (!market || !pool) return null;
    const g = lpGates(market, pool, view, now);
    const later = lpGates(market, pool, view, now + minDelay(market) + COMMIT_SLACK_SECS);
    const both = (a: string[], b: string[]) => [...new Set([...a, ...b])];
    return { ...g, deposit: both(g.deposit, later.deposit), withdraw: both(g.withdraw, later.withdraw), inQuiet: g.inQuiet || later.inQuiet, inWindow: g.inWindow || later.inWindow };
  }, [market, pool, view, now]);
  const request: WithdrawalRequest | null = useMemo(
    () => (market && pool && lpPosition ? withdrawalRequest(market, pool, lpPosition, view, now) : null),
    [market, pool, lpPosition, view, now]
  );

  /**
   * Accounts every LP instruction shares, after making funding current. LP
   * flows fail FundingStale unless funding is current, and update_funding
   * fails FundingNotDue unless a period is due; any trade cranks funding
   * inline (D40), so the 15 s snapshot and the browser clock cannot decide
   * between the two. ensureFundingCurrent re-reads the Market and the
   * cluster clock, waits out a boundary that is too close to call, and
   * cranks in its own transaction (ignoring FundingNotDue) so the LP
   * instruction never reverts because of the crank.
   */
  const context = useCallback(async () => {
    if (!program || !publicKey || !data || !lpPositionPda) throw new Error('Wallet not connected');
    // The pool and the market's pinned feed as they are now, not the
    // snapshot useLpPool refreshes every 15 s: whether the pool has LPs
    // picks the seed deposit, and perps-core refuses any feed key but the
    // market's current one, which a rotation changes
    const [rawMarket, rawPool] = await Promise.all([program.account.market.fetch(data.marketAddress), program.account.lpPool.fetchNullable(data.poolAddress)]);
    if (!rawPool) throw new Error('This market has no LP pool');
    const pool = decodeLpPool(rawPool as Record<string, unknown>);
    const pythPriceFeed = (rawMarket as { pythPriceFeed: PublicKey }).pythPriceFeed;
    const connection = program.provider.connection;
    const fresh = await ensureFundingCurrent({
      fetchMarket: async () => decodeMarket((await program.account.market.fetch(data.marketAddress)) as Record<string, unknown>),
      chainNow: () => clusterUnixTime(connection),
      fallbackNow: nowSecs,
      sendCrank: () =>
        program.methods.updateFunding().accounts({ keeper: publicKey, market: data.marketAddress, pythPriceFeed }).rpc(),
      sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
    });
    const g = lpGates(fresh.market, pool, null, fresh.now);
    return { program, publicKey, data, pool, lpPositionPda, pythPriceFeed, gates: g };
  }, [program, publicKey, data, lpPositionPda]);

  const run = useCallback(
    async (action: ErrorContext['action'], send: () => Promise<string>, gates?: LpGates) => {
      setIsLoading(true);
      setError(null);
      try {
        const sig = await send();
        await refresh();
        return sig;
      } catch (err) {
        console.error(`${action} failed:`, err);
        const message = parseAnchorError(err, {
          action,
          inWindow: gates?.inWindow,
          inQuiet: gates?.inQuiet,
          settledQuiet: gates?.settledQuiet,
          quietSecs: data?.pool ? Number(data.pool.params.lpReopenQuietSecs) : undefined,
        });
        setError(message);
        throw new Error(message);
      } finally {
        setIsLoading(false);
      }
    },
    [refresh, data]
  );

  /**
   * What an LP order reads first, all fresh (not useLpPool's 15 s
   * snapshot): the market, its pool, the LP's UserAccount (and whether it
   * exists), the market's current pinned feed (its key, publish time and
   * price, and whether the program would refuse that price) and the
   * cluster clock.
   */
  const orderContext = useCallback(async () => {
    if (!program || !publicKey || !data || !lpPositionPda) throw new Error('Wallet not connected');
    const connection = program.provider.connection;
    const [userPda] = getUserAccountPDA(publicKey, data.marketAddress);
    const [rawMarket, rawPool, rawUser, chainNow] = await Promise.all([
      program.account.market.fetch(data.marketAddress),
      program.account.lpPool.fetchNullable(data.poolAddress),
      program.account.userAccount.fetchNullable(userPda),
      clusterUnixTime(connection),
    ]);
    if (!rawPool) throw new Error('This market has no LP pool');
    // The market's pinned feed now: a rotation changes it, and the commits refuse any other key
    const pythPriceFeed = (rawMarket as { pythPriceFeed: PublicKey }).pythPriceFeed;
    const feedInfo = await connection.getAccountInfo(pythPriceFeed);
    const parsed = feedInfo ? parsePriceUpdateV2(feedInfo.data) : null;
    if (!parsed?.ok) throw new TradeError("The market's price feed cannot be read; try again shortly.");
    const market = decodeMarket(rawMarket as Record<string, unknown>);
    const checked = validatePrice(parsed.update.price, parsed.update.conf, parsed.update.exponent, market);
    const u = rawUser as Record<string, unknown> | null;
    return {
      program,
      publicKey,
      data,
      pool: decodeLpPool(rawPool as Record<string, unknown>),
      market,
      pythPriceFeed,
      lpPositionPda,
      userPda,
      userExists: !!u,
      orderNonce: u ? big(u.orderNonce as IntLike) : 0n,
      freeBalance: u ? big(u.collateralBalance as IntLike) : 0n,
      anchorPublishTime: Number(parsed.update.publishTime),
      mark: normalizePythPrice(parsed.update.price, parsed.update.exponent),
      /** commit_lp_withdraw's `read_pinned_anchor` refusal of the pinned price, after MarketSettled (commit_lp_deposit reads no price) */
      priceRejection: checked.ok ? null : checked.error,
      now: chainNow ?? nowSecs(),
    };
  }, [program, publicKey, data, lpPositionPda]);

  /** The LP's UserAccount, created first when missing (LP orders go through it, D57 (8)). */
  const initUserIx = useCallback(
    async (c: { program: NonNullable<typeof program>; publicKey: PublicKey; data: NonNullable<typeof data>; userPda: PublicKey; userExists: boolean }) =>
      c.userExists
        ? []
        : [
            await c.program.methods
              .initializeUser()
              .accounts({ owner: c.publicKey, market: c.data.marketAddress, userAccount: c.userPda, systemProgram: SystemProgram.programId })
              .instruction(),
          ],
    []
  );

  /** Track an LP order just committed, read back from its account. */
  const trackLp = useCallback(
    async (orderPda: PublicKey, fallback: Omit<TrackedOrder, 'phase' | 'submittedAtMs'>, submittedAtMs: number) => {
      let order: TrackedOrder = { ...fallback, phase: 'committed', submittedAtMs };
      try {
        const raw = (await program?.account.pendingOrder.fetchNullable(orderPda)) as unknown as RawPendingOrder | null;
        if (raw) order = trackedFromAccount(orderPda.toBase58(), raw, submittedAtMs, { signature: fallback.signature });
      } catch (err) {
        console.warn('Could not read the committed order back:', err);
      }
      useOrderStore.getState().track(order);
      return order;
    },
    [program]
  );

  /**
   * The pool's seed deposit: immediate (lp_deposit) and only into a pool
   * with no LPs yet, which no order can fill (D11, D57 (8)).
   */
  const seedDeposit = useCallback(
    async (amount: number) => {
      const c = await context();
      if (c.pool.lpShares > 0n) throw new Error('The pool is seeded: later deposits are orders.');
      return run('lpDeposit', async () => {
        const amountUnits = toUnits(amount);
        const expected = view ? depositShares(c.pool, view, amountUnits) : null;
        const minShares = expected ? (expected * BigInt(10_000 - LP_DEPOSIT_SLIPPAGE_BPS)) / 10_000n : 1n;
        const pre: TransactionInstruction[] = [];
        if (!lpPositionExists) {
          pre.unshift(
            await c.program.methods
              .initLpPosition(LP_CLASS_COMMON)
              .accounts({
                owner: c.publicKey,
                lpPool: c.data.poolAddress,
                lpPosition: c.lpPositionPda,
                systemProgram: SystemProgram.programId,
              })
              .instruction()
          );
        }
        const ownerTokenAccount = await getAssociatedTokenAddress(c.data.marketCollateralMint, c.publicKey);
        return c.program.methods
          .lpDeposit(new BN(amountUnits.toString()), new BN((minShares > 0n ? minShares : 1n).toString()))
          .accounts({
            owner: c.publicKey,
            market: c.data.marketAddress,
            lpPool: c.data.poolAddress,
            lpPosition: c.lpPositionPda,
            vaultTokenAccount: getVaultTokenAccountPDA(c.data.marketAddress)[0],
            ownerTokenAccount,
            pythPriceFeed: c.pythPriceFeed,
            tokenProgram: TOKEN_PROGRAM_ID,
          })
          .preInstructions(pre)
          .rpc();
      }, c.gates);
    },
    [context, run, view, lpPositionExists]
  );

  /**
   * Deposit `amount` USDC. Into a pool with LPs this is an order
   * (commit_lp_deposit, D57 (8)), sent in one transaction with what it
   * needs: the LP position and the UserAccount when missing, and a
   * deposit_collateral of whatever the free balance lacks of `amount +
   * keeper_fee`. The shares are minted when a keeper executes it at the
   * first update at or after t*; a miss returns the reserve to the
   * collateral balance. The seed deposit, into a pool with no LPs, stays
   * immediate (lp_deposit), as when the market is created.
   */
  const deposit = useCallback(
    async (amount: number) => {
      if (!data?.pool) throw new Error('This market has no LP pool');
      // Seed or order by the pool as it is now: a stale "no LPs" would send
      // an immediate deposit into a seeded pool
      const c = await orderContext();
      if (c.pool.lpShares === 0n) return seedDeposit(amount);
      return run('lpDeposit', async () => {
        const amountUnits = toUnits(amount);
        // Minimum shares: the quote at NAV_mint, LP_DEPOSIT_SLIPPAGE_BPS lower
        const expected = view ? depositShares(c.pool, view, amountUnits) : null;
        const minShares = expected ? (expected * BigInt(10_000 - LP_DEPOSIT_SLIPPAGE_BPS)) / 10_000n : 0n;
        // The free balance after the deposit_collateral below covers the reserve
        const need = amountUnits + c.market.keeperFee;
        const topUp = need > c.freeBalance ? need - c.freeBalance : 0n;
        const check = lpDepositCommitCheck(c.market, c.pool, c.freeBalance + topUp, amountUnits, c.anchorPublishTime, c.now);
        if (!check.ok) refuse(check.error, { action: 'lpDeposit' });

        const pre: TransactionInstruction[] = [];
        if (!lpPositionExists) {
          pre.push(
            await c.program.methods
              .initLpPosition(LP_CLASS_COMMON)
              .accounts({ owner: c.publicKey, lpPool: c.data.poolAddress, lpPosition: c.lpPositionPda, systemProgram: SystemProgram.programId })
              .instruction()
          );
        }
        pre.push(...(await initUserIx(c)));
        if (topUp > 0n) {
          pre.push(
            await c.program.methods
              .depositCollateral(new BN(topUp.toString()))
              .accounts({
                owner: c.publicKey,
                userAccount: c.userPda,
                market: c.data.marketAddress,
                vault: getVaultPDA(c.data.marketAddress)[0],
                vaultTokenAccount: getVaultTokenAccountPDA(c.data.marketAddress)[0],
                userTokenAccount: await getAssociatedTokenAddress(c.data.marketCollateralMint, c.publicKey),
                tokenProgram: TOKEN_PROGRAM_ID,
                lpPool: c.data.poolAddress,
              })
              .instruction()
          );
        }
        const nonce = c.orderNonce + 1n;
        const [orderPda] = getPendingOrderPDA(c.publicKey, c.data.marketAddress, nonce);
        const submittedAtMs = Date.now();
        const sig = await c.program.methods
          .commitLpDeposit(new BN(nonce.toString()), new BN(amountUnits.toString()), new BN(minShares.toString()))
          .accounts({
            owner: c.publicKey,
            userAccount: c.userPda,
            market: c.data.marketAddress,
            lpPool: c.data.poolAddress,
            lpPosition: c.lpPositionPda,
            pythPriceFeed: c.pythPriceFeed,
            order: orderPda,
            systemProgram: SystemProgram.programId,
          })
          .preInstructions(pre)
          .rpc();
        await trackLp(
          orderPda,
          {
            address: orderPda.toBase58(),
            owner: c.publicKey.toBase58(),
            market: c.data.marketAddress.toBase58(),
            commodity: selectedCommodity.id,
            kind: 'lpDeposit',
            position: c.lpPositionPda.toBase58(),
            nonce: nonce.toString(),
            size: amountUnits,
            acceptablePrice: 0n,
            maxCollateral: 0n,
            reserved: check.reserved,
            keeperFee: c.market.keeperFee,
            committedAt: c.now,
            targetTime: check.tStar,
            execDeadline: check.execDeadline,
            signature: sig,
          },
          submittedAtMs
        );
        return sig;
      });
    },
    [data, seedDeposit, orderContext, run, view, lpPositionExists, initUserIx, trackLp, selectedCommodity.id]
  );

  /** Request a withdrawal of `shares` (6 dp); starts the delay and fixes the value. */
  const requestWithdrawal = useCallback(
    async (shares: bigint) => {
      const c = await context();
      return run('lpRequest', () =>
        c.program.methods
          .lpRequestWithdrawal(new BN(shares.toString()))
          .accounts({
            owner: c.publicKey,
            market: c.data.marketAddress,
            lpPool: c.data.poolAddress,
            lpPosition: c.lpPositionPda,
            pythPriceFeed: c.pythPriceFeed,
          })
          .rpc(), c.gates);
    },
    [context, run]
  );

  /** Cancel the pending request (also how a lapsed request is cleared). */
  const cancelWithdrawal = useCallback(async () => {
    const c = await context();
    return run('lpCancel', () =>
      c.program.methods
        .lpCancelWithdrawal()
        .accounts({ owner: c.publicKey, lpPool: c.data.poolAddress, lpPosition: c.lpPositionPda })
        .rpc(), c.gates);
  }, [context, run]);

  /** A settled market's claim: immediate, at the settlement price, to the wallet (lp_withdraw stays for settled markets, D57 (8)). */
  const settledWithdraw = useCallback(async () => {
    const c = await context();
    if (!isSettled(c.data.market)) throw new Error('The market is not settled: claims are orders.');
    return run('lpWithdraw', async () => {
      const ownerTokenAccount = await getAssociatedTokenAddress(c.data.marketCollateralMint, c.publicKey);
      return c.program.methods
        .lpWithdraw()
        .accounts({
          owner: c.publicKey,
          market: c.data.marketAddress,
          lpPool: c.data.poolAddress,
          lpPosition: c.lpPositionPda,
          vault: getVaultPDA(c.data.marketAddress)[0],
          vaultTokenAccount: getVaultTokenAccountPDA(c.data.marketAddress)[0],
          ownerTokenAccount,
          pythPriceFeed: c.pythPriceFeed,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .rpc();
    }, c.gates);
  }, [context, run]);

  /**
   * Claim the pending request after `unlock_at`, within the claim window.
   * An order (commit_lp_withdraw, D57 (8)): the payout, the lower of the
   * requested value and the value at t*, is credited to the collateral
   * balance when a keeper executes it; a miss keeps the request. On a
   * settled market the claim stays immediate (lp_withdraw), at the
   * settlement price.
   */
  const withdraw = useCallback(async () => {
    if (market && isSettled(market)) return settledWithdraw();
    const c = await orderContext();
    return run('lpWithdraw', async () => {
      const pos = lpPosition;
      if (!pos) refuse('NoWithdrawalPending', { action: 'lpWithdraw' });
      const check = lpClaimCommitCheck(c.market, c.pool, pos, c.freeBalance, c.anchorPublishTime, c.now, c.priceRejection);
      if (!check.ok) refuse(check.error, { action: 'lpWithdraw' });
      const nonce = c.orderNonce + 1n;
      const [orderPda] = getPendingOrderPDA(c.publicKey, c.data.marketAddress, nonce);
      const submittedAtMs = Date.now();
      const sig = await c.program.methods
        .commitLpWithdraw(new BN(nonce.toString()))
        .accounts({
          owner: c.publicKey,
          userAccount: c.userPda,
          market: c.data.marketAddress,
          lpPool: c.data.poolAddress,
          lpPosition: c.lpPositionPda,
          pythPriceFeed: c.pythPriceFeed,
          order: orderPda,
          systemProgram: SystemProgram.programId,
        })
        .preInstructions(await initUserIx(c))
        .rpc();
      await trackLp(
        orderPda,
        {
          address: orderPda.toBase58(),
          owner: c.publicKey.toBase58(),
          market: c.data.marketAddress.toBase58(),
          commodity: selectedCommodity.id,
          kind: 'lpWithdraw',
          position: c.lpPositionPda.toBase58(),
          nonce: nonce.toString(),
          size: pos.pendingShares,
          acceptablePrice: 0n,
          maxCollateral: 0n,
          reserved: check.reserved,
          keeperFee: c.market.keeperFee,
          committedAt: c.now,
          targetTime: check.tStar,
          execDeadline: check.execDeadline,
          signature: sig,
        },
        submittedAtMs
      );
      return sig;
    });
  }, [market, settledWithdraw, orderContext, run, lpPosition, initUserIx, trackLp, selectedCommodity.id]);

  // Derived numbers for display (6-dp integers)
  const summary = useMemo(() => {
    if (!pool || !view) return null;
    const free = lpPosition ? lpPosition.shares - lpPosition.pendingShares : 0n;
    return {
      navRedeemPerShare: navPerShare(view.navRedeem, pool.lpShares),
      navMintPerShare: navPerShare(view.navMint, pool.lpShares),
      positionValue: lpPosition ? redeemValue(lpPosition.shares, pool.lpShares, view.navRedeem) : 0n,
      freeShares: free > 0n ? free : 0n,
    };
  }, [pool, view, lpPosition]);

  // The LP's orders in this market, live or just resolved (D57 (8))
  const orders = useOrderStore((st) => st.orders);
  const marketKey = data?.marketAddress.toBase58();
  const lpOrders = useMemo(
    () =>
      Object.values(orders)
        .filter((o) => o.market === marketKey && (o.kind === 'lpDeposit' || o.kind === 'lpWithdraw'))
        .sort((a, b) => b.submittedAtMs - a.submittedAtMs),
    [orders, marketKey]
  );
  // A claim is pending while its order is live, or the request still names one
  const claimPending =
    (lpPosition?.claimNonce ?? 0n) !== 0n || lpOrders.some((o) => o.kind === 'lpWithdraw' && o.phase !== 'resolved' && o.phase !== 'failed');

  /**
   * Cancel an LP order nobody executed (cancel_expired_lp): at or after its
   * deadline, or earlier on a settled market (and for a deposit, one paused
   * since the commit). The whole reserve returns to the collateral balance.
   */
  const cancelOrder = useCallback(
    async (o: TrackedOrder) => {
      if (!program || !publicKey) throw new Error('Wallet not connected');
      const owner = new PublicKey(o.owner);
      const mkt = new PublicKey(o.market);
      return run('cancel', () =>
        program.methods
          .cancelExpiredLp()
          .accounts({
            signer: publicKey,
            owner,
            userAccount: getUserAccountPDA(owner, mkt)[0],
            market: mkt,
            lpPosition: new PublicKey(o.position),
            order: new PublicKey(o.address),
          })
          .rpc()
      );
    },
    [program, publicKey, run]
  );

  return {
    market,
    pool,
    view,
    gates,
    lpPosition,
    request,
    summary,
    now,
    isLoading,
    error: error ?? poolError,
    deposit,
    requestWithdrawal,
    cancelWithdrawal,
    withdraw,
    refresh,
    lpOrders,
    claimPending,
    cancelOrder,
    connected: !!publicKey,
  };
}
