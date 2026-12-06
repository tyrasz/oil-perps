// Prometheus metrics and /health over plain HTTP (docs/pusher.md#metrics),
// no dependency. Bind to localhost or a private interface: they are not
// secret, but nothing outside needs them.
import * as http from 'http';

type Labels = Record<string, string>;
const key = (l: Labels) => Object.keys(l).sort().map((k) => `${k}="${String(l[k]).replace(/["\\\n]/g, '_')}"`).join(',');

class Metric {
  readonly values = new Map<string, number>();
  constructor(readonly name: string, readonly help: string, readonly type: 'counter' | 'gauge') {}
  set(v: number, l: Labels = {}): void {
    this.values.set(key(l), v);
  }
  inc(l: Labels = {}, by = 1): void {
    const k = key(l);
    this.values.set(k, (this.values.get(k) ?? 0) + by);
  }
  get(l: Labels = {}): number | undefined {
    return this.values.get(key(l));
  }
  render(): string {
    const lines = [`# HELP ${this.name} ${this.help}`, `# TYPE ${this.name} ${this.type}`];
    for (const [k, v] of this.values) lines.push(`${this.name}${k ? `{${k}}` : ''} ${Number.isFinite(v) ? v : v > 0 ? '+Inf' : '-Inf'}`);
    return lines.join('\n');
  }
}

export class Registry {
  private metrics: Metric[] = [];
  counter(name: string, help: string): Metric {
    const m = new Metric(name, help, 'counter');
    this.metrics.push(m);
    return m;
  }
  gauge(name: string, help: string): Metric {
    const m = new Metric(name, help, 'gauge');
    this.metrics.push(m);
    return m;
  }
  render(): string {
    return this.metrics.map((m) => m.render()).join('\n') + '\n';
  }
}

export type HealthFn = () => { ok: boolean; [k: string]: unknown };

/** Serve /metrics and /health on host:port (port 0 = none). */
export function serve(reg: Registry, health: HealthFn, host: string, port: number): http.Server | null {
  if (!port) return null;
  const server = http.createServer((req, res) => {
    if (req.url === '/metrics') {
      res.writeHead(200, { 'content-type': 'text/plain; version=0.0.4' });
      return res.end(reg.render());
    }
    if (req.url === '/health' || req.url === '/healthz') {
      const h = health();
      res.writeHead(h.ok ? 200 : 503, { 'content-type': 'application/json' });
      return res.end(JSON.stringify(h, (_k, v) => (typeof v === 'bigint' ? v.toString() : v)));
    }
    res.writeHead(404);
    res.end();
  });
  // A port already taken is a configuration error: say so and exit 2
  server.on('error', (e) => {
    console.error(`metrics: cannot listen on ${host}:${port}: ${(e as Error).message} (set METRICS_PORT, 0 = off)`);
    process.exit(2);
  });
  server.listen(port, host);
  return server;
}
