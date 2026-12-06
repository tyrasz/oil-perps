// Localnet only: the perps-core protocol config and a GOLD market pinned to
// the push oracle's shard-0 XAU account, for watcher.sh (docs/lp-pool.md D55).
// Uses the repository root's @anchor-lang/core and the committed IDL.
//   node perps-setup.js <rpc> <admin keypair> <guardian keypair> <out.json>
const path = require('path');
const fs = require('fs');
const ROOT = path.join(__dirname, '../../..');
const anchor = require(path.join(ROOT, 'node_modules/@anchor-lang/core'));
const { createMint, TOKEN_PROGRAM_ID } = require(path.join(ROOT, 'node_modules/@solana/spl-token'));
const { Connection, Keypair, PublicKey, SystemProgram, SYSVAR_RENT_PUBKEY } = require(path.join(ROOT, 'node_modules/@solana/web3.js'));

const [rpc, adminFile, guardianFile, out] = process.argv.slice(2);
const load = (f) => Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(f, 'utf8'))));
const RECEIVER = new PublicKey('rec2HHDDnjLfj4kE7VyEtFA1HPGQLK33259532cRyHp');
const FEED = new PublicKey('csXV1aFF7uAfTHYWx6dDj718hnf7dUDU8v54dubib17');
const XAU = Buffer.from('765d2ba906dbc32ca17cc11f5310a89e9ee1f6420508c63861f2f8ba4ee34bb2', 'hex');

(async () => {
  const connection = new Connection(rpc, 'confirmed');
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
  const mint = await createMint(connection, admin, admin.publicKey, null, 6);
  const market = pda([Buffer.from('market'), mint.toBuffer(), Buffer.from('GOLD')]);
  const vault = pda([Buffer.from('vault'), market.toBuffer()]);
  const vaultToken = pda([Buffer.from('vault_token'), market.toBuffer()]);
  await program.methods
    .initializeMarket({
      commodity: 'GOLD', maxLeverage: 20_000, maintenanceMarginRatio: 500, initialMarginRatio: 1_000, takerFee: 5, makerFee: 2,
      liquidationFee: 100, maxOpenInterest: new anchor.BN(1_000_000_000_000), fundingInterval: new anchor.BN(3_600), pythFeedId: Array.from(XAU),
    })
    .accountsPartial({
      authority: admin.publicKey, config, market, vault, vaultTokenAccount: vaultToken, collateralMint: mint, pythPriceFeed: FEED,
      systemProgram: SystemProgram.programId, tokenProgram: TOKEN_PROGRAM_ID, rent: SYSVAR_RENT_PUBKEY,
    })
    .rpc();
  fs.writeFileSync(out, JSON.stringify({ mint: mint.toBase58(), market: market.toBase58(), config: config.toBase58() }, null, 1));
  console.log(`perps-setup: config ${config}, GOLD market ${market} on ${FEED}, guardian ${guardian.publicKey}`);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
