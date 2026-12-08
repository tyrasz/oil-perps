// The executor's posting path on Pyth's REAL Receiver, with a REAL mainnet
// update, on localnet (e2e/receiver-post.sh; docs/pusher.md#transaction-plan-and-costs).
// For each program pair loaded (pro, legacy):
//   1. tx1, the encoded VAA (create, init, write, verify) of the rebuilt XAU
//      update (e2e/hermes-xau-update.json), against mainnet's guardian set;
//   2. post_update into an ephemeral account, the closes deferred, so the
//      account can be read: owner the Receiver, Full, the feed id, publish
//      and prev as the signed message has them; it is written as a fixture
//      (programs/perps-core/tests/fixtures/receiver/);
//   3. the closes (reclaim_rent, close_encoded_vaa);
//   4. once more with a lookup table of the static keys (src/alt.ts), tx2
//      holding post_update and both closes together.
// Then the sizes of the executor's real tx2 (post_update, execute_order or
// execute_lp_order with every account, both closes), with and without the
// table, and every transaction's CU, are written to <work>/receiver-post.json.
// execute_order itself cannot run here: solana-test-validator's clock is
// wall time, so no order can have this update's publish time as its t*;
// its CU comes from the SBF program tests (docs/pusher.md).
//   npx tsx e2e/receiver-post.ts <rpc> <payer.json> <work dir> <fixtures dir> <pair>...
import * as fs from 'fs';
import * as path from 'path';
import { Wallet } from '@coral-xyz/anchor';
import { PythSolanaReceiver } from '@pythnetwork/pyth-solana-receiver';
import { AddressLookupTableProgram, Connection, Keypair, PublicKey, type AddressLookupTableAccount, type Signer, type TransactionInstruction } from '@solana/web3.js';
import { PYTH_PROGRAM_SETS, type PythProgramSet } from '../../../frontend/src/config/pythFeeds';
import { parsePriceUpdateV2 } from '../../../frontend/src/utils/oracleAccount';
import { staticKeys } from '../src/alt';
import { loadKeypair } from '../src/config';
import { EXECUTE_LP_ORDER_CU, EXECUTE_ORDER_CU, buildPostAndExecute, computeBudget, planPost, txSize, v0, type PostPlan } from '../src/executor';
import { ORDER_KIND, executeLpOrderIx, executeOrderIx, orderAddress, orderPositionAddress, userAccountAddress, type OrderRef } from '../src/perps';
import { readSigned } from '../src/qualify';
import { Rpcs, sendInOrder } from '../src/rpc';

const XAU = '765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2';

