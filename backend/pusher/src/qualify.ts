// The update an order fills at, from Hermes (docs/pusher.md#executor; the
// design's "The price rule"; docs/lp-pool.md D57): the one with
//
//   prev_publish_time < t* <= publish_time <= t* + publish_window
//
// read from the signed message, never from Hermes' parsed JSON. Shared by
// the executor (src/executor.ts) and the relay (src/relay.ts).
//
// Hermes' /v2/updates/price/{t} is expected to return the first update
// published at or after t, but that is what step 0's capture measures, not
// a guarantee (docs/pusher.md#step-0-timing-measurements). So the search
// does not rely on it: whatever comes back is judged by the rule, and
//   - an update before t* (BeforeTarget) means Hermes has nothing at or after
//     t* in that answer: the latest one is tried, and if that is also before
//     t*, the update is not out yet (NotYet);
//   - an update after the qualifying one (NotFirst) is walked back through
//     its prev_publish_time: /{prev} returns the update published then, in
//     either reading of the route, whose own prev is checked again;
//   - an update past the window (PastWindow, with prev < t*) proves that no
//     update was published in [t*, t* + W]: the order can only expire.
import { HermesUnavailable, type HermesPool } from './hermes';
import * as A from './mock/accumulator';
import { inOrderWindow } from './timing';

/** One feed's update from a Hermes binary, as the signed message has it. */
export interface SignedFeedUpdate {
  /** a base64 accumulator update carrying this feed's message only (what the executor posts) */
  b64: string;
  /** lowercase hex, no prefix */
  feed: string;
  publishTime: number;
  prevPublishTime: number;
  price: bigint;
  conf: bigint;
  expo: number;
  /** the Pythnet slot of the VAA's Merkle root */
  slot: number;
  /** the Merkle proof checks against the VAA's root */
  proofOk: boolean;
  guardianSetIndex: number;
  /** the Hermes endpoint that served it */
  endpoint?: string;
}

const norm = (id: string) => id.replace(/^0x/, '').toLowerCase();

/**
 * `feed`'s update in the base64 accumulator update `b64`, re-encoded to carry
 * that message alone (a Merkle proof stands on its own, so the VAA still
 * verifies it), or null if `b64` does not carry the feed.
 */
export function readSigned(b64: string, feed: string): SignedFeedUpdate | null {
  const { vaa, updates } = A.decodeAccumulatorUpdate(Buffer.from(b64, 'base64'));
  const parsed = A.parseVaa(vaa);
  const { root, slot } = A.parseMerkleRootPayload(parsed.payload);
  for (const u of updates) {
    const m = A.decodePriceFeedMessage(u.message);
    if (m.feedId.toString('hex') !== norm(feed)) continue;
    return {
      b64: updates.length === 1 ? b64 : A.encodeAccumulatorUpdate(vaa, [u]).toString('base64'),
      feed: norm(feed),
      publishTime: m.publishTime,
      prevPublishTime: m.prevPublishTime,
      price: m.price,
      conf: m.conf,
      expo: m.exponent,
      slot: Number(slot),
      proofOk: A.merkleCheck(root, u.proof, u.message),
      guardianSetIndex: parsed.guardianSetIndex,
    };
  }
  return null;
}

/** Where updates come from: Hermes, or a relay serving Hermes' routes (src/relay.ts). */
export type UpdateSource = Pick<HermesPool, 'updates'>;

/**
 * The update the source serves for `t` (GET /v2/updates/price/{t}, or
 * `latest`) for one feed, from the signed bytes; null when it has none
 * (404). Other failures throw (HermesAuthError, HermesUnavailable).
 */
export async function hermesUpdateAt(src: UpdateSource, t: number | 'latest', feed: string): Promise<SignedFeedUpdate | null> {
  let r;
  try {
    r = await src.updates([norm(feed)], t);
  } catch (e) {
    if (e instanceof HermesUnavailable && e.status === 404) return null;
    throw e;
  }
  for (const b of r.binary) {
    const u = readSigned(b, feed);
    if (u) return { ...u, endpoint: r.endpoint };
  }
  return null;
}

export type Found =
  | { ok: true; update: SignedFeedUpdate; requests: number }
  /**
   * NotYet: nothing at or after t* on the source yet (retry);
   * PastWindow: the first update after t* is past t* + W (the order expires);
   * Missing: the source lacks the update the walk needs, or answers
   * inconsistently (retry, then expire)
   */
  | { ok: false; reason: 'NotYet' | 'PastWindow' | 'Missing'; update?: SignedFeedUpdate; requests: number };

