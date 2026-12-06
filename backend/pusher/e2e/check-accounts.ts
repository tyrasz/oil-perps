// Read every feed account on localnet and check it is what perps-core
// accepts: owner the Receiver, Full PriceUpdateV2, the feed's id, and (with
// --max-age S) no older than S seconds. Prints a JSON summary; exit 1 if not.
import { loadConfig } from '../src/config';
import { feedsFor, storedQuote } from '../src/feeds';
import { Rpcs } from '../src/rpc';

(async () => {
  const i = process.argv.indexOf('--max-age');
  const maxAge = i > 0 ? Number(process.argv[i + 1]) : Infinity;
  const cfg = loadConfig([]);
  const rpcs = new Rpcs(cfg.rpcUrls);
  const feeds = feedsFor(cfg.commodities, cfg.pushOracle);
  const infos = await rpcs.primary.getMultipleAccountsInfo(feeds.map((f) => f.account));
  const now = Date.now() / 1000;
  let ok = true;
  const out = feeds.map((f, k) => {
    try {
      const q = storedQuote(f, infos[k], cfg.receiver);
      if (!q) throw new Error('missing');
      const age = Math.round(now - q.publishTime);
      if (age > maxAge) throw new Error(`${age} s old`);
      return { commodity: f.commodity, account: f.account.toBase58(), price: q.price.toString(), expo: q.exponent, conf: q.conf?.toString(), ageSecs: age, lamports: infos[k]!.lamports, bytes: infos[k]!.data.length };
    } catch (e) {
      ok = false;
      return { commodity: f.commodity, error: (e as Error).message };
    }
  });
  console.log(JSON.stringify(out, null, 1));
  process.exit(ok ? 0 : 1);
})();
