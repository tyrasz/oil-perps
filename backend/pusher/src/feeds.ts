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