async function main() {
  const [rpc, payerFile, work, fixtures, ...pairs] = process.argv.slice(2);
  if (!/^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(rpc)) throw new Error(`localnet only: ${rpc}`);
  const rpcs = new Rpcs([rpc]);
  const conn: Connection = rpcs.primary;
  const payer = loadKeypair(payerFile);
  const b64 = JSON.parse(fs.readFileSync(path.join(__dirname, 'hermes-xau-update.json'), 'utf8')).binary.data[0] as string;
  const u = readSigned(b64, XAU)!;
  fs.mkdirSync(fixtures, { recursive: true });
  const report: Record<string, unknown> = { update: { feed: XAU, publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, price: u.price.toString(), expo: u.expo, guardianSetIndex: u.guardianSetIndex } };

  const send = async (label: string, ixs: TransactionInstruction[], signers: Signer[], alts: AddressLookupTableAccount[] = []) => {
    const { blockhash } = await conn.getLatestBlockhash('confirmed');
    const tx = v0(payer.publicKey, blockhash, ixs, alts);
    tx.sign([payer, ...signers]);
    const [s] = await sendInOrder([tx], rpcs);
    const t = await conn.getTransaction(s.signature, { commitment: 'confirmed', maxSupportedTransactionVersion: 0 });
    const out = { label, signature: s.signature, bytes: s.bytes, cu: t?.meta?.computeUnitsConsumed ?? null, feeLamports: t?.meta?.fee ?? null, instructions: ixs.length };
    console.log(JSON.stringify({ event: 'sent', ...out }));
    return out;
  };

  for (const pair of pairs as PythProgramSet[]) {
    const set = PYTH_PROGRAM_SETS[pair];
    const receiver = new PublicKey(set.receiver);
    const sdk = new PythSolanaReceiver({ connection: conn, wallet: new Wallet(payer), receiverProgramId: receiver, pushOracleProgramId: new PublicKey(set.pushOracle), wormholeProgramId: new PublicKey(set.wormhole), treasuryId: 0 });
    const r: Record<string, unknown> = {};
    // 1-3: post, read, then close
    const plan: PostPlan = await planPost(sdk, b64);
    r.tx1 = await send(`${pair} tx1 (encoded VAA)`, [...computeBudget(plan.tx1Units, 1.3, 0), ...plan.tx1], plan.tx1Signers);
    r.post = await send(`${pair} post_update`, [...computeBudget(plan.postUnits, 1.3, 0), plan.post], plan.postSigners);
    const acc = await conn.getAccountInfo(plan.updateAccount, 'confirmed');
    if (!acc) throw new Error(`${pair}: no account at ${plan.updateAccount}`);
    const p = parsePriceUpdateV2(acc.data);
    const checks = {
      owner: acc.owner.equals(receiver),
      full: acc.data[40] === 1 && p.ok,
      feedId: p.ok && Buffer.from(p.update.feedId).toString('hex') === XAU,
      publishTime: p.ok && Number(p.update.publishTime) === u.publishTime,
      prevPublishTime: p.ok && Number(p.update.prevPublishTime) === u.prevPublishTime,
      writeAuthority: p.ok && new PublicKey(p.update.writeAuthority).equals(payer.publicKey),
      length: acc.data.length === 134,
    };
    if (!Object.values(checks).every(Boolean)) throw new Error(`${pair}: posted account fails ${JSON.stringify(checks)}`);
    const name = `post_update_xau_usd_${pair}`;
    fs.writeFileSync(path.join(fixtures, `${name}.bin`), acc.data);
    r.account = {
      fixture: `${name}.bin`, address: plan.updateAccount.toBase58(), owner: acc.owner.toBase58(), lamports: acc.lamports, bytes: acc.data.length,
      writeAuthority: payer.publicKey.toBase58(), postedSlot: p.ok ? p.update.postedSlot.toString() : null, publishTime: u.publishTime, prevPublishTime: u.prevPublishTime, checks,
    };
    r.closes = await send(`${pair} reclaim_rent + close_encoded_vaa`, [...computeBudget(plan.closeUnits, 1.3, 0), ...plan.closes], []);
    if (await conn.getAccountInfo(plan.updateAccount, 'confirmed')) throw new Error(`${pair}: update account not reclaimed`);
    if (await conn.getAccountInfo(plan.encodedVaa, 'confirmed')) throw new Error(`${pair}: encoded VAA not closed`);

    // 4: a lookup table of the static keys; tx2 = post_update + both closes through it
    const slot = await conn.getSlot('confirmed');
    const [createIx, table] = AddressLookupTableProgram.createLookupTable({ authority: payer.publicKey, payer: payer.publicKey, recentSlot: slot - 1 });
    const market = Keypair.generate().publicKey;
    const keys = staticKeys([market], pair, u.guardianSetIndex);
    await send(`${pair} create lookup table`, [createIx, AddressLookupTableProgram.extendLookupTable({ lookupTable: table, authority: payer.publicKey, payer: payer.publicKey, addresses: keys })], []);
    // A table is usable from the slot after its last extension
    const extended = await conn.getSlot('confirmed');
    while ((await conn.getSlot('confirmed')) <= extended + 1) await new Promise((res) => setTimeout(res, 200));
    const alt = (await conn.getAddressLookupTable(table)).value!;
    const plan2 = await planPost(sdk, b64);
    r.altTx1 = await send(`${pair} tx1 (encoded VAA), again`, [...computeBudget(plan2.tx1Units, 1.3, 0), ...plan2.tx1], plan2.tx1Signers);
    r.altTx2 = await send(`${pair} tx2 without execute, with the table`, [...computeBudget(plan2.postUnits + plan2.closeUnits, 1.3, 0), plan2.post, ...plan2.closes], plan2.postSigners, [alt]);

    // The executor's real tx2 with every account of an execute (sizes only)
    const owner = Keypair.generate().publicKey;
    const ref = (kind: number, referrer = PublicKey.default): OrderRef => ({
      owner, market, kind, referrer, position: kind === ORDER_KIND.lpWithdraw ? Keypair.generate().publicKey : orderPositionAddress(owner, market, 1n), address: orderAddress(owner, market, 1n),
    });
    const fee = userAccountAddress(payer.publicKey, market);
    const sizes: Record<string, { tx1: number; tx2: number; tx2WithTable: number }> = {};
    const { blockhash } = await conn.getLatestBlockhash('confirmed');
    for (const [label, o] of [['open', ref(ORDER_KIND.open)], ['close with a referral', ref(ORDER_KIND.close, Keypair.generate().publicKey)], ['LP claim', ref(ORDER_KIND.lpWithdraw)]] as const) {
      const lp = o.kind === ORDER_KIND.lpWithdraw;
      const ix = (lp ? executeLpOrderIx : executeOrderIx)({ executor: payer.publicKey, order: o, priceUpdate: plan2.updateAccount, keeperFeeAccount: fee });
      const units = lp ? EXECUTE_LP_ORDER_CU : EXECUTE_ORDER_CU;
      const plain = buildPostAndExecute(plan2, ix, units, payer.publicKey, blockhash, { cuMargin: 1.3, microLamports: 50_000 });
      const withAlt = buildPostAndExecute(plan2, ix, units, payer.publicKey, blockhash, { cuMargin: 1.3, microLamports: 50_000, alts: [alt] });
      for (const b of [plain, withAlt]) {
        b.tx1.sign([payer, ...b.tx1Signers]);
        b.tx2.sign([payer, ...b.tx2Signers]);
      }
      sizes[label] = { tx1: txSize(plain.tx1), tx2: txSize(plain.tx2), tx2WithTable: txSize(withAlt.tx2) };
    }
    r.executorSizes = sizes;
    r.lookupTable = { address: table.toBase58(), keys: keys.length };
    report[pair] = r;
  }
  fs.writeFileSync(path.join(work, 'receiver-post.json'), JSON.stringify(report, null, 1));
  // The fixtures' provenance, next to them
  const meta = Object.fromEntries(pairs.map((pair) => [pair, (report[pair] as { account: unknown }).account]));
  fs.writeFileSync(path.join(fixtures, 'post_update_xau_usd.json'), JSON.stringify({
    note: 'PriceUpdateV2 accounts the real Pyth Receiver wrote with post_update (Full) from the rebuilt mainnet XAU/USD update backend/pusher/e2e/hermes-xau-update.json, on localnet (backend/pusher/e2e/receiver-post.sh). Raw account data, 134 bytes.',
    update: report.update,
    accounts: meta,
  }, null, 1) + '\n');
  console.log(JSON.stringify({ event: 'done', report: path.join(work, 'receiver-post.json') }));
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
