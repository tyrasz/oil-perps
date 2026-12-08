// Address lookup tables for the executor's transactions (docs/pusher.md#transaction-plan-and-costs).
// tx2 (post_update + execute + both closes) fits 1,232 bytes without one
// (measured), so a table is headroom, not a requirement: it takes the
// static accounts every order of a market shares, each 32-byte key becoming
// a 1-byte index. Per-order accounts (owner, user account, position, order,
// the ephemeral update and the encoded VAA) cannot be shared.
//
//   EXECUTOR_KEYPAIR=~/executor.json RPC_URLS=... npm run alt -- create <market>... [--pair pro|legacy]
//   npm run alt -- show <table>
//
// `create` signs with EXECUTOR_KEYPAIR and sends two transactions (create,
// extend); point LOOKUP_TABLES at the printed address. A table is usable
// one slot after its last extension.
import { AddressLookupTableProgram, ComputeBudgetProgram, PublicKey, SystemProgram, TransactionMessage, VersionedTransaction } from '@solana/web3.js';
import { PYTH_PROGRAM_SETS, type PythProgramSet } from '../../../frontend/src/config/pythFeeds';
import { list, loadKeypair } from './config';
import { errMsg, log } from './log';
import { PERPS_CORE_PROGRAM_ID, configAddress, lpPoolAddress } from './perps';
import { Rpcs, sendInOrder } from './rpc';

/** A Pyth Receiver's config and treasury PDAs (treasury id 0, the executor's fixed one). */
export function receiverPdas(receiver: PublicKey): { config: PublicKey; treasury: PublicKey } {
  return {
    config: PublicKey.findProgramAddressSync([Buffer.from('config')], receiver)[0],
    treasury: PublicKey.findProgramAddressSync([Buffer.from('treasury'), Buffer.from([0])], receiver)[0],
  };
}

/** A Wormhole receiver's guardian set PDA ("GuardianSet" + the index, u32 big-endian). */
export function guardianSetAddress(wormhole: PublicKey, index: number): PublicKey {
  const i = Buffer.alloc(4);
  i.writeUInt32BE(index);
  return PublicKey.findProgramAddressSync([Buffer.from('GuardianSet'), i], wormhole)[0];
}

/**
 * The accounts every executor transaction of `markets` shares: the
 * programs, the Receiver's config and treasury 0, the guardian set, and per
 * market the market and its pool.
 */
export function staticKeys(markets: PublicKey[], pair: PythProgramSet, guardianSetIndex: number, program = PERPS_CORE_PROGRAM_ID): PublicKey[] {
  const p = PYTH_PROGRAM_SETS[pair];
  const receiver = new PublicKey(p.receiver);
  const wormhole = new PublicKey(p.wormhole);
  const { config, treasury } = receiverPdas(receiver);
  const keys = [
    ComputeBudgetProgram.programId,
    SystemProgram.programId,
    program,
    configAddress(program),
    receiver,
    config,
    treasury,
    wormhole,
    guardianSetAddress(wormhole, guardianSetIndex),
    ...markets.flatMap((m) => [m, lpPoolAddress(m, program)]),
  ];
  const seen = new Set<string>();
  return keys.filter((k) => !seen.has(k.toBase58()) && seen.add(k.toBase58()));
}

async function main(argv: string[], env: NodeJS.ProcessEnv): Promise<number> {
  const [cmd, ...rest] = argv;
  const rpcs = new Rpcs(list(env.RPC_URLS, ['http://127.0.0.1:8899']));
  if (cmd === 'show') {
    const t = await rpcs.primary.getAddressLookupTable(new PublicKey(rest[0]));
    if (!t.value) throw new Error(`${rest[0]}: no lookup table`);
    console.log(JSON.stringify({ table: rest[0], addresses: t.value.state.addresses.map((a) => a.toBase58()) }, null, 1));
    return 0;
  }
  if (cmd !== 'create') throw new Error('usage: alt.ts create <market>... [--pair pro|legacy] [--guardian-set N] | show <table>');
  const pi = rest.indexOf('--pair');
  const pair = (pi >= 0 ? rest[pi + 1] : env.PYTH_PROGRAMS ?? 'pro') as PythProgramSet;
  if (!(pair in PYTH_PROGRAM_SETS)) throw new Error(`--pair ${pair}: pro or legacy`);
  const gi = rest.indexOf('--guardian-set');
  const index = gi >= 0 ? Number(rest[gi + 1]) : 1;
  const markets = rest.filter((a, i) => !a.startsWith('--') && rest[i - 1] !== '--pair' && rest[i - 1] !== '--guardian-set').map((m) => new PublicKey(m));
  if (!env.EXECUTOR_KEYPAIR) throw new Error('Set EXECUTOR_KEYPAIR: it pays for and owns the table');
  const payer = loadKeypair(env.EXECUTOR_KEYPAIR);
  const program = env.PERPS_PROGRAM_ID ? new PublicKey(env.PERPS_PROGRAM_ID) : PERPS_CORE_PROGRAM_ID;
  const keys = staticKeys(markets, pair, index, program);
  const slot = await rpcs.primary.getSlot('finalized');
  const [createIx, table] = AddressLookupTableProgram.createLookupTable({ authority: payer.publicKey, payer: payer.publicKey, recentSlot: slot });
  const extendIx = AddressLookupTableProgram.extendLookupTable({ lookupTable: table, authority: payer.publicKey, payer: payer.publicKey, addresses: keys });
  for (const ixs of [[createIx], [extendIx]]) {
    const { blockhash } = await rpcs.primary.getLatestBlockhash('confirmed');
    const tx = new VersionedTransaction(new TransactionMessage({ payerKey: payer.publicKey, recentBlockhash: blockhash, instructions: ixs }).compileToV0Message());
    tx.sign([payer]);
    await sendInOrder([tx], rpcs);
  }
  log('lookupTableCreated', { table: table.toBase58(), addresses: keys.length, pair, markets: markets.map((m) => m.toBase58()) });
  return 0;
}

if (require.main === module) {
  main(process.argv.slice(2), process.env)
    .then((c) => process.exit(c))
    .catch((e) => {
      console.error(errMsg(e));
      process.exit(1);
    });
}
