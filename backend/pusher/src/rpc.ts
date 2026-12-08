// Solana RPCs: reads with failover, and sending with rebroadcast and
// confirmation tracking (docs/pusher.md#sending).
//
// - Reads go to the first RPC that answers, starting from the last good one.
// - Each transaction is sent to every RPC (and any send-only endpoint, e.g.
//   a Jito block engine), rebroadcast every REBROADCAST_MS until one RPC
//   reports it confirmed, or fails on chain, or the deadline passes. The
//   transactions of one push go in order: the VAA must be posted before the
//   feed update that reads it.
// - A preflight failure on the first RPC is final (a program error will not
//   go away by resending); every other RPC skips preflight. With `isDone`,
//   one that means someone else already did the work (the executor's
//   orders, docs/pusher.md#executor) is AlreadyHandled, not a failure.
import { Connection, type PublicKey, type VersionedTransaction } from '@solana/web3.js';

/**
 * An RPC or websocket URL as it may be logged: scheme, host and port only.
 * Providers commonly put the API key in the path or the query string, so
 * neither is ever printed.
 */
export function redactUrl(url: string): string {
  try {
    const u = new URL(url);
    return `${u.protocol}//${u.host}`;
  } catch {
    return '(unparsable URL)';
  }
}

export class Rpcs {
  readonly conns: Connection[];
  readonly send: Connection[];
  private current = 0;
  /** `wsUrl`: the first RPC's websocket endpoint for subscriptions, when it is not the HTTP URL's default. */
  constructor(readonly urls: string[], sendOnly: string[] = [], commitment: 'confirmed' = 'confirmed', wsUrl?: string) {
    if (!urls.length) throw new Error('RPC_URLS is empty');
    this.conns = urls.map((u, i) => new Connection(u, i === 0 && wsUrl ? { commitment, wsEndpoint: wsUrl } : commitment));
    this.send = [...this.conns, ...sendOnly.map((u) => new Connection(u, commitment))];
  }

  /** The connection subscriptions use: the first RPC's, always (its websocket is the one configured). */
  get subscriber(): Connection {
    return this.conns[0];
  }

  get primary(): Connection {
    return this.conns[this.current];
  }

  /** `f` on the first RPC that answers. */
  async read<T>(f: (c: Connection) => Promise<T>): Promise<T> {
    const errors: string[] = [];
    for (let k = 0; k < this.conns.length; k++) {
      const i = (this.current + k) % this.conns.length;
      try {
        const v = await f(this.conns[i]);
        this.current = i;
        return v;
      } catch (e) {
        errors.push(`${redactUrl(this.urls[i])}: ${(e as Error).message}`);
      }
    }
    throw new Error(`every RPC failed: ${errors.join('; ')}`);
  }

  /** Recent prioritization fees (micro-lamports per CU) paid for writes to `accounts`. */
  async recentFees(accounts: PublicKey[]): Promise<number[]> {
    const r = await this.read((c) => c.getRecentPrioritizationFees({ lockedWritableAccounts: accounts }));
    return r.map((x) => x.prioritizationFee);
  }
}

export interface SendOptions {
  timeoutMs?: number;
  rebroadcastMs?: number;
  pollMs?: number;
  /**
   * What to wait for: `confirmed` (the default) or `processed`, which lets
   * the next transaction of a sequence follow sooner (the executor's tx2
   * after its encoded VAA). A processed transaction can still be dropped
   * with its fork; the next one then fails on the missing account.
   */
  commitment?: 'processed' | 'confirmed';
  /**
   * Whether an error (a preflight refusal, or the transaction's error on
   * chain) means the work was already done by someone else, e.g. an order
   * account another executor closed first: then AlreadyHandled is thrown,
   * not a failure.
   */
  isDone?: (err: string) => boolean;
  /**
   * Give up with DeadlinePassed, before any send or rebroadcast, once
   * `now()` reaches `at`: the cluster clock against an order's
   * exec_deadline, not wall time, which runs about a second ahead (D57 (3)).
   */
  deadline?: { at: number; now: () => number };
}

/** The transaction was refused or failed with an error `isDone` recognises. */
export class AlreadyHandled extends Error {
  constructor(readonly error: string, readonly signature?: string) {
    super(`already handled: ${error}`);
  }
}

/** The send deadline (`SendOptions.deadline`) passed before the transaction confirmed. */
export class DeadlinePassed extends Error {
  constructor(readonly at: number, readonly now: number, readonly signature?: string) {
    super(`deadline ${at} passed (cluster clock ${now})${signature ? ` with ${signature} unconfirmed` : ''}`);
  }
}

