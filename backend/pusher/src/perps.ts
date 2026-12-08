// The perps-core pieces the lag watcher and the pusher need (docs/lp-pool.md
// D55, D57 (2)), without the Anchor client: the ProtocolConfig and Market
// fields they read, and the pause_market instruction. Offsets and
// discriminators are checked against the committed IDL
// (frontend/src/idl/perps_core.json) by the self-test.
import { PublicKey, TransactionInstruction } from '@solana/web3.js';

export const PERPS_CORE_PROGRAM_ID = new PublicKey('Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS');

export const CONFIG_DISCRIMINATOR = Uint8Array.from([207, 91, 250, 28, 152, 179, 215, 209]);
export const MARKET_DISCRIMINATOR = Uint8Array.from([219, 190, 213, 55, 0, 227, 198, 154]);
export const PAUSE_MARKET_DISCRIMINATOR = Uint8Array.from([216, 238, 4, 164, 65, 11, 162, 91]);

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
  liqMaxAgeSecs: 447,
} as const;
/** The account's length up to the last field read here. */
export const MARKET_MIN_LEN = MARKET_OFFSETS.liqMaxAgeSecs + 4;

/** perps-core's `DEFAULT_LIQ_MAX_AGE_SECS` (state/market.rs, D57 (2)). */
export const DEFAULT_LIQ_MAX_AGE_SECS = 15;

export function configAddress(program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('config')], program)[0];
}

export function marketAddress(mint: PublicKey, commodity: string, program = PERPS_CORE_PROGRAM_ID): PublicKey {
  return PublicKey.findProgramAddressSync([Buffer.from('market'), mint.toBuffer(), Buffer.from(commodity)], program)[0];
}

const hasPrefix = (data: Uint8Array, d: Uint8Array) => data.length >= 8 && d.every((b, i) => data[i] === b);

export interface ConfigView {
  admin: PublicKey;
  guardian: PublicKey;
}

export function decodeConfig(data: Uint8Array): ConfigView {
  if (data.length < CONFIG_OFFSETS.guardian + 32 || !hasPrefix(data, CONFIG_DISCRIMINATOR)) throw new Error('not a perps-core ProtocolConfig');
  const key = (o: number) => new PublicKey(data.slice(o, o + 32));
  return { admin: key(CONFIG_OFFSETS.admin), guardian: key(CONFIG_OFFSETS.guardian) };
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
}

export function decodeMarket(data: Uint8Array): MarketView {
  if (data.length < MARKET_MIN_LEN || !hasPrefix(data, MARKET_DISCRIMINATOR)) throw new Error('not a perps-core Market');
  const o = MARKET_OFFSETS;
  const key = (at: number) => new PublicKey(data.slice(at, at + 32));
  const raw = data.slice(o.commodity, o.commodity + 8);
  const end = raw.indexOf(0);
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  return {
    collateralMint: key(o.collateralMint),
    commodity: Buffer.from(end < 0 ? raw : raw.slice(0, end)).toString('ascii'),
    pythPriceFeed: key(o.pythPriceFeed),
    pythFeedId: data.slice(o.pythFeedId, o.pythFeedId + 32),
    oracleProgram: key(o.oracleProgram),
    isPaused: data[o.isPaused] !== 0,
    settled: view.getBigUint64(o.settlementPrice, true) !== 0n,
    liqMaxAgeSecs: view.getUint32(o.liqMaxAgeSecs, true) || DEFAULT_LIQ_MAX_AGE_SECS,
  };
}

/** pause_market: signer (admin or guardian), config, market (writable). No arguments. */
export function pauseMarketIx(signer: PublicKey, market: PublicKey, program = PERPS_CORE_PROGRAM_ID): TransactionInstruction {
  return new TransactionInstruction({
    programId: program,
    keys: [
      { pubkey: signer, isSigner: true, isWritable: false },
      { pubkey: configAddress(program), isSigner: false, isWritable: false },
      { pubkey: market, isSigner: false, isWritable: true },
    ],
    data: Buffer.from(PAUSE_MARKET_DISCRIMINATOR),
  });
}
