// Price pusher for the commodity markets' Pyth feeds (docs/pusher.md;
// docs/lp-pool.md §18 #19, #21; D54, D56). Keeps each market's pinned
// account, the push oracle's shard-0 PriceUpdateV2 PDA for its feed id,
// fresh from Hermes, and creates it with the first push (before
// initialize_market can run).
//
//   PYTH_PROGRAMS=pro PYTH_API_KEY=... RPC_URLS=https://a,https://b \
//     npx tsx src/main.ts [--once] [--dry-run] [COMMODITY ...]
//
// Configuration: src/config.ts and docs/pusher.md#configuration.
// Output is one JSON object per line (src/log.ts); metrics and /health on
// METRICS_HOST:METRICS_PORT (src/metrics.ts).
//
// The pusher only ever writes the push oracle's own accounts through Pyth's
// SDK (@pythnetwork/pyth-solana-receiver, addUpdatePriceFeed on shard 0): it
// holds no perps-core role and cannot move a market. Exit codes: 0 stopped
// (SIGTERM/SIGINT or --once), 1 fatal, 2 configuration (the environment
// only; a market whose liq_max_age_secs the policy cannot keep is an alarm,
// D57 (2)), 3 Hermes refused the API key.
import { Wallet } from '@coral-xyz/anchor';
import { PythSolanaReceiver } from '@pythnetwork/pyth-solana-receiver';
import { Keypair, SYSVAR_CLOCK_PUBKEY, type VersionedTransaction } from '@solana/web3.js';
import { PYTH_PUSH_SHARD_ID } from '../../../frontend/src/config/pythFeeds';
import { loadConfig, loadKeypair, type Config } from './config';
import { feedsFor, storedQuote, type Feed } from './feeds';
import { HermesAuthError, HermesPool } from './hermes';
import { feedState, sessionOpen, type FeedState } from './hours';
import { errMsg, log } from './log';
import { Registry, serve } from './metrics';
import { decodeMarket, marketAddress } from './perps';
import { backoffMs, checkPolicy, clockUnixTimestamp, decide, lagging, priorityFee, type Decision, type Quote } from './policy';
import { Rpcs, sendInOrder, txCost } from './rpc';

/** How often the markets' `liq_max_age_secs` are re-read (D57 (2)). */
const MARKET_CHECK_MS = 60_000;

// Re-exported for the lag watcher (src/watcher.ts)
export { log } from './log';
export { loadConfig } from './config';

export function pusherMetrics(reg = new Registry()) {
  return {
    reg,
    onchainAge: reg.gauge('pusher_feed_onchain_age_seconds', 'Cluster clock minus the publish time of the update in the pinned account'),
    onchainAgeMax: reg.gauge('pusher_feed_onchain_age_max_seconds', 'Largest on-chain age seen while the session was open, since start'),
    hermesAge: reg.gauge('pusher_feed_hermes_age_seconds', "Seconds since the publish time of Hermes' latest update"),
    state: reg.gauge('pusher_feed_state', 'Feed state (1 for the current one): live, closed, stalled, missing, bad, unknown'),
    lastPush: reg.gauge('pusher_feed_last_push_timestamp_seconds', 'Unix time of the last confirmed push of the feed'),
    pushes: reg.counter('pusher_pushes_total', 'Feed updates pushed and confirmed, by reason'),
    failures: reg.counter('pusher_push_failures_total', 'Feed updates that failed to push'),
    txs: reg.counter('pusher_transactions_total', 'Transactions confirmed'),
    cu: reg.counter('pusher_compute_units_total', 'Compute units consumed by confirmed transactions'),
    fees: reg.counter('pusher_fee_lamports_total', 'Fees paid by confirmed transactions (lamports)'),
    bytes: reg.counter('pusher_transaction_bytes_total', 'Serialized size of confirmed transactions'),
    pushesBatches: reg.counter('pusher_push_batches_total', 'Pushes (one Hermes update posted, any number of feeds)'),
    latency: reg.gauge('pusher_last_push_latency_ms', 'First send to confirmation of the last push (all its transactions)'),
    fee: reg.gauge('pusher_priority_fee_micro_lamports', 'Compute-unit price bid on the last push'),
    balance: reg.gauge('pusher_balance_sol', 'Fee payer balance'),
    balanceLow: reg.gauge('pusher_balance_low', '1 while the fee payer is below MIN_BALANCE_SOL'),
    hermesErrors: reg.counter('pusher_hermes_errors_total', 'Hermes requests that failed on every endpoint'),
    rpcErrors: reg.counter('pusher_rpc_errors_total', 'RPC reads that failed on every endpoint'),
    tick: reg.gauge('pusher_last_tick_timestamp_seconds', 'Unix time of the last completed loop'),
    liqMaxAge: reg.gauge('pusher_market_liq_max_age_seconds', "The market's liq_max_age_secs: the oldest pinned price liquidations accept"),
    liqAgeTooShort: reg.gauge('pusher_market_liq_age_too_short', "1 while heartbeat + push latency + the keeper's guard is past the market's liq_max_age_secs"),
  };
}
export type PusherMetrics = ReturnType<typeof pusherMetrics>;