/** A transaction that landed and failed on chain. */
export class TxFailed extends Error {
  constructor(readonly signature: string, readonly err: unknown) {
    super(`transaction ${signature} failed: ${JSON.stringify(err)}`);
  }
}

/** An error's text and, for a preflight refusal, its program logs, for matching program errors. */
export function errorText(e: unknown): string {
  if (e instanceof TxFailed) return e.message;
  const logs = (e as { logs?: string[] })?.logs;
  return `${e instanceof Error ? e.message : String(e)}${logs?.length ? `\n${logs.join('\n')}` : ''}`;
}

/**
 * The custom program error codes in an error's text: a preflight refusal's
 * "custom program error: 0x…", an on-chain error's {"Custom":N}, or
 * Anchor's "Error Number: N." log line.
 */
export function programErrors(text: string): number[] {
  const out = new Set<number>();
  for (const m of text.matchAll(/custom program error: 0x([0-9a-fA-F]+)/g)) out.add(parseInt(m[1], 16));
  for (const m of text.matchAll(/"Custom":\s*(\d+)/g)) out.add(Number(m[1]));
  for (const m of text.matchAll(/Error Number: (\d+)\./g)) out.add(Number(m[1]));
  return [...out];
}

export interface Sent {
  signature: string;
  slot: number;
  /** milliseconds from first send to confirmation */
  latencyMs: number;
  bytes: number;
}

export async function sendInOrder(txs: VersionedTransaction[], rpcs: Rpcs, o: SendOptions = {}): Promise<Sent[]> {
  const timeoutMs = o.timeoutMs ?? 60_000;
  const rebroadcastMs = o.rebroadcastMs ?? 2_000;
  const pollMs = o.pollMs ?? 400;
  const levels = o.commitment === 'processed' ? ['processed', 'confirmed', 'finalized'] : ['confirmed', 'finalized'];
  const out: Sent[] = [];
  for (const tx of txs) {
    const raw = tx.serialize();
    const t0 = Date.now();
    const deadline = t0 + timeoutMs;
    let sig: string | undefined;
    let lastSend = 0;
    let done: Sent | undefined;
    while (!done && Date.now() < deadline) {
      if (Date.now() - lastSend >= rebroadcastMs) {
        if (o.deadline) {
          const now = o.deadline.now();
          if (now >= o.deadline.at) throw new DeadlinePassed(o.deadline.at, now, sig);
        }
        lastSend = Date.now();
        const sent = await Promise.allSettled(
          rpcs.send.map((c, i) => c.sendRawTransaction(raw, { skipPreflight: i > 0 || sig !== undefined, maxRetries: 0 }))
        );
        for (const r of sent) if (r.status === 'fulfilled') sig = r.value;
        // A preflight failure on the first RPC is final
        if (!sig && sent[0].status === 'rejected') {
          const text = errorText(sent[0].reason);
          if (o.isDone?.(text)) throw new AlreadyHandled(text);
          throw sent[0].reason;
        }
      }
      if (!sig) {
        await new Promise((r) => setTimeout(r, pollMs));
        continue;
      }
      await new Promise((r) => setTimeout(r, pollMs));
      const st = await rpcs.read((c) => c.getSignatureStatuses([sig!])).then((r) => r.value[0]).catch(() => null);
      if (st?.err) {
        const failed = new TxFailed(sig, st.err);
        if (o.isDone?.(failed.message)) throw new AlreadyHandled(failed.message, sig);
        throw failed;
      }
      if (st?.confirmationStatus && levels.includes(st.confirmationStatus)) {
        done = { signature: sig, slot: st.slot, latencyMs: Date.now() - t0, bytes: raw.length };
      }
    }
    if (!done) throw new Error(`transaction ${sig ?? '(unsent)'} not confirmed in ${timeoutMs} ms`);
    out.push(done);
  }
  return out;
}

/** Compute units and fee of a confirmed transaction (null if the RPC has no record yet). */
export async function txCost(rpcs: Rpcs, signature: string): Promise<{ cu: number; feeLamports: number } | null> {
  const t = await rpcs.read((c) => c.getTransaction(signature, { commitment: 'confirmed', maxSupportedTransactionVersion: 0 }));
  if (!t?.meta) return null;
  return { cu: t.meta.computeUnitsConsumed ?? 0, feeLamports: t.meta.fee };
}
