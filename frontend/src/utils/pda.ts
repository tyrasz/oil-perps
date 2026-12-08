import { PublicKey } from '@solana/web3.js';
import { PERPS_CORE_PROGRAM_ID, USDC_MINT } from '../config/program';
import { COMMODITIES } from '../config/commodities';

/**
 * Derive User Account PDA. User accounts are per market: collateral deposited
 * in one market can only be used and withdrawn there.
 * Seeds: ["user", owner_pubkey, market_pubkey]
 */
export function getUserAccountPDA(owner: PublicKey, market: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('user'), owner.toBuffer(), market.toBuffer()],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * Derive Market PDA: one market per collateral mint and commodity.
 * Seeds: ["market", collateral_mint_pubkey, commodity] (e.g. "OIL", unpadded)
 */
export function getMarketPDA(collateralMint: PublicKey, commodity: string): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('market'), collateralMint.toBuffer(), Buffer.from(commodity)],
    PERPS_CORE_PROGRAM_ID
  );
}

/** Market address for a commodity (USDC collateral). */
export function getCommodityMarket(commodity: string): PublicKey {
  return getMarketPDA(USDC_MINT, commodity)[0];
}

let marketToCommodity: Map<string, string> | null = null;

/** Commodity id ("OIL", ...) for a market address, or undefined if unknown. */
export function commodityForMarket(market: PublicKey | string): string | undefined {
  marketToCommodity ??= new Map(COMMODITIES.map((c) => [getCommodityMarket(c.id).toBase58(), c.id]));
  return marketToCommodity.get(typeof market === 'string' ? market : market.toBase58());
}

/**
 * Derive Vault PDA
 * Seeds: ["vault", market_pubkey]
 */
export function getVaultPDA(market: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('vault'), market.toBuffer()],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * Derive Vault Token Account PDA
 * Seeds: ["vault_token", market_pubkey]
 */
export function getVaultTokenAccountPDA(market: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('vault_token'), market.toBuffer()],
    PERPS_CORE_PROGRAM_ID
  );
}

/** A u64 as 8 little-endian bytes (an order nonce seed). */
function u64Le(x: bigint): Buffer {
  if (x < 0n || x >= 1n << 64n) throw new RangeError(`not a u64: ${x}`);
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(x);
  return b;
}

/**
 * A delayed order (docs/lp-pool.md D57): every kind (open, close, LP deposit,
 * LP claim) is a PendingOrder at its owner's next nonce,
 * `UserAccount.order_nonce + 1`, in that market.
 * Seeds: ["order", owner, market, nonce (u64 LE)]
 */
export function getPendingOrderPDA(owner: PublicKey, market: PublicKey, nonce: bigint): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('order'), owner.toBuffer(), market.toBuffer(), u64Le(nonce)],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * The Position an open order creates at commit (status Opening until it
 * fills), keyed by the order's own nonce under its own prefix (D57 (12)),
 * never by `Market.total_positions`, which any trader's fill bumps.
 * Seeds: ["oposition", owner, market, nonce (u64 LE)]
 */
export function getOrderPositionPDA(owner: PublicKey, market: PublicKey, nonce: bigint): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('oposition'), owner.toBuffer(), market.toBuffer(), u64Le(nonce)],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * Derive Referral Code PDA
 * Seeds: ["referral_code", code_bytes]
 */
export function getReferralCodePDA(code: string): [PublicKey, number] {
  // Convert code to 8-byte uppercase buffer
  const codeBytes = Buffer.alloc(8);
  const upperCode = code.toUpperCase();
  const srcBytes = Buffer.from(upperCode);
  srcBytes.copy(codeBytes, 0, 0, Math.min(8, srcBytes.length));

  return PublicKey.findProgramAddressSync(
    [Buffer.from('referral_code'), codeBytes],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * Derive User Referral PDA
 * Seeds: ["user_referral", user_pubkey]
 */
export function getUserReferralPDA(user: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('user_referral'), user.toBuffer()],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * Convert string to 8-byte code array for on-chain
 */
export function codeToBytes(code: string): number[] {
  const bytes = new Array(8).fill(0);
  const upperCode = code.toUpperCase();
  for (let i = 0; i < Math.min(8, upperCode.length); i++) {
    bytes[i] = upperCode.charCodeAt(i);
  }
  return bytes;
}

/**
 * Convert 8-byte array to string
 */
export function bytesToCode(bytes: number[]): string {
  let result = '';
  for (const byte of bytes) {
    if (byte === 0) break;
    result += String.fromCharCode(byte);
  }
  return result;
}

/**
 * Whether an address holds an initialized program account. Anyone can send
 * lamports to an address, so mere existence would make an uninitialized user
 * account look created (initialize_user would then never be sent).
 */
export function isProgramAccount(info: { owner: PublicKey; data: { length: number } } | null): boolean {
  return !!info && info.owner.equals(PERPS_CORE_PROGRAM_ID) && info.data.length > 0;
}

/**
 * The market's LP pool, the house counterparty (docs/lp-pool.md §1.2).
 * Seeds: ["lp_pool", market_pubkey]
 */
export function getLpPoolPDA(market: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync([Buffer.from('lp_pool'), market.toBuffer()], PERPS_CORE_PROGRAM_ID);
}

/** Only share class the program accepts (§9.6 reserves 1 for a junior tranche). */
export const LP_CLASS_COMMON = 0;

/**
 * An LP's position in a pool (§1.3).
 * Seeds: ["lp_position", lp_pool_pubkey, owner_pubkey, class_byte]
 */
export function getLpPositionPDA(lpPool: PublicKey, owner: PublicKey, lpClass: number = LP_CLASS_COMMON): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from('lp_position'), lpPool.toBuffer(), owner.toBuffer(), Buffer.from([lpClass])],
    PERPS_CORE_PROGRAM_ID
  );
}

/**
 * The protocol config (admin, guardian, oracle program).
 * Seeds: ["config"]
 */
export function getConfigPDA(): [PublicKey, number] {
  return PublicKey.findProgramAddressSync([Buffer.from('config')], PERPS_CORE_PROGRAM_ID);
}
