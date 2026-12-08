import { useState, useCallback, useEffect, useMemo } from 'react';
import { useWallet } from '@solana/wallet-adapter-react';
import { useMarketStore } from '../stores/marketStore';
import { useOrderStore } from '../stores/orderStore';
import { COMMIT_SLACK_SECS, useTrading } from '../hooks/useTrading';
import { usePositions } from '../hooks/usePositions';
import { useOnChainMarket } from '../hooks/useOnChainMarket';
import type { OrderSide } from '../types';
import { estimateLiquidationPrice, formatLeverage, maxAllowedLeverage } from '../utils/leverage';
import { liquidationPrice } from '../utils/positionHealth';
import { useLpPool } from '../hooks/useLpPool';
import {
  acceptablePrice,
  checkOpenCaps,
  closeFee,
  fromUnits,
  houseQuote,
  houseWithPending,
  marginRatios,
  oiFits,
  openHeadroom,
  poolView,
  toUnits,
} from '../utils/pool';
import {
  clockTime,
  defaultMaxCollateral,
  execDeadline,
  marginTime,
  minDelay,
  openReserve,
  publishWindow,
  withinBand,
  worstFillPrice,
} from '../utils/orders';
import { isOpen } from '../utils/session';
import { explainProgramError } from '../utils/errors';
import { DEFAULT_SLIPPAGE_BPS } from '../config/program';
import { useMarketSession } from '../hooks/useMarketSession';
import { SessionNotice } from './SessionNotice';
import { OrderStatus } from './OrderStatus';

// Maximum position size in USD value (per position)
const MAX_POSITION_VALUE = 100_000; // $100k max per position
const SLIPPAGE_OPTIONS_BPS = [10, DEFAULT_SLIPPAGE_BPS, 100];
const fmtUsd = (x: number) => x.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });

/**
 * Opens against the house are delayed orders (docs/lp-pool.md D57): the
 * trade is committed now and fills a few seconds later, when a keeper
 * executes it at the first price published at or after its fill time t*.
 * The summary shows what the commit reserves (the max collateral, the open
 * fee at the worst price and the keeper fee) and the order's progress to
 * Filled or Not filled. Limit orders are not offered.
 */
