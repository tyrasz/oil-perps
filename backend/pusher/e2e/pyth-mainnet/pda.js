// PDAs of Pyth's Solana programs, for fetch.sh and the localnet genesis:
//   node pda.js config|treasury <receiver>
//   node pda.js bridge <wormhole>
//   node pda.js guardian-set <wormhole> <bridge account json from `solana account --output json`>
// Seeds from pyth-crosschain target_chains/solana (Receiver: "config",
// "treasury" + id 0, the SDK's default) and Wormhole's core bridge
// ("Bridge"; "GuardianSet" + the index, u32 big-endian; the bridge config's
// first field is the current index, u32 little-endian).
const path = require('path');
const fs = require('fs');
const { PublicKey } = require(path.join(__dirname, '../../node_modules/@solana/web3.js'));

const pda = (seeds, program) => PublicKey.findProgramAddressSync(seeds, new PublicKey(program))[0].toBase58();
const guardianSetIndex = (file) => {
  const a = JSON.parse(fs.readFileSync(file, 'utf8')).account;
  return Buffer.from(a.data[0], 'base64').readUInt32LE(0);
};
const guardianSet = (program, index) => {
  const i = Buffer.alloc(4);
  i.writeUInt32BE(index);
  return pda([Buffer.from('GuardianSet'), i], program);
};
module.exports = { pda, guardianSet, guardianSetIndex };

if (require.main === module) {
  const [what, program, file] = process.argv.slice(2);
  const out = {
    config: () => pda([Buffer.from('config')], program),
    treasury: () => pda([Buffer.from('treasury'), Buffer.from([0])], program),
    bridge: () => pda([Buffer.from('Bridge')], program),
    'guardian-set': () => guardianSet(program, guardianSetIndex(file)),
  }[what];
  if (!out) throw new Error(`unknown PDA ${what}`);
  console.log(out());
}
