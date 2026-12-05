// Push an OLDER signed update into a feed account with Pyth's SDK, on
// localnet (e2e/pyth-e2e.sh): the push oracle must leave the account as it
// is. Pyth's push oracle (pyth-push-oracle update_price_feed) only posts an
// update whose publish time is after the stored one, and otherwise returns
// Ok without writing ("Pushing a stale price succeeds without changing the
// on-chain state"), so the transaction succeeds and the account is unchanged.
//   npx tsx e2e/older-update.ts <COMMODITY>   (env as the pusher's)
import { Wallet } from '@coral-xyz/anchor';
import { PythSolanaReceiver } from '@pythnetwork/pyth-solana-receiver';
import { loadConfig, loadKeypair } from '../src/config';
import { feedsFor, storedQuote } from '../src/feeds';
import { HermesPool } from '../src/hermes';
import { Rpcs, sendInOrder, txCost } from '../src/rpc';

(async () => {
  const commodity = process.argv[2] ?? 'GOLD';
  const cfg = loadConfig([commodity]);
  for (const u of cfg.rpcUrls) if (!/^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(u)) throw new Error(`localnet only: ${u}`);
  const rpcs = new Rpcs(cfg.rpcUrls);
  const payer = loadKeypair(cfg.keypairFile);
  const [feed] = feedsFor([commodity], cfg.pushOracle);
  const read = async () => storedQuote(feed, await rpcs.primary.getAccountInfo(feed.account), cfg.receiver)!;
  const before = await read();
  const hermes = new HermesPool(cfg.hermesUrls, cfg.apiKey);
  const older = await hermes.latest([feed.id], true, before.publishTime - 3);
  const oq = older.quotes.get(feed.id)!;
  if (oq.publishTime >= before.publishTime) throw new Error(`Hermes had no older update (${oq.publishTime} vs ${before.publishTime})`);
  const sdk = new PythSolanaReceiver({ connection: rpcs.primary, wallet: new Wallet(payer), receiverProgramId: cfg.receiver, pushOracleProgramId: cfg.pushOracle, wormholeProgramId: cfg.wormhole });
  const b = sdk.newTransactionBuilder({ closeUpdateAccounts: true });
  await b.addUpdatePriceFeed(older.binary, 0);
  const txs = (await b.buildVersionedTransactions({ computeUnitPriceMicroLamports: 1_000, tightComputeBudget: true })).map(({ tx, signers }) => {
    tx.sign([payer, ...(signers ?? [])]);
    return tx;
  });
  const sent = await sendInOrder(txs, rpcs);
  const cost = await txCost(rpcs, sent[0].signature);
  const after = await read();
  const unchanged = after.publishTime === before.publishTime && after.price === before.price && after.conf === before.conf;
  console.log(JSON.stringify({ commodity, stored: { publishTime: before.publishTime, price: before.price.toString() }, pushed: { publishTime: oq.publishTime, price: oq.price.toString() }, after: { publishTime: after.publishTime, price: after.price.toString() }, signatures: sent.map((s) => s.signature), cu: cost?.cu, unchanged }));
  process.exit(unchanged ? 0 : 1);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
