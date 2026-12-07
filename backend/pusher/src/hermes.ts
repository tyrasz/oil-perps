// Hermes over HTTP, with several endpoints and the Pyth API key
// (docs/pusher.md#hermes). Hermes requires a key for /v2/updates since
// 2026-08-26 (docs/lp-pool.md D53), sent as `Authorization: Bearer <key>`.
//
// - A 401 or 403 is fatal (HermesAuthError): a missing, wrong or revoked key
//   does not fix itself, and retrying would only hide it. The pusher exits
//   with code 3 and a message saying so.
// - Anything else (network error, timeout, 429, 5xx) fails over to the next
//   endpoint; the caller backs off once every endpoint has failed.
// - The endpoint that answered last is tried first next time.
import type { Quote } from './policy';

export class HermesAuthError extends Error {
  constructor(readonly status: number, readonly url: string, body: string, sentKey = true) {
    super(
      `Hermes ${url} ${sentKey ? 'refused the API key' : 'requires an API key and none was sent'} (HTTP ${status}${body ? `: ${body.slice(0, 200)}` : ''}). ` +
        'Set PYTH_API_KEY to a valid Pyth API key (Hermes requires one since 2026-08-26; docs/pusher.md#going-live)'
    );
  }
}

export class HermesUnavailable extends Error {
  /** `status`: the HTTP status of the last endpoint tried, null if it did not answer */
  constructor(message: string, readonly status: number | null = null) {
    super(message);
  }
}

export interface HermesLatest {
  quotes: Map<string, Quote>;
  /** base64 accumulator updates, when asked for */
  binary: string[];
  endpoint: string;
}

/** One feed of a response's `parsed` list. Unsigned: the signed message in `binary` is what counts. */
export interface HermesParsedFeed {
  id: string;
  price: { price: string; conf: string; expo: number; publish_time: number };
  metadata?: { slot?: number | null; proof_available_time?: number | null; prev_publish_time?: number | null };
}

/** A /v2/updates/price response as Hermes sent it. */
export interface HermesUpdates {
  endpoint: string;
  /** the response's Date header (Hermes' clock, whole seconds), null if absent */
  date: string | null;
  /** base64 accumulator updates */
  binary: string[];
  parsed: HermesParsedFeed[];
}

interface HermesBody {
  binary?: { data: string[] };
  parsed?: HermesParsedFeed[];
}

const norm = (id: string) => id.replace(/^0x/, '').toLowerCase();

export class HermesPool {
  private current = 0;
  constructor(readonly urls: string[], private apiKey: string, private timeoutMs = 5_000) {
    if (!urls.length) throw new Error('no Hermes endpoint');
  }

  get endpoint(): string {
    return this.urls[this.current];
  }

  /** The latest update for `ids` (parsed, and the signed binary when `binary`), or the one Hermes serves for `publishTime`. */
  async latest(ids: string[], binary: boolean, publishTime?: number): Promise<HermesLatest> {
    const r = await this.updates(ids, publishTime ?? 'latest');
    const quotes = new Map<string, Quote>();
    for (const p of r.parsed) {
      quotes.set(norm(p.id), { price: BigInt(p.price.price), conf: BigInt(p.price.conf), exponent: p.price.expo, publishTime: p.price.publish_time });
    }
    return { quotes, binary: binary ? r.binary : [], endpoint: r.endpoint };
  }

  private headers(): Record<string, string> {
    return this.apiKey ? { authorization: `Bearer ${this.apiKey}` } : {};
  }

  /** GET /v2/updates/price/{latest | at} for `ids` (base64, parsed), the response as sent, from the first endpoint that answers. */
  async updates(ids: string[], at: number | 'latest'): Promise<HermesUpdates> {
    const failures: string[] = [];
    let status: number | null = null;
    for (let k = 0; k < this.urls.length; k++) {
      const i = (this.current + k) % this.urls.length;
      const base = this.urls[i].replace(/\/$/, '');
      const qs = ids.map((id) => `ids[]=${norm(id)}`).join('&');
      const url = `${base}/v2/updates/price/${at}?${qs}&parsed=true&encoding=base64`;
      let res: Response;
      try {
        res = await fetch(url, { headers: this.headers(), signal: AbortSignal.timeout(this.timeoutMs) });
      } catch (e) {
        failures.push(`${base}: ${(e as Error).message}`);
        status = null;
        continue;
      }
      if (res.status === 401 || res.status === 403) throw new HermesAuthError(res.status, base, await res.text().catch(() => ''), !!this.apiKey);
      if (!res.ok) {
        failures.push(`${base}: HTTP ${res.status} ${(await res.text().catch(() => '')).slice(0, 120)}`);
        status = res.status;
        continue;
      }
      const body = (await res.json()) as HermesBody;
      this.current = i;
      return { endpoint: base, date: res.headers.get('date'), binary: body.binary?.data ?? [], parsed: body.parsed ?? [] };
    }
    throw new HermesUnavailable(`every Hermes endpoint failed: ${failures.join('; ')}`, status);
  }

  /**
   * Hermes' server-sent event stream (/v2/updates/price/stream) for `ids`
   * from the current endpoint: one HermesUpdates per event, with the Date
   * header of the response that opened the stream. No failover: it ends
   * when Hermes closes the stream (Hermes does after 24 h) or `signal`
   * aborts, and the caller reconnects. A 401 or 403 is HermesAuthError.
   */
  async *stream(ids: string[], o: { allowUnordered?: boolean; benchmarksOnly?: boolean; signal?: AbortSignal } = {}): AsyncGenerator<HermesUpdates> {
    const base = this.endpoint.replace(/\/$/, '');
    const qs = ids.map((id) => `ids[]=${norm(id)}`).join('&');
    const url = `${base}/v2/updates/price/stream?${qs}&parsed=true&encoding=base64&allow_unordered=${!!o.allowUnordered}&benchmarks_only=${!!o.benchmarksOnly}`;
    const res = await fetch(url, { headers: { ...this.headers(), accept: 'text/event-stream' }, signal: o.signal });
    if (res.status === 401 || res.status === 403) throw new HermesAuthError(res.status, base, await res.text().catch(() => ''), !!this.apiKey);
    if (!res.ok || !res.body) throw new HermesUnavailable(`${base}: stream HTTP ${res.status} ${(await res.text().catch(() => '')).slice(0, 120)}`, res.status);
    const date = res.headers.get('date');
    const reader = res.body.getReader();
    const text = new TextDecoder();
    let buf = '';
    let data: string[] = [];
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) return;
        buf += text.decode(value, { stream: true });
        let nl: number;
        while ((nl = buf.indexOf('\n')) >= 0) {
          const line = buf.slice(0, nl).replace(/\r$/, '');
          buf = buf.slice(nl + 1);
          if (line === '') {
            // A blank line ends an event; comment-only events (keep-alives) carry no data
            if (data.length) {
              const body = JSON.parse(data.join('\n')) as HermesBody;
              data = [];
              yield { endpoint: base, date, binary: body.binary?.data ?? [], parsed: body.parsed ?? [] };
            }
          } else if (line.startsWith('data:')) {
            data.push(line.slice(5).replace(/^ /, ''));
          }
        }
      }
    } finally {
      reader.cancel().catch(() => {});
    }
  }
}
