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

export class HermesUnavailable extends Error {}

export interface HermesLatest {
  quotes: Map<string, Quote>;
  /** base64 accumulator updates, when asked for */
  binary: string[];
  endpoint: string;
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

  /** The latest update for `ids` (parsed, and the signed binary when `binary`), or the newest at or before `publishTime`. */
  async latest(ids: string[], binary: boolean, publishTime?: number): Promise<HermesLatest> {
    const failures: string[] = [];
    for (let k = 0; k < this.urls.length; k++) {
      const i = (this.current + k) % this.urls.length;
      const base = this.urls[i].replace(/\/$/, '');
      const qs = ids.map((id) => `ids[]=${norm(id)}`).join('&');
      const url = `${base}/v2/updates/price/${publishTime ?? 'latest'}?${qs}&parsed=true&encoding=base64`;
      let res: Response;
      try {
        res = await fetch(url, {
          headers: this.apiKey ? { authorization: `Bearer ${this.apiKey}` } : {},
          signal: AbortSignal.timeout(this.timeoutMs),
        });
      } catch (e) {
        failures.push(`${base}: ${(e as Error).message}`);
        continue;
      }
      if (res.status === 401 || res.status === 403) throw new HermesAuthError(res.status, base, await res.text().catch(() => ''), !!this.apiKey);
      if (!res.ok) {
        failures.push(`${base}: HTTP ${res.status} ${(await res.text().catch(() => '')).slice(0, 120)}`);
        continue;
      }
      const body = (await res.json()) as {
        binary?: { data: string[] };
        parsed?: { id: string; price: { price: string; conf: string; expo: number; publish_time: number } }[];
      };
      const quotes = new Map<string, Quote>();
      for (const p of body.parsed ?? []) {
        quotes.set(norm(p.id), { price: BigInt(p.price.price), conf: BigInt(p.price.conf), exponent: p.price.expo, publishTime: p.price.publish_time });
      }
      this.current = i;
      return { quotes, binary: binary ? body.binary?.data ?? [] : [], endpoint: base };
    }
    throw new HermesUnavailable(`every Hermes endpoint failed: ${failures.join('; ')}`);
  }
}
