// The pinned feed accounts: the push oracle's shard-0 PriceUpdateV2 PDA of
// each feed id (seeds [0u16 LE, feed id]), the same derivation as
// scripts/pyth-feeds.ts and perps-core's pyth_push.rs, and what perps-core
// would accept in one (owner = the Receiver, PriceUpdateV2, Full, feed id).
import { PublicKey } from '@solana/web3.js';
import { PYTH_FEED_IDS, PYTH_PUSH_SHARD_ID, feedIdFromHex, pushFeedSeeds } from '../../../frontend/src/config/pythFeeds';
import { parsePriceUpdateV2, sameFeedId } from '../../../frontend/src/utils/oracleAccount';
import type { Quote } from './policy';

export interface Feed {
  commodity: string;
  /** lowercase hex, no prefix */
  id: string;
  account: PublicKey;
}

/**
 * Feeds outside the market table that the step-0 tools (src/capture.ts,
 * src/clocklag.ts) read: SOL/USD trades 24/7 and Pyth sponsors its shard-0
 * account on both pairs (pro `7AviUf9n…`, legacy `7UVimffx…`; D53 (4)), so it
 * shows Pythnet's publishing and the cluster clock while the markets are closed.
 */
export const REFERENCE_FEED_IDS: Record<string, string> = {
  SOL: 'ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d',
};

/** The feed id (lowercase hex, no prefix) of a commodity, a reference feed or a 32-byte hex id. */
export function feedIdOf(name: string): string {
  if (/^(0x)?[0-9a-fA-F]{64}$/.test(name)) return name.replace(/^0x/, '').toLowerCase();
  const id = PYTH_FEED_IDS[name] ?? REFERENCE_FEED_IDS[name];
  if (!id) throw new Error(`${name}: not a commodity with a feed id (${Object.keys(PYTH_FEED_IDS).join(', ')}), ${Object.keys(REFERENCE_FEED_IDS).join(', ')} or a 32-byte hex feed id`);
  return id.replace(/^0x/, '').toLowerCase();
}

export function feedAccount(id: string, pushOracle: PublicKey): PublicKey {
  return PublicKey.findProgramAddressSync(pushFeedSeeds(feedIdFromHex(id), PYTH_PUSH_SHARD_ID), pushOracle)[0];
}

export function feedsFor(commodities: string[], pushOracle: PublicKey): Feed[] {
  return commodities.map((commodity) => {
    const id = PYTH_FEED_IDS[commodity]!.replace(/^0x/, '').toLowerCase();
    return { commodity, id, account: feedAccount(id, pushOracle) };
  });
}

/** The account's update, or null if there is none; throws on an account perps-core would refuse. */
export function storedQuote(feed: Feed, info: { owner: PublicKey; data: Buffer } | null, receiver: PublicKey): Quote | null {
  if (!info) return null;
  if (!info.owner.equals(receiver)) throw new Error(`${feed.account} is owned by ${info.owner}, not the Receiver ${receiver}`);
  const p = parsePriceUpdateV2(info.data);
  if (!p.ok) throw new Error(`${feed.account} is not a usable PriceUpdateV2 (${p.reason})`);
  if (!sameFeedId(p.update.feedId, feedIdFromHex(feed.id))) throw new Error(`${feed.account} carries another feed id`);
  return { price: p.update.price, conf: p.update.conf, exponent: p.update.exponent, publishTime: Number(p.update.publishTime) };
}