const STATES: FeedState[] = ['live', 'closed', 'stalled', 'missing', 'bad', 'unknown'];

interface FeedRuntime {
  state: FeedState;
  lastHermesPublish: number;
  /** wall time when Hermes' publish time last advanced */
  hermesAdvancedAt: number;
  lastPushAt: number | null;
  consecutiveFailures: number;
  /** cluster clock minus the stored publish time (perps-core's age) */
  onchainAge: number | null;
  /** the market's liq_max_age_secs, once read (D57 (2)) */
  liqMaxAgeSecs: number | null;
  /** whether heartbeat + push latency + the keeper's guard is past it */
  liqAgeAlarmed: boolean;
  /** wall time since when the stored price has lagged Hermes (null: not lagging) */
  lagSince: number | null;
  lagAlarmed: boolean;
}

export class Pusher {
  readonly feeds: Feed[];
  readonly rt = new Map<string, FeedRuntime>();
  readonly m: PusherMetrics;
  private sdk: PythSolanaReceiver;
  private payer: Keypair;
  private hermes: HermesPool;
  readonly rpcs: Rpcs;
  private stopping = false;
  private wake: (() => void) | null = null;
  private lastBalanceCheck = 0;
  private lastFee = { at: 0, value: 0 };
  private lastTickAt = 0;
  private lastMarketCheck = 0;
  private clockMissingLogged = false;
  private fatal: string | null = null;

  constructor(readonly cfg: Config, metrics = pusherMetrics()) {
    this.m = metrics;
    this.rpcs = new Rpcs(cfg.rpcUrls, cfg.sendOnlyUrls);
    // A dry run never loads the key: it builds with a throwaway payer and signs nothing
    this.payer = cfg.dryRun ? Keypair.generate() : loadKeypair(cfg.keypairFile);
    this.sdk = new PythSolanaReceiver({
      connection: this.rpcs.primary,
      wallet: new Wallet(this.payer),
      receiverProgramId: cfg.receiver,
      pushOracleProgramId: cfg.pushOracle,
      wormholeProgramId: cfg.wormhole,
    });
    this.hermes = new HermesPool(cfg.hermesUrls, cfg.apiKey);
    this.feeds = feedsFor(cfg.commodities, cfg.pushOracle);
    for (const f of this.feeds) {
      // Our derivation and the SDK's must name the same account, or the
      // pusher would keep a feed fresh that no market pins
      const sdk = this.sdk.getPriceFeedAccountAddress(PYTH_PUSH_SHARD_ID, f.id);
      if (!sdk.equals(f.account)) throw new Error(`${f.commodity}: SDK feed account ${sdk} differs from ${f.account}`);
      this.rt.set(f.commodity, { state: 'unknown', lastHermesPublish: 0, hermesAdvancedAt: Date.now() / 1000, lastPushAt: null, consecutiveFailures: 0, onchainAge: null, liqMaxAgeSecs: null, liqAgeAlarmed: false, lagSince: null, lagAlarmed: false });
    }
  }

  health() {
    const now = Date.now() / 1000;
    const tickAge = this.lastTickAt ? now - this.lastTickAt : null;
    const ok = !this.fatal && tickAge !== null && tickAge < Math.max(15, (5 * this.cfg.pollMs) / 1000);
    return {
      ok,
      fatal: this.fatal,
      dryRun: this.cfg.dryRun,
      tickAgeSecs: tickAge,
      payer: this.cfg.dryRun ? null : this.payer.publicKey.toBase58(),
      balanceSol: this.m.balance.get() ?? null,
      feeds: Object.fromEntries(
        this.feeds.map((f) => {
          const r = this.rt.get(f.commodity)!;
          return [f.commodity, { account: f.account.toBase58(), state: r.state, onchainAgeSecs: r.onchainAge, liqMaxAgeSecs: r.liqMaxAgeSecs, liqAgeTooShort: r.liqAgeAlarmed, lastPushAt: r.lastPushAt, consecutiveFailures: r.consecutiveFailures }];
        })
      ),
    };
  }

