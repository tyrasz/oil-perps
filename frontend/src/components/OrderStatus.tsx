import { useEffect, useState } from 'react';
import { explainOrderOutcome } from '../utils/errors';
import { clockTime } from '../utils/orders';
import type { TrackedOrder } from '../stores/orderStore';

const usd = (x: bigint) => `$${(Number(x) / 1e6).toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;

const WHAT: Record<TrackedOrder['kind'], string> = {
  open: 'Open',
  close: 'Close',
  lpDeposit: 'Deposit',
  lpWithdraw: 'Claim',
};

/**
 * One delayed order's state (docs/lp-pool.md D57) as a line: submitting;
 * waiting for the first price at or after its fill time; after 30 s still
 * waiting for a keeper, with the time it becomes cancellable (its deadline
 * on the cluster clock); expired, with the cancel action that returns the
 * reserve; or its outcome (filled, not filled and why, cancelled).
 */
export function OrderStatus({
  order,
  onCancel,
  onDismiss,
  cancelling,
}: {
  order: TrackedOrder;
  onCancel?: (order: TrackedOrder) => void;
  onDismiss?: (order: TrackedOrder) => void;
  cancelling?: boolean;
}) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const live = order.phase !== 'resolved' && order.phase !== 'failed';
  useEffect(() => {
    if (!live) return;
    const id = setInterval(() => setNowMs(Date.now()), 1_000);
    return () => clearInterval(id);
  }, [live]);

  const what = WHAT[order.kind];
  const label = `${what}${order.isLong === undefined ? '' : ` ${order.isLong ? 'long' : 'short'}`}`;
  let text: string;
  let cls = 'info-notice';
  switch (order.phase) {
    case 'signing':
      text = `${label}: submitting…`;
      break;
    case 'committed': {
      const left = Math.max(0, order.targetTime - Math.floor(nowMs / 1000));
      text = `${label}: waiting for fill (~${left}s), at the first price published at or after ${clockTime(order.targetTime)}.`;
      break;
    }
    case 'awaitingKeeper':
      text = `${label}: still waiting for a keeper to execute it; cancel available at ${clockTime(order.execDeadline)}.`;
      cls = 'warning-message';
      break;
    case 'expired':
      text = `${label}: expired unexecuted. Cancel it to return the reserved ${usd(order.reserved)} (no fee).`;
      cls = 'warning-message';
      break;
    case 'failed':
      text = `${label}: not submitted.`;
      cls = 'error-message';
      break;
    default: {
      const o = order.outcome!;
      text = `${label}: ${explainOrderOutcome(o)}`;
      cls = o.outcome === 'filled' || (o.outcome === 'resolved' && o.filled) ? 'success-message' : 'warning-message';
    }
  }
  return (
    <div className={`order-status ${cls}`} data-phase={order.phase}>
      <span>{text}</span>
      {order.phase === 'expired' && onCancel && (
        <button type="button" className="action-btn" onClick={() => onCancel(order)} disabled={cancelling}>
          {cancelling ? '...' : 'Cancel order'}
        </button>
      )}
      {order.phase === 'resolved' && onDismiss && (
        <button type="button" className="action-btn" onClick={() => onDismiss(order)} aria-label="Dismiss">
          ×
        </button>
      )}
    </div>
  );
}