export function OrderEntry() {
  const { connected, publicKey } = useWallet();
  const { selectedCommodity, markets, selectedLeverage, setSelectedLeverage } = useMarketStore();
  const {
    commitOpen,
    cancelOrder,
    checkMarketExists,
    isLoading: isTradingLoading,
    error: tradingError,
    clearError,
  } = useTrading();
  const { userAccount } = usePositions();
  const { marketData: onChainMarket } = useOnChainMarket();
  const { data: poolData } = useLpPool(selectedCommodity.id);
  const [slippageBps, setSlippageBps] = useState(DEFAULT_SLIPPAGE_BPS);
  const session = useMarketSession(onChainMarket);
  const preClose = session.state === 'pre-close';
  const canOpen = session.state === 'open' || preClose;

  const market = markets[selectedCommodity.id];
  const availableCollateral = userAccount?.collateralBalance ?? 0;

  const [side, setSide] = useState<OrderSide>('long');
  const [size, setSize] = useState('');
  // The order this form committed last, followed until its outcome
  const [orderAddress, setOrderAddress] = useState<string | null>(null);
  const order = useOrderStore((s) => (orderAddress ? s.orders[orderAddress] : undefined));
  const dismiss = useOrderStore((s) => s.dismiss);
  // Answer is tagged with its commodity; an answer for another commodity reads as unknown
  const [marketCheck, setMarketCheck] = useState<{ id: string; exists: boolean } | null>(null);
  const marketExists = marketCheck?.id === selectedCommodity.id ? marketCheck.exists : null;

  // Check if market is initialized on-chain
  useEffect(() => {
    // Re-checked for each commodity (checkMarketExists changes with it)
    const id = selectedCommodity.id;
    if (connected) {
      checkMarketExists().then((exists) => setMarketCheck({ id, exists }));
    }
  }, [connected, checkMarketExists, selectedCommodity.id]);

  // Leverage options, capped by the commodity limit and the on-chain margin rules
  const maxLev = maxAllowedLeverage(selectedCommodity.maxLeverage, onChainMarket, preClose);
  const leverageOptions = [1, 2, 5, 10, 15, 20].filter(lev => lev <= maxLev);
  // The stored choice can exceed this market's cap (e.g. 10x selected, NATGAS
  // allows 6.67x); trade at the highest allowed option instead.
  const leverage = selectedLeverage <= maxLev ? selectedLeverage : leverageOptions[leverageOptions.length - 1] ?? 1;

  const calculateMargin = useCallback(() => {
    if (!size || !market) return 0;
    return (parseFloat(size) * market.price) / leverage;
  }, [size, market, leverage]);

  // The commit's numbers (docs/lp-pool.md §4.4, D57): the house quote at the
  // latest price with the margin in force at the estimated fill time, the
  // worst price and the max collateral that bound the fill, what the commit
  // reserves, and how much the pool's caps still allow, on the worst case of
  // the pending orders (cap option A, D57 (1)).
  const nowSecs = Math.floor(Date.now() / 1000);
  const house = useMemo(() => {
    const sizeNum = parseFloat(size) || 0;
    if (!poolData?.pool || !market?.price) return null;
    const { market: m, pool } = poolData;
    const oracle = toUnits(market.price);
    const v = poolView(pool, m, oracle, nowSecs);
    if (!v) return null;
    const houseNotional = houseWithPending(toUnits(userAccount?.houseEntryNotional ?? 0), toUnits(userAccount?.pendingHouseNotional ?? 0));
    const headroom = openHeadroom(m, pool, v, houseNotional, oracle, nowSecs, { execAtMark: true });
    // The fill time if committed now: the pinned feed is not read here, so
    // the clock term only (the program takes the later of the two)
    const tStar = nowSecs + minDelay(m);
    const deadline = execDeadline(tStar, publishWindow(m));
    const tStarOpen = isOpen(m.sessionSchedule, tStar + COMMIT_SLACK_SECS);
    if (sizeNum <= 0) return { headroom, quote: null, capError: null, tStar, tStarOpen, paused: m.isPaused };
    const isLong = side === 'long';
    const sizeUnits = toUnits(sizeNum);
    const lev = BigInt(Math.round(leverage * 1_000));
    const q = houseQuote(m, pool, isLong, sizeUnits, lev, oracle, marginTime(m, tStar, deadline));
    if (!q.ok) return { headroom, quote: null, capError: q.error, tStar, tStarOpen, paused: m.isPaused };
    const acceptable = acceptablePrice(isLong, q.value.exec, slippageBps);
    const maxCollateral = defaultMaxCollateral(m, pool, sizeUnits, lev, worstFillPrice(isLong, q.value.exec, acceptable, slippageBps), tStar, deadline);
    const reserve = maxCollateral === null ? null : openReserve(m, pool.params.openFeeBps, isLong, sizeUnits, lev, acceptable, maxCollateral);
    let capError: string | null = null;
    if (!oiFits(m, isLong, sizeUnits)) capError = 'OpenInterestCapExceeded';
    else if (!withinBand(isLong, acceptable, oracle)) capError = 'SlippageExceeded';
    else if (reserve === null) capError = 'ExcessiveLeverage';
    // Commit's rule: at the pinned price, the opened notional bounded by the order's bound
    else capError = checkOpenCaps(m, pool, v, isLong, sizeUnits, oracle, houseNotional, reserve.bound, nowSecs, oracle);
    const [, mmr] = marginRatios(m, tStar);
    return {
      headroom,
      capError,
      tStar,
      tStarOpen,
      paused: m.isPaused,
      quote: {
        ...q.value,
        execUsd: fromUnits(q.value.exec),
        marginUsd: fromUnits(q.value.margin),
        closeFeeUsd: fromUnits(closeFee(sizeUnits, q.value.exec, m.takerFee)),
        liqPrice: liquidationPrice(
          { isLong, size: sizeNum, collateral: fromUnits(q.value.margin), entryPrice: fromUnits(q.value.exec) },
          Number(mmr)
        ),
        acceptable,
        maxCollateral,
        reserve,
      },
    };
    // nowSecs changes every render; the quote only needs refreshing with its inputs
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [poolData, market?.price, size, side, leverage, slippageBps, userAccount?.houseEntryNotional, userAccount?.pendingHouseNotional]);
  const quote = house?.quote ?? null;
  const paused = !!house?.paused || !!onChainMarket?.isPaused;
  const fillTimeClosed = house ? !house.tStarOpen : false;

  const handleSubmit = async () => {
    if (!connected || !publicKey || !size) return;
    clearError();
    if (order?.phase === 'resolved') dismiss(order.address);
    setOrderAddress(null);
    try {
      // Bounded at the quoted execution price, `slippageBps` worse, with the max collateral shown
      const { order: committed } = await commitOpen(side, parseFloat(size), leverage, {
        acceptablePrice: quote?.acceptable,
        maxCollateral: quote?.maxCollateral ?? undefined,
        slippageBps,
      });
      setOrderAddress(committed.address);
      setSize('');
    } catch (error) {
      console.error('Failed to submit order:', error);
      // Error is already set in useTrading hook
    }
  };

  // What the commit moves out of the free balance: max collateral, open fee at the bound, keeper fee
  const reservedUsd = quote?.reserve ? fromUnits(quote.reserve.reserved) : calculateMargin();
  const insufficientMargin = reservedUsd > 0 && reservedUsd > availableCollateral;
  const liqPrice = quote
    ? quote.liqPrice
    : market
    ? estimateLiquidationPrice(
        market.price,
        leverage,
        side,
        !onChainMarket
          ? undefined
          : preClose
          ? Math.max(onChainMarket.maintenanceMarginRatio, onChainMarket.weekendMaintenanceMarginRatio)
          : onChainMarket.maintenanceMarginRatio
      )
    : 0;

  // Position size validation
  const sizeValidation = useMemo(() => {
    const sizeNum = parseFloat(size) || 0;
    const priceNum = market?.price || 0;
    const notionalValue = sizeNum * priceNum;

    // Check minimum trade size
    if (sizeNum > 0 && sizeNum < selectedCommodity.minTradeSize) {
      return {
        valid: false,
        error: `Minimum size is ${selectedCommodity.minTradeSize} ${selectedCommodity.contractUnit}s`,
      };
    }

    // Check maximum position value
    if (notionalValue > MAX_POSITION_VALUE) {
      return {
        valid: false,
        error: `Max position value is $${MAX_POSITION_VALUE.toLocaleString()}`,
      };
    }

    // The gross OI cap counts what pending orders reserved (contracts per side, D6, D57 (1))
    if (sizeNum > 0 && house?.capError === 'OpenInterestCapExceeded') {
      const available = fromUnits(side === 'long' ? house.headroom.oiLong : house.headroom.oiShort);
      return {
        valid: false,
        error: `Exceeds max open interest. Available: ${available.toLocaleString()} ${selectedCommodity.contractUnit}s`,
      };
    }

    // The pool's caps on house opens (net, weekend, per account) and freezes
    if (sizeNum > 0 && house?.capError) {
      return { valid: false, error: explainProgramError(house.capError, { action: 'open' }) };
    }

    // Check leverage doesn't exceed max
    if (leverage > maxLev) {
      return {
        valid: false,
        error: `Max leverage for ${selectedCommodity.id} is ${formatLeverage(maxLev)}x`,
      };
    }

    return { valid: true, error: null };
  }, [size, market, selectedCommodity, leverage, side, maxLev, house?.capError, house?.headroom]);

  const formatPrice = (value: number) => value.toFixed(selectedCommodity.decimals);

  return (
    <div className="order-entry">
      <div className="order-tabs">
        <button
          className={`tab ${side === 'long' ? 'active long' : ''}`}
          onClick={() => setSide('long')}
        >
          Long
        </button>
        <button
          className={`tab ${side === 'short' ? 'active short' : ''}`}
          onClick={() => setSide('short')}
        >
          Short
        </button>
      </div>

      <div className="form-group">
        <label>Size ({selectedCommodity.contractUnit}s)</label>
        <input
          type="number"
          value={size}
          onChange={(e) => setSize(e.target.value)}
          placeholder="0.00"
          min={selectedCommodity.minTradeSize}
          step={selectedCommodity.minTradeSize}
        />
      </div>

      <div className="form-group">
        <label>Leverage</label>
        <div className="leverage-slider">
          {leverageOptions.map((lev) => (
            <button
              key={lev}
              className={`leverage-btn ${leverage === lev ? 'active' : ''}`}
              onClick={() => setSelectedLeverage(lev)}
            >
              {lev}x
            </button>
          ))}
        </div>
      </div>

      <div className="order-summary">
        <div className="summary-row">
          <span title="Execution price against the LP pool at the latest price, including skew impact; the order fills at the first price published at or after its fill time">Est. Exec Price</span>
          <span>
            ${quote ? formatPrice(quote.execUsd) : formatPrice(market?.price || 0)}
            {quote && quote.impactBps !== 0 && (
              <span className={quote.impactBps > 0 === (side === 'long') ? 'text-red' : 'text-green'}>
                {' '}({quote.impactBps > 0 ? '+' : ''}{quote.impactBps.toFixed(2)} bps impact)
              </span>
            )}
          </span>
        </div>
        <div className="summary-row">
          <span>Max Slippage</span>
          <span>
            {SLIPPAGE_OPTIONS_BPS.map((bps) => (
              <button
                key={bps}
                type="button"
                className={`leverage-btn ${slippageBps === bps ? 'active' : ''}`}
                onClick={() => setSlippageBps(bps)}
              >
                {bps / 100}%
              </button>
            ))}
          </span>
        </div>
        {quote && (
          <>
            <div className="summary-row">
              <span title="The order is not filled if the execution price at its fill time is worse than this; the keeper fee is then charged">Worst Price</span>
              <span>${formatPrice(fromUnits(quote.acceptable))}</span>
            </div>
            <div className="summary-row">
              <span title="The most margin the order posts at its fill price; covers every fill up to the worst price, whatever the skew">Max Collateral</span>
              <span>{quote.maxCollateral !== null ? `$${fmtUsd(fromUnits(quote.maxCollateral))}` : '-'}</span>
            </div>
          </>
        )}
        <div className="summary-row">
          <span>Available Collateral</span>
          <span>${availableCollateral.toFixed(2)}</span>
        </div>
        <div className="summary-row">
          <span title="Moved from your free balance into the order's reserve now: max collateral, the open fee at the worst price and the keeper fee. What the fill does not use comes back.">Reserved Now</span>
          <span className={insufficientMargin ? 'text-red' : ''}>
            ${reservedUsd.toFixed(2)}
          </span>
        </div>
        {quote && (
          <div className="summary-row">
            <span title="Margin posted at the estimated execution price">Est. Margin</span>
            <span>${quote.marginUsd.toFixed(2)}</span>
          </div>
        )}
        <div className="summary-row">
          <span title="Liquidation compares equity with the maintenance margin on mark notional">Est. Liq. Price</span>
          <span className={side === 'long' ? 'text-red' : 'text-green'}>
            ${formatPrice(liqPrice)}
          </span>
        </div>
        {quote ? (
          <>
            <div className="summary-row">
              <span title="Open fee reserved at the worst price; charged on the filled notional">Open Fee (max)</span>
              <span>${quote.reserve ? fromUnits(quote.reserve.openFee).toFixed(4) : '-'}</span>
            </div>
            <div className="summary-row">
              <span title="Paid to the keeper that executes the order: on a fill, or when it misses its own worst price or max collateral; never when others or the market caused the miss">Keeper Fee</span>
              <span>${quote.reserve ? fromUnits(quote.reserve.keeperFee).toFixed(2) : '-'}</span>
            </div>
            <div className="summary-row">
              <span title="Charged on close, on the opened notional">Close Fee</span>
              <span>${quote.closeFeeUsd.toFixed(4)}</span>
            </div>
          </>
        ) : (
          <div className="summary-row">
            <span>Trading Fee</span>
            <span>${(calculateMargin() * leverage * 0.0005).toFixed(4)}</span>
          </div>
        )}
        {house && (
          <div className="summary-row" title="The order fills at the first price published at or after this time; a keeper executes it">
            <span>Expected Fill</span>
            <span>~{clockTime(house.tStar)}</span>
          </div>
        )}
        {house && (
          <div className="summary-row" title="How much more the LP pool can take on this side before its caps bind, counting pending orders">
            <span>Pool Headroom ({side === 'long' ? 'long' : 'short'})</span>
            <span>
              {house.headroom.frozen && house.headroom.frozen !== 'PoolHasNoLps' && (side === 'long' ? house.headroom.long : house.headroom.short) === 0n
                ? 'frozen'
                : `${fmtUsd(fromUnits(side === 'long' ? house.headroom.long : house.headroom.short))} ${selectedCommodity.contractUnit}s`}
              {house.headroom.netCap === 'weekend' && ' (weekend cap)'}
            </span>
          </div>
        )}
        {house?.headroom.account != null && (
          <div className="summary-row" title="Per-account cap on notional traded against the pool, counting pending orders">
            <span>Your Headroom</span>
            <span>${fmtUsd(fromUnits(house.headroom.account))}</span>
          </div>
        )}
      </div>

      <SessionNotice
        session={session}
        maxLeverage={maxLev}
        maintenanceMarginRatio={onChainMarket?.maintenanceMarginRatio}
        weekendMaintenanceMarginRatio={onChainMarket?.weekendMaintenanceMarginRatio}
        settlementPrice={onChainMarket?.settlementPrice}
      />

      {/* Market not initialized warning */}
      {connected && marketExists === false && (
        <div className="error-message">
          Market not initialized on-chain. Run the initialize-market script first.
        </div>
      )}

      {paused && <div className="warning-message">{explainProgramError('MarketPaused')}</div>}
      {!paused && canOpen && fillTimeClosed && (
        <div className="warning-message">The market closes before this order's fill time: it could not fill. Try after the market reopens.</div>
      )}

      {/* Position size validation error */}
      {!sizeValidation.valid && sizeValidation.error && (
        <div className="warning-message">
          {sizeValidation.error}
        </div>
      )}

      {/* Insufficient margin warning */}
      {insufficientMargin && sizeValidation.valid && (
        <div className="warning-message">
          Insufficient collateral: this order reserves ${reservedUsd.toFixed(2)}. Deposit ${(reservedUsd - availableCollateral).toFixed(2)} more or reduce position size.
        </div>
      )}

      {/* Error message */}
      {tradingError && (
        <div className="error-message" onClick={clearError}>
          {tradingError}
        </div>
      )}

      {/* The committed order, until its outcome */}
      {order && (
        <OrderStatus
          order={order}
          onCancel={(o) => cancelOrder(o).catch(() => {})}
          onDismiss={(o) => {
            dismiss(o.address);
            setOrderAddress(null);
          }}
          cancelling={isTradingLoading}
        />
      )}

      <button
        className={`submit-btn ${side}`}
        onClick={handleSubmit}
        disabled={
          !connected || !size || isTradingLoading || insufficientMargin || marketExists === false || !sizeValidation.valid ||
          !canOpen || paused || fillTimeClosed || (marketExists === true && !onChainMarket)
        }
      >
        {!connected
          ? 'Connect Wallet'
          : session.state === 'closed'
          ? 'Market Closed'
          : session.state === 'settled'
          ? 'Market Settled'
          : paused
          ? 'Market Paused'
          : marketExists === false
          ? 'Market Not Initialized'
          : isTradingLoading
          ? 'Submitting...'
          : !sizeValidation.valid
          ? 'Invalid Size'
          : insufficientMargin
          ? 'Insufficient Collateral'
          : `${side === 'long' ? 'Long' : 'Short'} ${selectedCommodity.id}`}
      </button>
    </div>
  );
}