  stop(): void {
    this.stopping = true;
    this.wake?.();
  }

  private sleep(ms: number): Promise<void> {
    return new Promise((r) => {
      const t = setTimeout(r, ms);
      this.wake = () => {
        clearTimeout(t);
        r();
      };
    });
  }

  /** Runs until stop() (or one pass with --once); resolves to whether the last pass failed. */
  async run(): Promise<boolean> {
    log('start', {
      programs: this.cfg.set,
      receiver: this.cfg.receiver.toBase58(),
      pushOracle: this.cfg.pushOracle.toBase58(),
      hermes: this.cfg.hermesUrls,
      rpcs: this.cfg.rpcUrls.length,
      sendOnly: this.cfg.sendOnlyUrls.length,
      payer: this.cfg.dryRun ? null : this.payer.publicKey.toBase58(),
      policy: this.cfg.policy,
      hours: this.cfg.hours,
      fee: this.cfg.fee,
      cuMargin: this.cfg.cuMargin,
      jitoTipLamports: this.cfg.jitoTipLamports,
      feeds: this.feeds.map((f) => ({ commodity: f.commodity, id: f.id, account: f.account.toBase58() })),
      markets: this.cfg.markets ? { program: this.cfg.markets.program.toBase58(), mint: this.cfg.markets.mint.toBase58() } : null,
      dryRun: this.cfg.dryRun,
    });
    if (!this.cfg.markets) log('liqAgeUnchecked', { message: 'PERPS_COLLATERAL_MINT unset: the policy is checked against the default liq_max_age_secs only' });
    let failures = 0;
    while (!this.stopping) {
      const started = Date.now();
      try {
        await this.checkBalance();
        await this.checkMarkets();
        await this.tick();
        failures = 0;
        this.lastTickAt = Date.now() / 1000;
        this.m.tick.set(Math.floor(this.lastTickAt));
      } catch (e) {
        if (e instanceof HermesAuthError) {
          this.fatal = e.message;
          log('hermesAuth', { status: e.status, endpoint: e.url, message: e.message });
          throw e;
        }
        failures++;
        log('error', { message: errMsg(e), consecutive: failures });
      }
      if (this.cfg.once) break;
      // Capped at the heartbeat: a retry every few seconds stays far inside the 60 s age limit
      const wait = Math.max(this.cfg.pollMs - (Date.now() - started), backoffMs(failures, this.cfg.pollMs, this.cfg.policy.heartbeatSecs * 1_000));
      await this.sleep(wait);
    }
    log('stop', { reason: this.cfg.once ? 'once' : 'signal' });
    return failures > 0;
  }

  private async checkBalance(): Promise<void> {
    if (this.cfg.dryRun || Date.now() - this.lastBalanceCheck < 30_000) return;
    this.lastBalanceCheck = Date.now();
    const sol = (await this.rpcs.read((c) => c.getBalance(this.payer.publicKey))) / 1e9;
    this.m.balance.set(sol);
    const low = sol < this.cfg.minBalanceSol;
    this.m.balanceLow.set(low ? 1 : 0);
    if (low) log('lowBalance', { payer: this.payer.publicKey.toBase58(), sol, min: this.cfg.minBalanceSol });
  }

