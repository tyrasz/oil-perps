// Localnet only: the perps-core protocol config and a market pinned to a
// push-oracle shard-0 account, for watcher.sh (docs/lp-pool.md D55) and
// executor.sh (D57): by default GOLD on the pro push oracle's XAU account.
// Uses the repository root's @anchor-lang/core and the committed IDL.
//   node perps-setup.js <rpc> <admin keypair> <guardian keypair> <out.json>
//       [--commodity GOLD] [--feed-id <hex>] [--feed <pinned account>] [--oracle-program <receiver>]
//       [--pool <seed USDC>] [--trader <keypair> <USDC>]...
// --pool also initializes the market's LP pool with neutral params (no fees,
// no skew, no caps or quiet times, so any order fills at the oracle price)
// and seeds it from the admin; each --trader gets USDC, a UserAccount and
// that much free collateral. The seed reads the pinned price (at most 60 s
// old), so the pusher must have pushed it recently.
const path = require('path');
const fs = require('fs');
const ROOT = path.join(__dirname, '../../..');
const anchor = require(path.join(ROOT, 'node_modules/@anchor-lang/core'));
const spl = require(path.join(ROOT, 'node_modules/@solana/spl-token'));
const { Connection, Keypair, PublicKey, SystemProgram, SYSVAR_RENT_PUBKEY } = require(path.join(ROOT, 'node_modules/@solana/web3.js'));

const args = process.argv.slice(2);
const [rpc, adminFile, guardianFile, out] = args;
const opt = (name, dflt) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : dflt;
};
const traders = args.flatMap((a, i) => (a === '--trader' ? [[args[i + 1], Number(args[i + 2])]] : []));
const load = (f) => Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(f, 'utf8'))));
const COMMODITY = opt('--commodity', 'GOLD');
const RECEIVER = new PublicKey(opt('--oracle-program', 'rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp'));
const FEED = new PublicKey(opt('--feed', 'csXV1aFF7uAfTHYWx6dDj718hnf7dUDU8v54dubib17'));
const FEED_ID = Buffer.from(opt('--feed-id', '765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2').replace(/^0x/, ''), 'hex');
const SEED = opt('--pool', null);
const USDC = 1_000_000n;
const BN = anchor.BN;

/** sdk/mm-registry's neutralPoolParams(): production params with fees, skew, caps, delays and quiet times off. */
function neutralPoolParams() {
  return {
    skewScale: new BN(0), insuranceTarget: new BN('18446744073709551615'), insuranceClaimCapPerWindow: new BN(0), liqMinRemainingNotional: new BN(100_000_000),
    kNetBps: 100_000, hardNetBps: 0, perAccountCapBps: 0, weekendLpLossBps: 1_000, weekendGapBps: 0, weekendCapWindowSecs: 0,
    withdrawalDelaySecs: 0, withdrawalClaimWindowSecs: 0, lpReopenQuietSecs: 0, adlNetTargetBps: 2_500, adlExposureScoreFloorBps: 0,
    ddFreezeBps: 0, ddAdlBps: 0, ddWithdrawBlockBps: 0, redeemLossHaircutBps: 5_000, openFeeBps: 0, maxImpactBps: 100, liqPenaltyBps: 0,
    liqKeeperShareBps: 2_000, backstopThresholdBps: 10_000, minLiqSliceBps: 2_000, treasuryFeeBps: 0, lpLossCapWindowBps: 10_000, profitCloseQuietSecs: 0,
  };
}

