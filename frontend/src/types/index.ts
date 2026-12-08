export interface Position {
  address: string;
  owner: string;
  commodity: string;          // Commodity ID (e.g., 'OIL', 'GOLD')
  side: 'long' | 'short';
  size: number;
  collateral: number;
  entryPrice: number;               // PnL basis; settle_position_pnl moves it to the mark
  openedPrice?: number;             // Price it opened at; never changes
  leverage: number;
  unrealizedPnl: number;
  marginRatio: number;              // Equity / mark notional, percent (liquidation's rule)
  openedAt: number;
  // From the position's own market (see utils/positionHealth.ts)
  markPrice?: number;               // Price the position is valued at (settlement price if settled)
  liquidationThreshold?: number;    // Margin ratio (%) below which it can be liquidated now
  backstopThreshold?: number;       // Margin ratio (%) below which liquidation closes it in full
  liquidationPrice?: number;        // Mark price at the liquidation threshold
  liquidationNote?: string;         // Partial vs full liquidation, for display
  warningThreshold?: number;        // Margin ratio (%) to warn below
  settled?: boolean;                // Market settled: closes at the settlement price
  closeBlockedReason?: string | null; // Why it can't be closed right now
  closePending?: boolean;           // A close order is pending (Position.close_order_nonce, docs/lp-pool.md D57)
}

export interface ClosedPosition {
  address: string;
  owner: string;
  commodity: string;
  side: 'long' | 'short';
  size: number;
  collateral: number;
  entryPrice: number;
  exitPrice: number;
  leverage: number;
  realizedPnl: number;
  openedAt: number;
  closedAt: number;
  status: 'closed' | 'liquidated';
}

export interface Order {
  address: string;
  owner: string;
  commodity: string;          // Commodity ID (e.g., 'OIL', 'GOLD')
  side: 'bid' | 'ask';
  orderType: 'limit' | 'market' | 'stop_loss' | 'take_profit';
  price: number;
  size: number;
  filledSize: number;
  status: 'open' | 'partially_filled' | 'filled' | 'cancelled';
  createdAt: number;
}

export interface Trade {
  signature: string;
  commodity: string;          // Commodity ID (e.g., 'OIL', 'GOLD')
  side: 'long' | 'short';
  price: number;
  size: number;
  timestamp: number;
}

export interface MarketData {
  address: string;
  commodity: string;          // Commodity ID (e.g., 'OIL', 'GOLD')
  price: number;
  priceChange24h: number;
  volume24h: number;
  openInterest: number;
  longOpenInterest: number;
  shortOpenInterest: number;
  fundingRate: number;
  maxLeverage: number;
  isPaused: boolean;
}

export interface OrderBookEntry {
  price: number;
  size: number;
  total: number;
}

export interface OrderBook {
  bids: OrderBookEntry[];
  asks: OrderBookEntry[];
  spread: number;
  midPrice: number;
}

export interface UserAccount {
  address: string;
  /** Free balance, USDC: what new orders can reserve and what can be withdrawn. */
  collateralBalance: number;
  totalPositions: number;
  realizedPnl: number;
  /** Opened notional of open house (LP-pool) positions, USDC: the per-account cap's measure. */
  houseEntryNotional?: number;
  /** Held by pending orders until their outcome (docs/lp-pool.md D57), USDC; not withdrawable. */
  reservedCollateral?: number;
  /** Notional bounds of pending open orders, USDC: counted against the per-account cap (D57 (1)). */
  pendingHouseNotional?: number;
  /** The last order nonce used; the next order is this + 1. */
  orderNonce?: string;
}

export type OrderSide = 'long' | 'short';
export type OrderType = 'market' | 'limit';

// Trigger orders for TP/SL
export interface TriggerOrder {
  id: string;
  positionAddress: string;
  type: 'take_profit' | 'stop_loss';
  triggerPrice: number;
  closePercent: number; // 0-100, percentage of position to close
  createdAt: number;
  /** 'pending': its close order is committed and waiting for its outcome; 'triggered' only once it filled. */
  status: 'active' | 'pending' | 'triggered' | 'cancelled';
}

// Price alert
export interface PriceAlert {
  id: string;
  commodity: string;
  condition: 'above' | 'below';
  targetPrice: number;
  createdAt: number;
  triggered: boolean;
  notified: boolean;
}

// Portfolio metrics
export interface PortfolioMetrics {
  totalValue: number;
  totalPnl: number;
  totalPnlPercent: number;
  winRate: number;
  totalTrades: number;
  avgWin: number;
  avgLoss: number;
  largestWin: number;
  largestLoss: number;
  profitFactor: number;
}

// Referral system
export interface ReferralCode {
  code: string;
  ownerWallet: string;
  createdAt: number;
  discountPercent: number; // Discount for referred users (e.g., 10 = 10% off fees)
  rewardPercent: number;   // Reward for referrer (e.g., 20 = 20% of fees)
}

export interface ReferralStats {
  code: string;
  totalReferred: number;
  totalVolume: number;
  totalRewardsEarned: number;
  pendingRewards: number;
  referrals: ReferralRecord[];
}

export interface ReferralRecord {
  walletAddress: string;
  joinedAt: number;
  totalVolume: number;
  totalFeesGenerated: number;
  rewardsEarned: number;
}

export interface AppliedReferral {
  code: string;
  referrerWallet: string;
  appliedAt: number;
  discountPercent: number;
}
