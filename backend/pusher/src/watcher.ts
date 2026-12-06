// Guardian lag watcher (docs/lp-pool.md §18 #21, D55). Pauses a market when
// its pinned Pyth account has lagged Hermes past LAG_BPS for PAUSE_AFTER_SECS
// in a row: the pusher is down, or the price moves faster than it can push.
// Run it apart from the pusher (another host, other RPCs), since the pusher
// failing is what it watches for.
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
//   LAG_BPS                lagging = Hermes newer and at least this far away (default 10)
//   PAUSE_AFTER_SECS       pause after lagging this long in a row (default 5)
//   POLL_MS                loop period (default 1000)
//
// It only ever sends pause_market. It cannot unpause: resuming a market is
// the admin's update_market_config, after the cause is fixed. Pause stops
// new positions and LP deposits; closes, liquidations, funding and LP
// withdrawals continue (pause_market.rs).
import { Keypair, PublicKey, TransactionMessage, VersionedTransaction } from '@solana/web3.js';
import { PYTH_FEED_IDS, feedIdToHex } from '../../../frontend/src/config/pythFeeds';
import { parsePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';
import { DEFAULT_WATCH_POLICY, LagTracker, checkWatchPolicy, type Observation, type WatchPolicy } from './lag-watch';
import { list, loadKeypair } from './config';
import { HermesAuthError, HermesPool } from './hermes';
import { log } from './log';
import { Rpcs, sendInOrder } from './rpc';
import { PERPS_CORE_PROGRAM_ID, configAddress, decodeConfig, decodeMarket, marketAddress, pauseMarketIx, type MarketView } from './perps';
import { lagging, type Quote } from './policy';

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
    lagBps: num(env, 'LAG_BPS', DEFAULT_WATCH_POLICY.lagBps),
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
  };
}

/** One market's reading: what the account holds and what Hermes has, or why it could not be read. */
export function observe(m: MarketView, info: { owner: PublicKey; data: Uint8Array } | null, hermes: Quote | undefined, policy: WatchPolicy): { obs: Observation; why?: string; stored?: Quote } {
  if (!hermes) return { obs: 'unknown', why: 'no Hermes price' };
  if (!info) return { obs: 'unknown', why: 'pinned feed account missing' };
  if (!info.owner.equals(m.oracleProgram)) return { obs: 'unknown', why: `pinned feed owned by ${info.owner}, not ${m.oracleProgram}` };
  const p = parsePriceUpdateV2(info.data);
  if (!p.ok) return { obs: 'unknown', why: `pinned feed unusable (${p.reason})` };
  if (feedIdToHex(p.update.feedId) !== feedIdToHex(m.pythFeedId)) return { obs: 'unknown', why: 'pinned feed carries another feed id' };
  const stored: Quote = { price: p.update.price, exponent: p.update.exponent, publishTime: Number(p.update.publishTime) };
  const isLagging = lagging(stored, hermes, { lagAlertBps: policy.lagBps });
  return { obs: isLagging ? 'lagging' : 'ok', stored };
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
        const [feeds, quotes] = await Promise.all([
          primary.getMultipleAccountsInfo(live.map((m) => m.view.pythPriceFeed)),
          hermes.latest(ids, false).then((h) => h.quotes).catch((e) => {
            // A refused key is fatal here too: it will not fix itself
            if (e instanceof HermesAuthError) throw e;
            log('hermesError', { message: e instanceof Error ? e.message : String(e) });
            return new Map<string, Quote>();
          }),
        ]);
        const now = Date.now() / 1000;
        for (const [i, m] of live.entries()) {
          const hq = quotes.get(feedIdToHex(m.view.pythFeedId));
          const { obs, why, stored } = observe(m.view, feeds[i], hq, cfg.policy);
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
