import type { Connection, PublicKey, TransactionSignature } from '@solana/web3.js';
import { errorName, explainProgramError, programErrorCode, type ErrorContext } from './errors';
import { outcomeFromEvents, type OrderOutcome, type ParsedEvent } from './orders';

/**
 * Wait for transaction confirmation with status updates
 */
export async function confirmTransaction(
  connection: Connection,
  signature: TransactionSignature,
  onStatus?: (status: string) => void
): Promise<void> {
  onStatus?.('Confirming transaction...');

  const latestBlockHash = await connection.getLatestBlockhash();

  await connection.confirmTransaction({
    signature,
    blockhash: latestBlockHash.blockhash,
    lastValidBlockHeight: latestBlockHash.lastValidBlockHeight,
  });

  onStatus?.('Transaction confirmed!');
}

/**
 * Parse Anchor/program errors to user-friendly messages. `context` says what
 * the user was doing, so pool errors can say what to do next.
 */
export function parseAnchorError(error: unknown, context: ErrorContext = {}): string {
  const code = programErrorCode(error);
  if (code !== undefined) {
    const name = errorName(code);
    return name ? explainProgramError(name, context) : `Program error: ${code}`;
  }

  if (error && typeof error === 'object') {
    const err = error as Record<string, unknown>;

    // Check for error message
    if (err.message && typeof err.message === 'string') {
      // Common wallet errors
      if (err.message.includes('User rejected')) {
        return 'Transaction was cancelled';
      }
      if (err.message.includes('insufficient funds')) {
        return 'Insufficient SOL for transaction fees';
      }
      if (err.message.includes('Blockhash not found')) {
        return 'Transaction expired. Please try again.';
      }

      return err.message;
    }

    // Check for logs array (simulation errors)
    if (err.logs && Array.isArray(err.logs)) {
      const logs = err.logs as string[];
      const errorLog = logs.find(log => log.includes('Error'));
      if (errorLog) {
        return errorLog;
      }
    }
  }

  // Fallback
  if (error instanceof Error) {
    return error.message;
  }

  return 'Transaction failed. Please try again.';
}

/**
 * Format transaction signature for display
 */
export function formatSignature(signature: string, length: number = 8): string {
  if (signature.length <= length * 2) return signature;
  return `${signature.slice(0, length)}...${signature.slice(-length)}`;
}

/**
 * Get explorer URL for a transaction
 */
export function getExplorerUrl(
  signature: string,
  network: 'testnet' | 'devnet' | 'mainnet' | 'localnet' | string = 'testnet'
): string {
  const cluster =
    network === 'mainnet'
      ? ''
      : network === 'localnet'
      ? `?cluster=custom&customUrl=${encodeURIComponent('http://127.0.0.1:8899')}`
      : `?cluster=${network}`;
  return `https://explorer.solana.com/tx/${signature}${cluster}`;
}

/** Anchor's EventParser, or anything that yields the same events from a transaction's logs. */
export interface EventSource {
  parseLogs(logs: string[]): Iterable<ParsedEvent>;
}

/** The perps-core events in a transaction's logs; none when they cannot be parsed. */
export function parseProgramEvents(logs: string[], parser: EventSource): ParsedEvent[] {
  try {
    return [...parser.parseLogs(logs)];
  } catch {
    return [];
  }
}

/**
 * How a closed order ended (docs/lp-pool.md D57): its account is closed by
 * the transaction that resolved it, execute_order, execute_lp_order,
 * cancel_expired or cancel_expired_lp, whose events say how. Reads the
 * order address's recent signatures, newest first, and returns the first
 * outcome found, with that transaction's signature; null when none says
 * (not yet indexed, or pruned).
 */
export async function fetchOrderOutcome(
  connection: Pick<Connection, 'getSignaturesForAddress' | 'getTransaction'>,
  order: PublicKey,
  parser: EventSource
): Promise<OrderOutcome | null> {
  const sigs = await connection.getSignaturesForAddress(order, { limit: 10 }, 'confirmed');
  for (const s of sigs) {
    if (s.err) continue;
    const tx = await connection.getTransaction(s.signature, { maxSupportedTransactionVersion: 0, commitment: 'confirmed' });
    const logs = tx?.meta?.logMessages;
    if (!logs) continue;
    const outcome = outcomeFromEvents(parseProgramEvents(logs, parser), order.toBase58(), errorName);
    if (outcome) return outcome.outcome === 'resolved' ? outcome : { ...outcome, signature: s.signature };
  }
  return null;
}
