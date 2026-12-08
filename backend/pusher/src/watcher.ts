// Guardian lag watcher (docs/lp-pool.md §18 #21, D55, D57). Pauses a
// market once its pinned Pyth account is too old for liquidations, past the
// market's liq_max_age_secs by the cluster clock, while Hermes has a newer
// update, for PAUSE_AFTER_SECS in a row: the pusher is down or its pushes
// are not landing, and the keeper cannot liquidate or ADL on that price.
// Run it apart from the pusher (another host, other RPCs), since the pusher
// failing is what it watches for.
//
// Why that trigger and no tighter one (critique #12 of the delayed-order
// plan): fills no longer read the pinned price (an order fills at the update
// of its own t*, D57), so a pinned price that lags Hermes gives no trader an
// edge, and a pause is not free: every pause cancels every pending open and
// LP deposit committed before it (Market.paused_at). What a lagging pinned
// price still stalls is liquidation and ADL (D57 (2)), so the watcher pauses
// only when those stall, and new positions stop until the feed is fixed.
//
//   PERPS_COLLATERAL_MINT=<mint> GUARDIAN_KEYPAIR=~/guardian.json PYTH_API_KEY=... \
//     RPC_URLS=https://a,https://b npx tsx src/watcher.ts [--dry-run] [COMMODITY ...]
//
// Environment:
//   PERPS_COLLATERAL_MINT  the markets' collateral mint (required): market PDA seed
//   GUARDIAN_KEYPAIR       the protocol guardian's keypair file (required unless
//                          --dry-run); the admin key is accepted with a warning
//   PYTH_API_KEY           Pyth API key (required)
//   HERMES_URL             default https://hermes.pyth.network
//   RPC_URLS               comma-separated; the first reads and confirms, every one
//                          gets the pause (default https://api.mainnet-beta.solana.com)
//   PERPS_PROGRAM_ID       default Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS
//   PAUSE_AFTER_SECS       pause after stalled this long in a row (default 5)
//   POLL_MS                loop period (default 1000)
//
// It only ever sends pause_market. It cannot unpause: resuming a market is
// the admin's update_market_config, after the cause is fixed. A pause stops
// new opens and LP deposits and cancels the pending ones with no fee;
// closes, liquidations, funding and LP withdrawals continue (pause_market.rs,
// Market::pause_cancels).
import { Keypair, PublicKey, SYSVAR_CLOCK_PUBKEY, TransactionMessage, VersionedTransaction } from '@solana/web3.js';
import { PYTH_FEED_IDS, feedIdToHex } from '../../../frontend/src/config/pythFeeds';
import { parsePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';
import { DEFAULT_WATCH_POLICY, LagTracker, checkWatchPolicy, type Observation, type WatchPolicy } from './lag-watch';
import { list, loadKeypair } from './config';
import { HermesAuthError, HermesPool } from './hermes';
import { log } from './log';
import { Rpcs, sendInOrder } from './rpc';
import { PERPS_CORE_PROGRAM_ID, configAddress, decodeConfig, decodeMarket, marketAddress, pauseMarketIx, type MarketView } from './perps';
import { clockUnixTimestamp, deviationBps, type Quote } from './policy';

export interface WatchConfig {
  program: PublicKey;
  mint: PublicKey;
  commodities: string[];
  hermesUrls: string[];
  apiKey: string;
  rpcUrls: string[];
  policy: WatchPolicy;
  pollMs: number;
  dryRun: boolean;
  keypairFile?: string;
  /** set variables that no longer do anything (LAG_BPS: the trigger is no longer a price lag), reported at start */
  ignored: string[];
}

function num(env: NodeJS.ProcessEnv, name: string, fallback: number): number {
  const raw = env[name];
  if (raw === undefined || raw === '') return fallback;
  const v = Number(raw);
  if (!Number.isFinite(v)) throw new Error(`${name} is not a number: ${raw}`);
  return v;
}

export function loadWatchConfig(argv: string[], env: NodeJS.ProcessEnv = process.env): WatchConfig {
  const dryRun = argv.includes('--dry-run');
  if (!env.PERPS_COLLATERAL_MINT) throw new Error('Set PERPS_COLLATERAL_MINT: the markets\' collateral mint');
  const mint = new PublicKey(env.PERPS_COLLATERAL_MINT);
  const apiKey = env.PYTH_API_KEY ?? '';
  if (!apiKey) throw new Error('Set PYTH_API_KEY: Hermes requires a Pyth API key since 2026-08-26 (docs/lp-pool.md D53)');
  if (!dryRun && !env.GUARDIAN_KEYPAIR) throw new Error('Set GUARDIAN_KEYPAIR to the protocol guardian\'s keypair file (or use --dry-run)');
  const named = argv.filter((a) => !a.startsWith('--'));
  const known = Object.keys(PYTH_FEED_IDS);
  for (const c of named) if (!known.includes(c)) throw new Error(`Unknown commodity ${c} (known: ${known.join(', ')})`);
  const policy: WatchPolicy = {
    pauseAfterSecs: num(env, 'PAUSE_AFTER_SECS', DEFAULT_WATCH_POLICY.pauseAfterSecs),
  };
  checkWatchPolicy(policy);
  const rpcUrls = (env.RPC_URLS ?? 'https://api.mainnet-beta.solana.com').split(',').map((s) => s.trim()).filter(Boolean);
  if (!rpcUrls.length) throw new Error('RPC_URLS is empty');
  return {
    program: env.PERPS_PROGRAM_ID ? new PublicKey(env.PERPS_PROGRAM_ID) : PERPS_CORE_PROGRAM_ID,
    mint,
    commodities: named.length ? named : known.filter((c) => PYTH_FEED_IDS[c]),
    hermesUrls: list(env.HERMES_URLS ?? env.HERMES_URL, ['https://hermes.pyth.network']),
    apiKey,
    rpcUrls,
    policy,
    pollMs: num(env, 'POLL_MS', 1_000),
    dryRun,
    keypairFile: env.GUARDIAN_KEYPAIR,
    ignored: env.LAG_BPS ? ['LAG_BPS'] : [],
  };
}

/**
 * One market's reading at cluster time `now`: `lagging` when Hermes has a
 * newer update than the pinned account and the account is older than the
 * market's liq_max_age_secs (liquidate and adl refuse it), `ok` otherwise,
 * or `unknown` with the reason it could not be made. `bps` is how far
 * Hermes is from the stored price, reported with the evidence; a price
 * move alone is no trigger (the module comment says why).
 */
export function observe(
  m: MarketView,
  info: { owner: PublicKey; data: Uint8Array } | null,
  hermes: Quote | undefined,
  now: number
): { obs: Observation; why?: string; stored?: Quote; ageSecs?: number; bps?: number } {
  if (!hermes) return { obs: 'unknown', why: 'no Hermes price' };
  if (!info) return { obs: 'unknown', why: 'pinned feed account missing' };
  if (!info.owner.equals(m.oracleProgram)) return { obs: 'unknown', why: `pinned feed owned by ${info.owner}, not ${m.oracleProgram}` };
  const p = parsePriceUpdateV2(info.data);
  if (!p.ok) return { obs: 'unknown', why: `pinned feed unusable (${p.reason})` };
  if (feedIdToHex(p.update.feedId) !== feedIdToHex(m.pythFeedId)) return { obs: 'unknown', why: 'pinned feed carries another feed id' };
  const stored: Quote = { price: p.update.price, exponent: p.update.exponent, publishTime: Number(p.update.publishTime) };
  const ageSecs = now - stored.publishTime;
  const bps = deviationBps(hermes, stored);
  const stalled = hermes.publishTime > stored.publishTime && ageSecs > m.liqMaxAgeSecs;
  return { obs: stalled ? 'lagging' : 'ok', stored, ageSecs, bps };
}

export async function watch(cfg: WatchConfig): Promise<void> {
  const rpcs = new Rpcs(cfg.rpcUrls);
  const primary = rpcs.primary;
  const signer = cfg.dryRun ? null : loadKeypair(cfg.keypairFile!);
  const configInfo = await primary.getAccountInfo(configAddress(cfg.program));
  if (!configInfo) throw new Error(`no perps-core config at ${configAddress(cfg.program)}`);
  const roles = decodeConfig(configInfo.data);
  if (signer) {
    if (signer.publicKey.equals(roles.guardian)) {
      // the intended key: it can pause and nothing else
    } else if (signer.publicKey.equals(roles.admin)) {
      log('adminKey', { warning: 'running with the admin key; use the guardian key, which can only pause' });
    } else {
      throw new Error(`${signer.publicKey} is neither the guardian (${roles.guardian}) nor the admin: it cannot pause`);
    }
  }
  const markets = cfg.commodities.map((commodity) => ({ commodity, address: marketAddress(cfg.mint, commodity, cfg.program) }));
  const hermes = new HermesPool(cfg.hermesUrls, cfg.apiKey);
  const tracker = new LagTracker(cfg.policy);
  const lastState = new Map<string, string>();
  const lastWhy = new Map<string, string | undefined>();
  const note = (commodity: string, state: string, fields: Record<string, unknown> = {}) => {
    if (lastState.get(commodity) === state) return;
    lastState.set(commodity, state);
    log(state, { commodity, ...fields });
  };
  log('watchStart', {
    program: cfg.program.toBase58(),
    guardian: roles.guardian.toBase58(),
    signer: signer?.publicKey.toBase58() ?? null,
    markets: markets.map((m) => ({ commodity: m.commodity, address: m.address.toBase58() })),
    policy: cfg.policy,
    dryRun: cfg.dryRun,
    ...(cfg.ignored.length ? { ignored: cfg.ignored, note: 'the watcher pauses on a pinned price too old for liquidations, not on a price lag' } : {}),
  });

  for (;;) {
    const started = Date.now();
    try {
      const infos = await primary.getMultipleAccountsInfo(markets.map((m) => m.address));
      const live: { commodity: string; address: PublicKey; view: MarketView }[] = [];
      markets.forEach((m, i) => {
        const info = infos[i];
        if (!info || !info.owner.equals(cfg.program)) return note(m.commodity, 'noMarket', { address: m.address.toBase58() });
        const view = decodeMarket(info.data);
        if (view.settled) return note(m.commodity, 'marketSettled');
        if (view.isPaused) {
          tracker.reset(m.commodity);
          return note(m.commodity, 'marketPaused');
        }
        note(m.commodity, 'watching', { feed: view.pythPriceFeed.toBase58(), feedId: feedIdToHex(view.pythFeedId) });
        live.push({ ...m, view });
      });
      if (live.length) {
        const ids = [...new Set(live.map((m) => feedIdToHex(m.view.pythFeedId)))];
        const [reads, quotes] = await Promise.all([
          primary.getMultipleAccountsInfo([...live.map((m) => m.view.pythPriceFeed), SYSVAR_CLOCK_PUBKEY]),
          hermes.latest(ids, false).then((h) => h.quotes).catch((e) => {
            // A refused key is fatal here too: it will not fix itself
            if (e instanceof HermesAuthError) throw e;
            log('hermesError', { message: e instanceof Error ? e.message : String(e) });
            return new Map<string, Quote>();
          }),
        ]);
        const now = Date.now() / 1000;
        // Ages by the cluster clock, read with the feeds, as liquidate's;
        // wall time (about a second ahead, D57 (3)) only if it is missing
        const clock = reads[live.length];
        const chainNow = (clock && clockUnixTimestamp(clock.data)) ?? Math.floor(now);
        for (const [i, m] of live.entries()) {
          const hq = quotes.get(feedIdToHex(m.view.pythFeedId));
          const { obs, why, stored, ageSecs, bps } = observe(m.view, reads[i], hq, chainNow);
          // Logged when the reason changes, not every tick
          if (why !== lastWhy.get(m.commodity)) {
            if (why) log('unknown', { commodity: m.commodity, why });
            lastWhy.set(m.commodity, why);
          }
          const v = tracker.observe(m.commodity, obs, now);
          if (v.action === 'none') continue;
          const evidence = {
            commodity: m.commodity,
            laggingSecs: Number(v.laggingSecs.toFixed(1)),
            hermesPrice: hq!.price,
            hermesPublishTime: hq!.publishTime,
            storedPrice: stored!.price,
            storedPublishTime: stored!.publishTime,
            exponent: hq!.exponent,
            ageSecs,
            liqMaxAgeSecs: m.view.liqMaxAgeSecs,
            bps,
          };
          if (v.action === 'wait') {
            log('lagging', evidence);
            continue;
          }
          if (!signer) {
            log('wouldPause', evidence);
            tracker.reset(m.commodity);
            continue;
          }
          const { blockhash } = await primary.getLatestBlockhash('confirmed');
          const msg = new TransactionMessage({ payerKey: signer.publicKey, recentBlockhash: blockhash, instructions: [pauseMarketIx(signer.publicKey, m.address, cfg.program)] }).compileToV0Message();
          const tx = new VersionedTransaction(msg);
          tx.sign([signer]);
          const [{ signature }] = await sendInOrder([tx], rpcs);
          tracker.reset(m.commodity);
          log('paused', { ...evidence, signature });
        }
      }
    } catch (e) {
      if (e instanceof HermesAuthError) throw e;
      log('error', { message: e instanceof Error ? e.message : String(e) });
    }
    await new Promise((r) => setTimeout(r, Math.max(0, cfg.pollMs - (Date.now() - started))));
  }
}

if (require.main === module) {
  let cfg: WatchConfig;
  try {
    cfg = loadWatchConfig(process.argv.slice(2));
  } catch (e) {
    console.error((e as Error).message);
    process.exit(2);
  }
  watch(cfg).catch((e) => {
    log('fatal', { message: e instanceof Error ? e.message : String(e) });
    process.exit(1);
  });
}
