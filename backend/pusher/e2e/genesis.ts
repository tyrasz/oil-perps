// Localnet genesis for Pyth's real Solana programs (TEST ONLY): from the
// mainnet cache (e2e/pyth-mainnet/fetch.sh) write the solana-test-validator
// arguments that load the Receiver, the push oracle and the Wormhole
// receiver of one program pair, with their accounts, the guardian set
// replaced by a LOCAL one whose keys this script holds.
//
//   npx tsx e2e/genesis.ts <pro|legacy> <out dir> [--keep-guardians]
//
// --keep-guardians loads mainnet's guardian set unchanged (no local keys),
// so REAL signed updates verify (e2e/receiver-post.sh, e2e/executor.sh
// with live Hermes) and locally signed ones do not.
//
// Writes into <out dir> (keep it under target/, gitignored):
//   guardians.json   the local guardian secrets (generated once, random)
//   accounts/*.json  the accounts in `solana account --output json` form
//   validator.args   one argument per line for solana-test-validator
//
// The guardian set keeps mainnet's account layout and index (an Anchor
// account: 8-byte discriminator, u32 index, u32 count + 20-byte keys,
// u32 creation time, u32 expiration time; index 1 with 5 keys on mainnet,
// 2026-12-05) and its key count, so VAAs keep mainnet's shape: 3 signatures
// (the Receiver config's minimum_signatures) from a 5-key set. The Receiver
// config, the bridge config and the treasury are loaded unchanged: the
// config's one data source is Pythnet's emitter (chain 26,
// "PythnetPythnet…"), which the mock Hermes claims.
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as path from 'path';
import { guardianAddress } from '../src/mock/accumulator';

const ROOT = path.join(__dirname, '../../..');

export interface LocalGuardians {
  guardianSetIndex: number;
  /** hex secrets, by guardian index */
  secrets: string[];
  /** how many sign each VAA (mainnet's VAAs carry 3) */
  quorum: number;
}

function readAccount(cache: string, addr: string) {
  return JSON.parse(fs.readFileSync(path.join(cache, `${addr}.json`), 'utf8'));
}

export function genesis(pair: string, out: string, cache = process.env.PYTH_CACHE ?? path.join(ROOT, 'target/pyth-mainnet'), keepGuardians = false): LocalGuardians | null {
  const idsFile = path.join(cache, `${pair}.json`);
  if (!fs.existsSync(idsFile)) throw new Error(`${idsFile} missing: run backend/pusher/e2e/pyth-mainnet/fetch.sh ${pair}`);
  const ids = JSON.parse(fs.readFileSync(idsFile, 'utf8'));
  fs.mkdirSync(path.join(out, 'accounts'), { recursive: true });

  const gsAcc = readAccount(cache, ids.guardianSet);
  const gs = Buffer.from(gsAcc.account.data[0], 'base64');
  const index = gs.readUInt32LE(8);
  const count = gs.readUInt32LE(12);
  const times = gs.subarray(16 + 20 * count, 24 + 20 * count);
  if (gs.length !== 24 + 20 * count) throw new Error(`guardian set ${ids.guardianSet}: unexpected length ${gs.length}`);

  const args: string[] = [];
  for (const k of ['receiver', 'pushOracle', 'wormhole']) {
    args.push('--bpf-program', ids[k], path.join(cache, `${ids[k]}.so`));
  }
  const write = (addr: string, acc: { account: { rentEpoch?: number } }) => {
    // rentEpoch is u64::MAX on mainnet, which a JS number cannot carry
    acc.account.rentEpoch = 0;
    const f = path.join(out, 'accounts', `${addr}.json`);
    fs.writeFileSync(f, JSON.stringify(acc));
    args.push('--account', addr, f);
  };
  const finish = () => {
    for (const k of ['config', 'bridge', 'treasury']) write(ids[k], readAccount(cache, ids[k]));
    fs.writeFileSync(path.join(out, 'validator.args'), args.join('\n') + '\n');
    fs.writeFileSync(path.join(out, 'programs.json'), JSON.stringify({ pair, ...ids }, null, 1));
  };
  if (keepGuardians) {
    write(ids.guardianSet, gsAcc);
    finish();
    return null;
  }

  const keysFile = path.join(out, 'guardians.json');
  let g: LocalGuardians;
  if (fs.existsSync(keysFile)) {
    g = JSON.parse(fs.readFileSync(keysFile, 'utf8'));
  } else {
    g = {
      guardianSetIndex: index,
      secrets: Array.from({ length: count }, () => crypto.randomBytes(32).toString('hex')),
      quorum: Math.min(count, 3),
    };
    fs.writeFileSync(keysFile, JSON.stringify(g, null, 1), { mode: 0o600 });
  }
  if (g.guardianSetIndex !== index || g.secrets.length !== count) throw new Error(`${keysFile} does not match the guardian set; delete it`);
  const keys = g.secrets.map((s) => guardianAddress(Buffer.from(s, 'hex')));
  const head = Buffer.from(gs.subarray(0, 16));
  const local = Buffer.concat([head, ...keys, times]);
  gsAcc.account.data = [local.toString('base64'), 'base64'];
  write(ids.guardianSet, gsAcc);
  finish();
  return g;
}

if (require.main === module) {
  const [pair, out] = process.argv.slice(2).filter((a) => !a.startsWith('--'));
  if (!pair || !out) throw new Error('usage: genesis.ts <pro|legacy> <out dir> [--keep-guardians]');
  const g = genesis(pair, out, undefined, process.argv.includes('--keep-guardians'));
  console.log(g ? `genesis: ${pair}, guardian set ${g.guardianSetIndex} replaced by ${g.secrets.length} local keys (quorum ${g.quorum}) in ${out}` : `genesis: ${pair}, mainnet's guardian set kept, in ${out}`);
}
