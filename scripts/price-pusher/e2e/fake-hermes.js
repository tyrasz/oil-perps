// Serves a rebuilt mainnet update as Hermes would, and only with a bearer
// key. The file is read on every request, so a test can change what Hermes
// "has" while the pusher or watcher runs.
const http = require('http');
const fs = require('fs');
const file = process.argv[2];
const port = Number(process.argv[3] || 8788);
let n = 0;
http.createServer((req, res) => {
  n++;
  const ok = req.headers.authorization === 'Bearer test-key' && req.url.startsWith('/v2/updates/price/latest');
  console.log(JSON.stringify({ n, url: req.url.slice(0, 120), auth: !!req.headers.authorization, ok }));
  res.writeHead(ok ? 200 : 401, { 'content-type': ok ? 'application/json' : 'text/plain' });
  res.end(ok ? fs.readFileSync(file) : 'unauthorized');
}).listen(port, '127.0.0.1');
