// The pusher's configuration from the environment (docs/pusher.md#configuration).
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { Keypair, PublicKey } from '@solana/web3.js';
import { PYTH_FEED_IDS, PYTH_PROGRAM_SETS, type PythProgramSet } from '../../../frontend/src/config/pythFeeds';
import { parseHours, type Hours } from './hours';
import { DEFAULT_POLICY, checkPolicy, type PusherPolicy } from './policy';

export const DEFAULT_HERMES_URLS = ['https://hermes.pyth.network'];

export interface FeeConfig {
  /** fixed compute-unit price (micro-lamports); null = dynamic */
  fixed: number | null;
  min: number;
  max: number;
  percentile: number;
}

export interface Config {
  set: PythProgramSet;
  receiver: PublicKey;
  pushOracle: PublicKey;
  wormhole: PublicKey;
  hermesUrls: string[];
  apiKey: string;
  rpcUrls: string[];
  /** send-only endpoints (JITO_URL) */
  sendOnlyUrls: string[];
  policy: PusherPolicy;
  hours: Hours;
  stallSecs: number;
  /** a lag lasting this long is an alarm */
  lagAlarmSecs: number;
  pollMs: number;
  fee: FeeConfig;
  jitoTipLamports: number;
  /** multiplier on the SDK's per-instruction compute budgets */
  cuMargin: number;
  minBalanceSol: number;
  metricsHost: string;
  metricsPort: number;
  keypairFile: string;
  once: boolean;
  dryRun: boolean;
  commodities: string[];
}

export function num(env: NodeJS.ProcessEnv, name: string, fallback: number): number {
  const raw = env[name];
  if (raw === undefined || raw === '') return fallback;
  const v = Number(raw);
  if (!Number.isFinite(v)) throw new Error(`${name} is not a number: ${raw}`);
  return v;
}

export const list = (s: string | undefined, fallback: string[] = []) =>
  s === undefined ? fallback : s.split(',').map((x) => x.trim()).filter(Boolean);

/** The program pair: required, no default (the two pairs own different feed accounts; docs/lp-pool.md §18 #18). */
export function programPair(env: NodeJS.ProcessEnv) {
  const set = env.PYTH_PROGRAMS;
  if (set !== 'pro' && set !== 'legacy') {
    throw new Error('Set PYTH_PROGRAMS to "pro" or "legacy": the program pair the markets pin (docs/lp-pool.md §18 #18)');
  }
  const p = PYTH_PROGRAM_SETS[set];
  return { set: set as PythProgramSet, receiver: new PublicKey(p.receiver), pushOracle: new PublicKey(p.pushOracle), wormhole: new PublicKey(p.wormhole) };
}

/** Commodities named on the command line, else every one with a feed id in the table. */
export function commodities(argv: string[]): string[] {
  const named = argv.filter((a) => !a.startsWith('--'));
  const known = Object.keys(PYTH_FEED_IDS);
  for (const c of named) {
    if (!known.includes(c)) throw new Error(`Unknown commodity ${c} (known: ${known.join(', ')})`);
    if (!PYTH_FEED_IDS[c]) throw new Error(`${c} has no verified Pyth Core feed id (docs/lp-pool.md §18 #17)`);
  }
  return named.length ? named : known.filter((c) => PYTH_FEED_IDS[c]);
}

export function defaultKeypairFile(env: NodeJS.ProcessEnv): string {
  return env.PUSHER_KEYPAIR || env.ANCHOR_WALLET || path.join(os.homedir(), '.config/solana/id.json');
}

export function loadConfig(argv: string[], env: NodeJS.ProcessEnv = process.env): Config {
  const pair = programPair(env);
  const dryRun = argv.includes('--dry-run');
  const apiKey = env.PYTH_API_KEY ?? '';
  // A dry run without a key still runs, so the 401 path can be seen
  if (!apiKey && !dryRun) throw new Error('Set PYTH_API_KEY: Hermes requires a Pyth API key since 2026-08-26 (docs/lp-pool.md D53)');
  const policy: PusherPolicy = {
    deviationBps: num(env, 'DEVIATION_BPS', DEFAULT_POLICY.deviationBps),
    heartbeatSecs: num(env, 'HEARTBEAT_SECS', DEFAULT_POLICY.heartbeatSecs),
    confChangeBps: num(env, 'CONF_CHANGE_BPS', DEFAULT_POLICY.confChangeBps),
    lagAlertBps: num(env, 'LAG_ALERT_BPS', DEFAULT_POLICY.lagAlertBps),
  };
  checkPolicy(policy);
  const rpcUrls = list(env.RPC_URLS, ['https://api.mainnet-beta.solana.com']);
  if (!rpcUrls.length) throw new Error('RPC_URLS is empty');
  const hermesUrls = list(env.HERMES_URLS ?? env.HERMES_URL, DEFAULT_HERMES_URLS);
  if (!hermesUrls.length) throw new Error('HERMES_URLS is empty');
  const fixed = env.PRIORITY_FEE !== undefined && env.PRIORITY_FEE !== '' ? num(env, 'PRIORITY_FEE', 0) : null;
  const fee: FeeConfig = {
    fixed,
    min: num(env, 'PRIORITY_FEE_MIN', 1_000),
    max: num(env, 'PRIORITY_FEE_MAX', 200_000),
    percentile: num(env, 'PRIORITY_FEE_PERCENTILE', 75),
  };
  if (fee.min < 0 || fee.max < fee.min) throw new Error(`priority fee bounds [${fee.min}, ${fee.max}] are not a range`);
  if (fixed !== null && fixed > fee.max) throw new Error(`PRIORITY_FEE ${fixed} is above PRIORITY_FEE_MAX ${fee.max}`);
  const stallSecs = num(env, 'STALL_ALERT_SECS', 30);
  const pollMs = num(env, 'POLL_MS', 1_000);
  if (pollMs < 100 || pollMs > policy.heartbeatSecs * 1_000) throw new Error(`POLL_MS ${pollMs}: must be in [100, heartbeat]`);
  return {
    ...pair,
    hermesUrls,
    apiKey,
    rpcUrls,
    sendOnlyUrls: list(env.JITO_URL),
    policy,
    hours: parseHours(env.MARKET_HOURS),
    stallSecs,
    lagAlarmSecs: num(env, 'LAG_ALARM_SECS', 10),
    pollMs,
    fee,
    jitoTipLamports: num(env, 'JITO_TIP_LAMPORTS', 0),
    cuMargin: (() => {
      const m = num(env, 'CU_MARGIN', 1.3);
      if (m < 1 || m > 3) throw new Error(`CU_MARGIN ${m}: must be in [1, 3]`);
      return m;
    })(),
    minBalanceSol: num(env, 'MIN_BALANCE_SOL', 0.5),
    metricsHost: env.METRICS_HOST ?? '127.0.0.1',
    metricsPort: num(env, 'METRICS_PORT', 9464),
    keypairFile: defaultKeypairFile(env),
    once: argv.includes('--once'),
    dryRun,
    commodities: commodities(argv),
  };
}

export function loadKeypair(file: string): Keypair {
  return Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(file, 'utf8'))));
}
