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
//   go away by resending); every other RPC skips preflight.
import { Connection, type PublicKey, type VersionedTransaction } from '@solana/web3.js';

export class Rpcs {
  readonly conns: Connection[];
  readonly send: Connection[];
  private current = 0;
  constructor(readonly urls: string[], sendOnly: string[] = [], commitment: 'confirmed' = 'confirmed') {
    if (!urls.length) throw new Error('RPC_URLS is empty');
    this.conns = urls.map((u) => new Connection(u, commitment));
    this.send = [...this.conns, ...sendOnly.map((u) => new Connection(u, commitment))];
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
        errors.push(`${this.urls[i]}: ${(e as Error).message}`);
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
        lastSend = Date.now();
        const sent = await Promise.allSettled(
          rpcs.send.map((c, i) => c.sendRawTransaction(raw, { skipPreflight: i > 0 || sig !== undefined, maxRetries: 0 }))
        );
        for (const r of sent) if (r.status === 'fulfilled') sig = r.value;
        // A preflight failure on the first RPC is final
        if (!sig && sent[0].status === 'rejected') throw sent[0].reason;
      }
      if (!sig) {
        await new Promise((r) => setTimeout(r, pollMs));
        continue;
      }
      await new Promise((r) => setTimeout(r, pollMs));
      const st = await rpcs.read((c) => c.getSignatureStatuses([sig!])).then((r) => r.value[0]).catch(() => null);
      if (st?.err) throw new Error(`transaction ${sig} failed: ${JSON.stringify(st.err)}`);
      if (st && (st.confirmationStatus === 'confirmed' || st.confirmationStatus === 'finalized')) {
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