  /**
   * D57 (2): read each commodity's market, at the first pass and every
   * MARKET_CHECK_MS after (`force`: now), and check the policy against its
   * `liq_max_age_secs` (checkPolicy). A market that fails is an alarm,
   * `liqAgeTooShort`, logged when it starts and ends, at start as later: the
   * pusher keeps pushing every feed, that market's included. Exiting would
   * stop every feed's pushes, and systemd does not restart an exit 2. A
   * market not created yet is skipped; a failed read is retried at the next
   * check.
   */
  async checkMarkets(force = false): Promise<void> {
    const mc = this.cfg.markets;
    if (!mc || (!force && Date.now() - this.lastMarketCheck < MARKET_CHECK_MS)) return;
    this.lastMarketCheck = Date.now();
    const addresses = this.feeds.map((f) => marketAddress(mc.mint, f.commodity, mc.program));
    let infos;
    try {
      infos = await this.rpcs.read((c) => c.getMultipleAccountsInfo(addresses));
    } catch (e) {
      this.m.rpcErrors.inc();
      log('error', { message: `reading the markets: ${errMsg(e)}` });
      return;
    }
    this.feeds.forEach((f, i) => {
      const info = infos[i];
      if (!info || !info.owner.equals(mc.program)) return;
      const r = this.rt.get(f.commodity)!;
      let liqMaxAgeSecs: number;
      try {
        liqMaxAgeSecs = decodeMarket(info.data).liqMaxAgeSecs;
      } catch (e) {
        log('error', { commodity: f.commodity, market: addresses[i].toBase58(), message: errMsg(e) });
        return;
      }
      r.liqMaxAgeSecs = liqMaxAgeSecs;
      this.m.liqMaxAge.set(liqMaxAgeSecs, { feed: f.commodity });
      let problem: string | null = null;
      try {
        checkPolicy(this.cfg.policy, liqMaxAgeSecs, `the ${f.commodity} market`);
      } catch (e) {
        problem = errMsg(e);
      }
      if (problem && !r.liqAgeAlarmed) log('liqAgeTooShort', { commodity: f.commodity, market: addresses[i].toBase58(), liqMaxAgeSecs, message: problem });
      if (!problem && r.liqAgeAlarmed) log('liqAgeOk', { commodity: f.commodity, liqMaxAgeSecs });
      r.liqAgeAlarmed = problem !== null;
      this.m.liqAgeTooShort.set(problem ? 1 : 0, { feed: f.commodity });
    });
  }

  private setState(f: Feed, r: FeedRuntime, s: FeedState, fields: Record<string, unknown> = {}): void {
    for (const x of STATES) this.m.state.set(x === s ? 1 : 0, { feed: f.commodity, state: x });
    if (r.state === s) return;
    const prev = r.state;
    r.state = s;
    const event = { closed: 'marketClosed', live: 'marketLive', stalled: 'hermesStalled', missing: 'feedMissing', bad: 'badAccount', unknown: 'unknown' }[s];
    log(event, { commodity: f.commodity, from: prev, ...fields });
  }

  async tick(): Promise<void> {
    const ids = this.feeds.map((f) => f.id);
    const [hl, infos] = await Promise.all([
      this.hermes.latest(ids, false).catch((e) => {
        if (!(e instanceof HermesAuthError)) this.m.hermesErrors.inc();
        throw e;
      }),
      // The Clock sysvar in the same read: perps-core ages a price by the
      // cluster clock, which trails wall time by about a second (D57 (3))
      this.rpcs.read((c) => c.getMultipleAccountsInfo([...this.feeds.map((f) => f.account), SYSVAR_CLOCK_PUBKEY])).catch((e) => {
        this.m.rpcErrors.inc();
        throw e;
      }),
    ]);
    const now = Date.now() / 1000;
    const clock = infos[this.feeds.length];
    const fromClock = clock ? clockUnixTimestamp(clock.data) : null;
    if (fromClock === null && !this.clockMissingLogged) {
      log('warn', { message: 'no Clock sysvar in the read: ages are measured by wall time' });
      this.clockMissingLogged = true;
    }
    const chainNow = fromClock ?? Math.floor(now);
    const due: { feed: Feed; d: Decision }[] = [];
    this.feeds.forEach((feed, i) => {
      const r = this.rt.get(feed.commodity)!;
      const hq = hl.quotes.get(feed.id);
      const open = sessionOpen(this.cfg.hours, now);
      let stored: Quote | null;
      try {
        stored = storedQuote(feed, infos[i], this.cfg.receiver);
      } catch (e) {
        // Never push over an account the markets would refuse: report it
        this.setState(feed, r, 'bad', { account: feed.account.toBase58(), message: errMsg(e) });
        return;
      }
      r.onchainAge = stored ? chainNow - stored.publishTime : null;
      if (stored) {
        this.m.onchainAge.set(Math.round(r.onchainAge!), { feed: feed.commodity });
        if (open) this.m.onchainAgeMax.set(Math.max(this.m.onchainAgeMax.get({ feed: feed.commodity }) ?? 0, Math.round(r.onchainAge!)), { feed: feed.commodity });
      }
      if (!hq) {
        log('noHermesPrice', { commodity: feed.commodity, id: feed.id });
        return;
      }
      if (hq.publishTime > r.lastHermesPublish) {
        r.lastHermesPublish = hq.publishTime;
        r.hermesAdvancedAt = now;
      }
      this.m.hermesAge.set(Math.round(now - hq.publishTime), { feed: feed.commodity });
      if (!stored) this.setState(feed, r, 'missing', { account: feed.account.toBase58() });
      else this.setState(feed, r, feedState(open, now - r.hermesAdvancedAt, this.cfg.stallSecs), { hermesPublishTime: hq.publishTime });
      if (lagging(stored, hq, this.cfg.policy) && stored) {
        // A lag of a pass or two before the next push is normal (warn);
        // one that lasts LAG_ALARM_SECS means pushes are not landing (alarm)
        r.lagSince ??= now;
        const fields = { commodity: feed.commodity, hermesPrice: hq.price, storedPrice: stored.price, exponent: hq.exponent, hermesPublishTime: hq.publishTime, storedPublishTime: stored.publishTime, laggingSecs: Math.round(now - r.lagSince) };
        log('lag', fields);
        if (!r.lagAlarmed && now - r.lagSince >= this.cfg.lagAlarmSecs) {
          r.lagAlarmed = true;
          log('lagPersistent', fields);
        }
      } else {
        r.lagSince = null;
        r.lagAlarmed = false;
      }
      const d = decide(stored, hq, chainNow, this.cfg.policy);
      if (d.push) due.push({ feed, d });
    });
    if (!due.length || this.stopping) return;
    await this.push(due);
  }

