// Localnet only (executor.sh): commit one open order for a trader, priced
// off the market's pinned feed, and print it as JSON (order, position,
// nonce, t*, exec_deadline). Uses the repository root's @anchor-lang/core and
// the committed IDL.
//   node commit-order.js <rpc> <trader keypair> <setup.json> <long|short> <contracts> [leverage, x] [slippage, bps]
// The bound is the pinned price moved `slippage` against the trader, and
// max_collateral the margin of the order's whole size at that bound, so the
// order fills at any price within it.
const path = require('path');
const fs = require('fs');
const ROOT = path.join(__dirname, '../../..');
const anchor = require(path.join(ROOT, 'node_modules/@anchor-lang/core'));
const { Connection, Keypair, PublicKey, SystemProgram } = require(path.join(ROOT, 'node_modules/@solana/web3.js'));

const [rpc, traderFile, setupFile, sideName, contracts, levX = '5', slippageBps = '100'] = process.argv.slice(2);

(async () => {
  if (!/^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(rpc)) throw new Error(`localnet only: ${rpc}`);
  const connection = new Connection(rpc, 'confirmed');
  const trader = Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(traderFile, 'utf8'))));
  const setup = JSON.parse(fs.readFileSync(setupFile, 'utf8'));
  const idl = JSON.parse(fs.readFileSync(path.join(ROOT, 'frontend/src/idl/perps_core.json'), 'utf8'));
  const program = new anchor.Program(idl, new anchor.AnchorProvider(connection, new anchor.Wallet(trader), { commitment: 'confirmed' }));
  const pda = (seeds) => PublicKey.findProgramAddressSync(seeds, program.programId)[0];
  const market = new PublicKey(setup.market);
  const feed = new PublicKey(setup.feed);
  const userAccount = pda([Buffer.from('user'), trader.publicKey.toBuffer(), market.toBuffer()]);
  const ua = await connection.getAccountInfo(userAccount, 'confirmed');
  const nonce = ua.data.readBigUInt64LE(77) + 1n;
  // The pinned PriceUpdateV2: price (i64) at 73, exponent (i32) at 89; in 6 decimals
  const f = (await connection.getAccountInfo(feed, 'confirmed')).data;
  const price = f.readBigInt64LE(73);
  const expo = f.readInt32LE(89);
  const mark = 6 + expo >= 0 ? price * 10n ** BigInt(6 + expo) : price / 10n ** BigInt(-(6 + expo));
  const buy = sideName === 'long';
  const slip = BigInt(slippageBps);
  const acceptable = buy ? (mark * (10_000n + slip)) / 10_000n : (mark * (10_000n - slip)) / 10_000n;
  const size = BigInt(Math.round(Number(contracts) * 1e6));
  const leverage = Math.round(Number(levX) * 1_000);
  // The margin of the whole size at the bound (a short's notional bound is the margin's)
  const bound = (size * (buy ? acceptable : (mark * (10_000n + slip)) / 10_000n)) / 1_000_000n;
  const maxCollateral = (bound * 1_000n + BigInt(leverage) - 1n) / BigInt(leverage) + 1n;
  const le = Buffer.alloc(8);
  le.writeBigUInt64LE(nonce);
  const order = pda([Buffer.from('order'), trader.publicKey.toBuffer(), market.toBuffer(), le]);
  const position = pda([Buffer.from('oposition'), trader.publicKey.toBuffer(), market.toBuffer(), le]);
  const BN = anchor.BN;
  const signature = await program.methods
    .commitOrder({ nonce: new BN(nonce.toString()), side: buy ? 0 : 1, size: new BN(size.toString()), leverage, acceptablePrice: new BN(acceptable.toString()), maxCollateral: new BN(maxCollateral.toString()) })
    .accountsPartial({ owner: trader.publicKey, userAccount, market, lpPool: new PublicKey(setup.lpPool), pythPriceFeed: feed, order, position, systemProgram: SystemProgram.programId })
    .rpc();
  const o = (await connection.getAccountInfo(order, 'confirmed')).data;
  console.log(JSON.stringify({
    order: order.toBase58(), position: position.toBase58(), owner: trader.publicKey.toBase58(), nonce: nonce.toString(), side: sideName, size: size.toString(),
    acceptablePrice: acceptable.toString(), maxCollateral: maxCollateral.toString(), pinnedPrice: mark.toString(),
    committedAt: Number(o.readBigInt64LE(231)), targetTime: Number(o.readBigInt64LE(239)), execDeadline: Number(o.readBigInt64LE(247)), signature,
  }));
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