(async () => {
  const connection = new Connection(rpc, 'confirmed');
  if (!/^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(rpc)) throw new Error(`localnet only: ${rpc}`);
  const admin = load(adminFile);
  const guardian = load(guardianFile);
  const provider = new anchor.AnchorProvider(connection, new anchor.Wallet(admin), { commitment: 'confirmed' });
  const idl = JSON.parse(fs.readFileSync(path.join(ROOT, 'frontend/src/idl/perps_core.json'), 'utf8'));
  const program = new anchor.Program(idl, provider);
  const pda = (seeds) => PublicKey.findProgramAddressSync(seeds, program.programId)[0];
  const config = pda([Buffer.from('config')]);
  const programData = PublicKey.findProgramAddressSync([program.programId.toBuffer()], new PublicKey('BPFLoaderUpgradeab1e11111111111111111111111'))[0];

  await program.methods
    .initializeConfig({ guardian: guardian.publicKey, oracleProgram: RECEIVER })
    .accountsPartial({ upgradeAuthority: admin.publicKey, config, programData, systemProgram: SystemProgram.programId })
    .rpc();
  const mint = await spl.createMint(connection, admin, admin.publicKey, null, 6);
  const market = pda([Buffer.from('market'), mint.toBuffer(), Buffer.from(COMMODITY)]);
  const vault = pda([Buffer.from('vault'), market.toBuffer()]);
  const vaultToken = pda([Buffer.from('vault_token'), market.toBuffer()]);
  const lpPool = pda([Buffer.from('lp_pool'), market.toBuffer()]);
  await program.methods
    .initializeMarket({
      commodity: COMMODITY, maxLeverage: 20_000, maintenanceMarginRatio: 500, initialMarginRatio: 1_000, takerFee: 5, makerFee: 2,
      liquidationFee: 100, maxOpenInterest: new BN(1_000_000_000_000), fundingInterval: new BN(3_600), pythFeedId: Array.from(FEED_ID),
    })
    .accountsPartial({
      authority: admin.publicKey, config, market, vault, vaultTokenAccount: vaultToken, collateralMint: mint, pythPriceFeed: FEED,
      systemProgram: SystemProgram.programId, tokenProgram: spl.TOKEN_PROGRAM_ID, rent: SYSVAR_RENT_PUBKEY,
    })
    .rpc();
  const result = { mint: mint.toBase58(), market: market.toBase58(), config: config.toBase58(), lpPool: lpPool.toBase58(), vaultToken: vaultToken.toBase58(), feed: FEED.toBase58(), commodity: COMMODITY, traders: [] };
  const fund = async (owner, usdc) => {
    const ata = await spl.getOrCreateAssociatedTokenAccount(connection, admin, mint, owner);
    await spl.mintTo(connection, admin, mint, ata.address, admin, BigInt(usdc) * USDC);
    return ata.address;
  };
  if (SEED) {
    const seed = new BN((BigInt(SEED) * USDC).toString());
    const adminToken = await fund(admin.publicKey, SEED);
    const lpPosition = pda([Buffer.from('lp_position'), lpPool.toBuffer(), admin.publicKey.toBuffer(), Buffer.from([0])]);
    await program.methods
      .initializePool(neutralPoolParams(), admin.publicKey)
      .accountsPartial({ admin: admin.publicKey, config, market, lpPool, systemProgram: SystemProgram.programId })
      .postInstructions([
        await program.methods.initLpPosition(0).accountsPartial({ owner: admin.publicKey, lpPool, lpPosition, systemProgram: SystemProgram.programId }).instruction(),
        await program.methods
          .lpDeposit(seed, seed.subn(1_000_000))
          .accountsPartial({ owner: admin.publicKey, market, lpPool, lpPosition, vaultTokenAccount: vaultToken, ownerTokenAccount: adminToken, pythPriceFeed: FEED, tokenProgram: spl.TOKEN_PROGRAM_ID })
          .instruction(),
      ])
      .rpc();
    result.seedUsdc = Number(SEED);
  }
  for (const [file, usdc] of traders) {
    const t = load(file);
    const sig = await connection.requestAirdrop(t.publicKey, 10e9);
    await connection.confirmTransaction(sig, 'confirmed');
    const token = await fund(t.publicKey, usdc);
    const userAccount = pda([Buffer.from('user'), t.publicKey.toBuffer(), market.toBuffer()]);
    const tp = new anchor.Program(idl, new anchor.AnchorProvider(connection, new anchor.Wallet(t), { commitment: 'confirmed' }));
    await tp.methods
      .initializeUser()
      .accountsPartial({ owner: t.publicKey, market, userAccount, systemProgram: SystemProgram.programId })
      .postInstructions([
        await tp.methods
          .depositCollateral(new BN((BigInt(usdc) * USDC).toString()))
          .accountsPartial({ owner: t.publicKey, userAccount, market, vault, vaultTokenAccount: vaultToken, userTokenAccount: token, tokenProgram: spl.TOKEN_PROGRAM_ID, lpPool })
          .instruction(),
      ])
      .rpc();
    result.traders.push({ owner: t.publicKey.toBase58(), userAccount: userAccount.toBase58(), usdc });
  }
  fs.writeFileSync(out, JSON.stringify(result, null, 1));
  console.log(`perps-setup: config ${config}, ${COMMODITY} market ${market} on ${FEED}, guardian ${guardian.publicKey}${SEED ? `, pool seeded with $${SEED}` : ''}${traders.length ? `, ${traders.length} trader(s)` : ''}`);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