  private async fee(): Promise<number> {
    if (this.cfg.fee.fixed !== null) return this.cfg.fee.fixed;
    if (Date.now() - this.lastFee.at < 10_000) return this.lastFee.value;
    const recent = await this.rpcs.recentFees(this.feeds.map((f) => f.account)).catch(() => [] as number[]);
    const v = priorityFee(recent, this.cfg.fee.percentile, this.cfg.fee.min, this.cfg.fee.max);
    this.lastFee = { at: Date.now(), value: v };
    return v;
  }

  /** Build the transactions posting the latest signed update for `feeds` (unsigned). */
  async build(feeds: Feed[]): Promise<{ txs: { tx: VersionedTransaction; signers: Keypair[] }[]; fee: number; publishTimes: Record<string, number> }> {
    const hl = await this.hermes.latest(feeds.map((f) => f.id), true);
    const fee = await this.fee();
    const builder = this.sdk.newTransactionBuilder({ closeUpdateAccounts: false });
    await builder.addUpdatePriceFeed(hl.binary, PYTH_PUSH_SHARD_ID);
    // Close the encoded VAA (its rent comes back) in the same batches, added
    // here rather than by the SDK at build time so the margin below covers it
    builder.addInstructions(builder.closeInstructions);
    // The SDK's per-instruction budgets are tight, and a transaction over its
    // limit fails (ComputationalBudgetExceeded): VAA verification is budgeted
    // 85_000 CU and measured 83_600 on localnet (about 87k on mainnet, D54),
    // and a close-only transaction is budgeted 1_500 for 1_265 of close plus
    // two compute-budget instructions (150 each). So: a margin, plus 1_000
    // CU per transaction for the compute-budget instructions.
    for (const t of builder.transactionInstructions) t.computeUnits = Math.ceil(t.computeUnits * this.cfg.cuMargin) + 1_000;
    const built = await builder.buildVersionedTransactions({
      computeUnitPriceMicroLamports: fee,
      tightComputeBudget: true,
      ...(this.cfg.jitoTipLamports > 0 ? { jitoTipLamports: this.cfg.jitoTipLamports } : {}),
    });
    const publishTimes = Object.fromEntries(feeds.map((f) => [f.commodity, hl.quotes.get(f.id)?.publishTime ?? 0]));
    return { txs: built.map(({ tx, signers }) => ({ tx, signers: (signers ?? []) as Keypair[] })), fee, publishTimes };
  }

