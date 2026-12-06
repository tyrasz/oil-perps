// Check (or with --update, write) the SHA-256 pins of the Pyth programs and
// governed accounts fetched from mainnet (fetch.sh).
//   node pins.js <cache> <pins.sha256> [--update] pro legacy
// Pinned: each program's ELF dump, and the data of the Receiver config, the
// bridge config and the guardian set. The treasury (a lamport account that
// every fee changes) is checked for owner and size only.
const fs = require('fs');
const crypto = require('crypto');
const [cache, pinsFile, ...rest] = process.argv.slice(2);
const update = rest.includes('--update');
const pairs = rest.filter((a) => !a.startsWith('--'));
const sha = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const data = (addr) => Buffer.from(JSON.parse(fs.readFileSync(`${cache}/${addr}.json`, 'utf8')).account.data[0], 'base64');

const now = {};
for (const p of pairs) {
  const ids = JSON.parse(fs.readFileSync(`${cache}/${p}.json`, 'utf8'));
  for (const k of ['receiver', 'pushOracle', 'wormhole']) now[`${p} ${k} ${ids[k]}.so`] = sha(fs.readFileSync(`${cache}/${ids[k]}.so`));
  for (const k of ['config', 'bridge', 'guardianSet']) now[`${p} ${k} ${ids[k]} data`] = sha(data(ids[k]));
  const t = JSON.parse(fs.readFileSync(`${cache}/${ids.treasury}.json`, 'utf8')).account;
  if (t.owner !== '11111111111111111111111111111111' || t.space !== 0) throw new Error(`${p} treasury ${ids.treasury}: owner ${t.owner}, ${t.space} bytes`);
}
const old = fs.existsSync(pinsFile)
  ? Object.fromEntries(fs.readFileSync(pinsFile, 'utf8').split('\n').filter((l) => l && !l.startsWith('#')).map((l) => {
      const [h, ...k] = l.split(' ');
      return [k.join(' '), h];
    }))
  : {};
if (update) {
  const merged = { ...old, ...now };
  const lines = Object.keys(merged).sort().map((k) => `${merged[k]} ${k}`);
  fs.writeFileSync(pinsFile, `# SHA-256 of Pyth's mainnet programs and accounts (fetch.sh), taken ${new Date().toISOString().slice(0, 10)}\n${lines.join('\n')}\n`);
  console.log(`pins: wrote ${Object.keys(now).length} entries to ${pinsFile}`);
} else {
  const bad = Object.entries(now).filter(([k, h]) => old[k] !== h);
  for (const [k, h] of bad) console.error(`pins: ${k}: ${h} != pinned ${old[k] ?? '(none)'}`);
  if (bad.length) {
    console.error('pins: mainnet differs from the pins: review the change, then UPDATE_PINS=1 fetch.sh');
    process.exit(1);
  }
  console.log(`pins: ${Object.keys(now).length} files match`);
}