/** The qualifying update for (feed, t*, window), searched as the module comment says, in at most `maxRequests` requests. */
export async function findQualifying(src: UpdateSource, feed: string, tStar: number, windowSecs: number, maxRequests = 6): Promise<Found> {
  let requests = 1;
  let u = await hermesUpdateAt(src, tStar, feed);
  let triedLatest = false;
  const latest = async () => {
    triedLatest = true;
    requests++;
    return hermesUpdateAt(src, 'latest', feed);
  };
  if (!u) {
    u = await latest();
    if (!u) return { ok: false, reason: 'NotYet', requests };
  }
  while (requests <= maxRequests) {
    const w = inOrderWindow(u.prevPublishTime, u.publishTime, tStar, windowSecs);
    if (w.ok) return { ok: true, update: u, requests };
    if (w.reason === 'PastWindow') return { ok: false, reason: 'PastWindow', update: u, requests };
    if (w.reason === 'BeforeTarget') {
      if (triedLatest) return { ok: false, reason: 'NotYet', update: u, requests };
      const l = await latest();
      if (!l || l.publishTime < tStar) return { ok: false, reason: 'NotYet', update: l ?? u, requests };
      u = l;
      continue;
    }
    // NotFirst: step back to the update published at prev_publish_time
    requests++;
    const back = await hermesUpdateAt(src, u.prevPublishTime, feed);
    if (!back || back.publishTime >= u.publishTime || back.publishTime !== u.prevPublishTime) return { ok: false, reason: 'Missing', update: u, requests };
    u = back;
  }
  return { ok: false, reason: 'Missing', update: u, requests };
}

// --- Verification (the relay serves only what it checked) --------------------

export interface GuardianSet {
  index: number;
  /** 20-byte Ethereum-style addresses, by guardian index */
  keys: Buffer[];
}

/**
 * A Wormhole receiver GuardianSet account: 8-byte discriminator, u32 index,
 * u32 count and `count` 20-byte keys, then the creation and expiration times
 * (u32 each), as e2e/genesis.ts writes it.
 */
export function decodeGuardianSet(data: Uint8Array): GuardianSet {
  const b = Buffer.from(data);
  if (b.length < 16) throw new Error('guardian set account too short');
  const index = b.readUInt32LE(8);
  const count = b.readUInt32LE(12);
  if (b.length < 16 + 20 * count) throw new Error(`guardian set account too short for ${count} keys`);
  return { index, keys: Array.from({ length: count }, (_, i) => b.subarray(16 + 20 * i, 36 + 20 * i)) };
}

/**
 * Whether `u` is a genuine Pythnet update for its feed: its message's Merkle
 * proof against the VAA's root, the VAA from Pythnet's emitter (chain 26),
 * signed under `set` by at least `minSignatures` distinct guardians, each
 * signature recovering that guardian's key. The checks the Receiver's Full
 * verification makes, off chain, so the relay never serves a forged update.
 */
export function verifySigned(u: SignedFeedUpdate, set: GuardianSet, minSignatures: number): { ok: true } | { ok: false; why: string } {
  const { vaa } = A.decodeAccumulatorUpdate(Buffer.from(u.b64, 'base64'));
  const v = A.parseVaa(vaa);
  if (!u.proofOk) return { ok: false, why: 'Merkle proof does not check' };
  if (v.emitterChain !== A.PYTHNET_CHAIN || !v.emitterAddress.equals(A.PYTHNET_EMITTER)) return { ok: false, why: 'not from Pythnet' };
  if (v.guardianSetIndex !== set.index) return { ok: false, why: `guardian set ${v.guardianSetIndex}, not ${set.index}` };
  const seen = new Set<number>();
  for (const s of v.signatures) {
    if (seen.has(s.index) || s.index >= set.keys.length) return { ok: false, why: `bad guardian index ${s.index}` };
    seen.add(s.index);
    let signer: Buffer;
    try {
      signer = A.recoverGuardian(v.body, s);
    } catch {
      return { ok: false, why: `signature ${s.index} does not recover` };
    }
    if (!signer.equals(set.keys[s.index])) return { ok: false, why: `signature ${s.index} is not guardian ${s.index}'s` };
  }
  if (seen.size < minSignatures) return { ok: false, why: `${seen.size} signatures, fewer than ${minSignatures}` };
  return { ok: true };
}