  private async push(due: { feed: Feed; d: Decision }[]): Promise<void> {
    const feeds = due.map((x) => x.feed);
    const reasons = Object.fromEntries(due.map((x) => [x.feed.commodity, x.d]));
    if (this.cfg.dryRun) {
      // Build only: no key is loaded and nothing is signed or sent
      const b = await this.build(feeds);
      log('dryRun', {
        commodities: feeds.map((f) => f.commodity),
        reasons,
        priorityFee: b.fee,
        transactions: b.txs.map(({ tx }) => ({ bytes: tx.serialize().length, instructions: tx.message.compiledInstructions.length, signers: tx.message.header.numRequiredSignatures })),
      });
      return;
    }
    try {
      const b = await this.build(feeds);
      const txs = b.txs.map(({ tx, signers }) => {
        tx.sign([this.payer, ...signers]);
        return tx;
      });
      const sent = await sendInOrder(txs, this.rpcs);
      const nowSec = Math.floor(Date.now() / 1000);
      for (const { feed, d } of due) {
        const r = this.rt.get(feed.commodity)!;
        r.lastPushAt = nowSec;
        r.consecutiveFailures = 0;
        this.m.lastPush.set(nowSec, { feed: feed.commodity });
        this.m.pushes.inc({ feed: feed.commodity, reason: d.reason });
      }
      this.m.pushesBatches.inc();
      this.m.fee.set(b.fee);
      const latencyMs = sent.reduce((a, s) => a + s.latencyMs, 0);
      this.m.latency.set(latencyMs);
      // Cost read back from the chain (does not hold up the next pass)
      Promise.all(sent.map((s) => txCost(this.rpcs, s.signature).catch(() => null))).then((costs) => {
        let cu = 0;
        let lamports = 0;
        for (const c of costs) {
          if (!c) continue;
          cu += c.cu;
          lamports += c.feeLamports;
        }
        this.m.txs.inc({}, sent.length);
        this.m.cu.inc({}, cu);
        this.m.fees.inc({}, lamports);
        this.m.bytes.inc({}, sent.reduce((a, s) => a + s.bytes, 0));
        log('pushed', {
          commodities: feeds.map((f) => f.commodity),
          reasons,
          publishTimes: b.publishTimes,
          signatures: sent.map((s) => s.signature),
          bytes: sent.map((s) => s.bytes),
          cu,
          feeLamports: lamports,
          priorityFee: b.fee,
          latencyMs,
        });
      });
    } catch (e) {
      for (const { feed } of due) {
        const r = this.rt.get(feed.commodity)!;
        r.consecutiveFailures++;
        this.m.failures.inc({ feed: feed.commodity });
        // One failure is a retry; several in a row are an incident
        if (r.consecutiveFailures === 3) log('pushFailing', { commodity: feed.commodity, consecutive: r.consecutiveFailures, message: errMsg(e) });
      }
      log('pushFailed', { commodities: feeds.map((f) => f.commodity), message: errMsg(e) });
      if (e instanceof HermesAuthError) throw e;
    }
  }
}

export async function main(argv: string[]): Promise<number> {
  let cfg: Config;
  try {
    cfg = loadConfig(argv);
  } catch (e) {
    console.error(errMsg(e));
    return 2;
  }
  const pusher = new Pusher(cfg);
  const server = serve(pusher.m.reg, () => pusher.health(), cfg.metricsHost, cfg.once ? 0 : cfg.metricsPort);
  let signals = 0;
  const onSignal = (sig: string) => {
    signals++;
    if (signals > 1) process.exit(1);
    log('signal', { signal: sig, message: 'finishing the current pass, then stopping' });
    pusher.stop();
  };
  process.on('SIGTERM', () => onSignal('SIGTERM'));
  process.on('SIGINT', () => onSignal('SIGINT'));
  try {
    const failed = await pusher.run();
    // --once is for scripts: its one pass failing is a failure
    return cfg.once && failed ? 1 : 0;
  } catch (e) {
    if (e instanceof HermesAuthError) {
      log('fatal', { message: e.message, exitCode: 3 });
      return 3;
    }
    log('fatal', { message: errMsg(e) });
    return 1;
  } finally {
    // Let the last push's cost read-back land in the log
    await new Promise((r) => setTimeout(r, cfg.once ? 1_500 : 500));
    server?.close();
  }
}

if (require.main === module) {
  main(process.argv.slice(2)).then((code) => process.exit(code));
}
