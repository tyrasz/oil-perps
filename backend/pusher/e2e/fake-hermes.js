// Serves a rebuilt mainnet update as Hermes would, and only with a bearer
// key. The file is read on every request, so a test can change what Hermes
// "has" while the pusher or watcher runs.
//   GET /v2/updates/price/latest  the file
//   GET /v2/updates/price/<t>     the file if every update in it was published
//                                 at or after t (the first update at or after
//                                 t, which the delayed-order executor wants
//                                 from Hermes; src/capture.ts probes the real
//                                 one), else 404
// Anything else, or another key, is 401.
//   node fake-hermes.js <update.json> [port]     (the self-test requires it for `handler`)
const http = require('http');
const fs = require('fs');

function handler(file, log = (o) => console.log(JSON.stringify(o))) {
  let n = 0;
  return (req, res) => {
    n++;
    const m = req.url.match(/^\/v2\/updates\/price\/(latest|\d+)(\?|$)/);
    let status = req.headers.authorization === 'Bearer test-key' && m ? 200 : 401;
    let body = status === 200 ? fs.readFileSync(file) : 'unauthorized';
    if (status === 200 && m[1] !== 'latest') {
      const t = Number(m[1]);
      if (!(JSON.parse(body).parsed ?? []).every((p) => p.price.publish_time >= t)) {
        status = 404;
        body = `no update published at or after ${t}`;
      }
    }
    log({ n, url: req.url.slice(0, 120), auth: !!req.headers.authorization, ok: status === 200 });
    res.writeHead(status, { 'content-type': status === 200 ? 'application/json' : 'text/plain' });
    res.end(body);
  };
}

module.exports = { handler };

if (require.main === module) {
  http.createServer(handler(process.argv[2])).listen(Number(process.argv[3] || 8788), '127.0.0.1');
}
