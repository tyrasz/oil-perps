// Serves rebuilt mainnet updates as Hermes would (localhost tests only). Each
// file is a Hermes response with one feed's update (rebuild-update.py), or a
// JSON list of them; the files are read on every request, so a test can
// change what Hermes "has" while the pusher, watcher or executor runs.
//   GET /v2/updates/price/latest?ids[]=..  each id's newest update
//   GET /v2/updates/price/<t>?ids[]=..     each id's first update published at
//                                          or after t (what the delayed-order
//                                          executor asks Hermes for; src/capture.ts
//                                          probes the real route), else 404
// Order is (publish_time, metadata.slot), then file order. With a key (the
// default), the update routes need `Authorization: Bearer test-key` (401
// otherwise, as Hermes); --keyless serves them to anyone, standing in for
// the public relay (src/relay.ts). Any other route is 404, not 401.
//   node fake-hermes.js [--keyless] [--port N] <update.json>...
//   node fake-hermes.js <update.json> [port]      (the original form)
// The self-test requires it for `handler`.
const http = require('http');
const fs = require('fs');

const norm = (id) => String(id).replace(/^0x/, '').toLowerCase();

/** Every update in `files`, one per (response, feed), in Hermes' order. */
function updates(files) {
  const out = [];
  let n = 0;
  for (const f of files) {
    const j = JSON.parse(fs.readFileSync(f, 'utf8'));
    for (const r of Array.isArray(j) ? j : [j]) {
      const parsed = r.parsed ?? [];
      parsed.forEach((p, i) => {
        out.push({ id: norm(p.id), publish: p.price.publish_time, slot: p.metadata?.slot ?? 0, n: n++, binary: r.binary.data[Math.min(i, r.binary.data.length - 1)], parsed: p });
      });
    }
  }
  return out.sort((a, b) => a.publish - b.publish || a.slot - b.slot || a.n - b.n);
}

function handler(files, log = (o) => console.log(JSON.stringify(o)), opts = {}) {
  const list = Array.isArray(files) ? files : [files];
  let n = 0;
  return (req, res) => {
    n++;
    const url = new URL(req.url, 'http://localhost');
    const m = url.pathname.match(/^\/v2\/updates\/price\/(latest|\d+)$/);
    const reply = (status, body) => {
      log({ n, url: req.url.slice(0, 120), auth: !!req.headers.authorization, status });
      res.writeHead(status, { 'content-type': typeof body === 'string' ? 'text/plain' : 'application/json' });
      res.end(typeof body === 'string' ? body : JSON.stringify(body));
    };
    if (!m) return reply(404, 'not found');
    if (!opts.keyless && req.headers.authorization !== 'Bearer test-key') return reply(401, 'unauthorized');
    const all = updates(list);
    const ids = url.searchParams.getAll('ids[]').map(norm);
    const want = ids.length ? ids : [...new Set(all.map((u) => u.id))];
    const picked = [];
    for (const id of want) {
      const mine = all.filter((u) => u.id === id);
      const u = m[1] === 'latest' ? mine[mine.length - 1] : mine.find((x) => x.publish >= Number(m[1]));
      if (!u) return reply(404, m[1] === 'latest' ? `Price ids not found: ${id}` : `no update published at or after ${m[1]} for ${id}`);
      picked.push(u);
    }
    const enc = url.searchParams.get('encoding') ?? 'base64';
    const data = picked.map((u) => (enc === 'hex' ? Buffer.from(u.binary, 'base64').toString('hex') : u.binary));
    const body = { binary: { encoding: enc, data } };
    if (url.searchParams.get('parsed') !== 'false') body.parsed = picked.map((u) => u.parsed);
    return reply(200, body);
  };
}

module.exports = { handler, updates };

if (require.main === module) {
  const args = process.argv.slice(2);
  const keyless = args.includes('--keyless');
  const pi = args.indexOf('--port');
  let port = pi >= 0 ? Number(args[pi + 1]) : 8788;
  const files = args.filter((a, i) => !a.startsWith('--') && !(pi >= 0 && i === pi + 1));
  // The original form: <update.json> [port]
  if (pi < 0 && files.length === 2 && /^\d+$/.test(files[1])) port = Number(files.pop());
  if (!files.length) throw new Error('usage: fake-hermes.js [--keyless] [--port N] <update.json>...');
  http.createServer(handler(files, undefined, { keyless })).listen(port, '127.0.0.1');
}
