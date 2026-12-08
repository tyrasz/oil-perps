import { useEffect, useRef, useCallback } from 'react';
import { useTriggerOrderStore } from '../stores/triggerOrderStore';
import { useMarketStore } from '../stores/marketStore';
import { liveCloseFor, useOrderStore, type TrackedOrder } from '../stores/orderStore';
import { useTrading } from './useTrading';
import { triggerRetryAt } from '../utils/errors';
import { usePositions } from './usePositions';
import type { TriggerOrder, Position } from '../types';

const CHECK_INTERVAL_MS = 1000; // Check every second

/** Whether a close order's outcome is a fill. */
const filled = (o: TrackedOrder) => o.outcome?.outcome === 'filled' || (o.outcome?.outcome === 'resolved' && o.outcome.filled === true);

/**
 * TP/SL: when the price crosses a trigger, commit a close order
 * (docs/lp-pool.md D57) bounded at the trigger's price plus max impact and
 * a margin, never with no bound. The trigger is 'pending' while that order
 * waits, 'triggered' only once it fills; a close that is not filled (or
 * expires) puts it back to 'active' after a backoff, since each price-bound
 * miss costs the keeper fee. Positions with a close already pending are
 * skipped, so a trigger never commits a second close (ClosePending).
 */
export function useTriggerOrderMonitor() {
  const { getActiveTriggerOrders, updateTriggerOrderStatus, getActiveAlerts, markAlertTriggered, triggerOrders } = useTriggerOrderStore();
  const { markets } = useMarketStore();
  const { commitClose } = useTrading();
  const { positions } = usePositions();
  const orders = useOrderStore((s) => s.orders);
  const processingRef = useRef<Set<string>>(new Set());
  // Order id -> earliest time (ms) to try it again after a failed or unfilled close
  const retryAtRef = useRef<Map<string, number>>(new Map());
  // Close orders whose outcome has been applied to their trigger
  const handledRef = useRef<Set<string>>(new Set());

  // Check if a trigger order should be executed
  const checkTriggerOrder = useCallback(
    (order: TriggerOrder, position: Position | undefined, currentPrice: number): boolean => {
      if (!position || order.status !== 'active') return false;

      const { type, triggerPrice } = order;
      const { side } = position;

      if (type === 'take_profit') {
        // TP triggers when price moves in profitable direction
        if (side === 'long' && currentPrice >= triggerPrice) return true;
        if (side === 'short' && currentPrice <= triggerPrice) return true;
      } else if (type === 'stop_loss') {
        // SL triggers when price moves in losing direction
        if (side === 'long' && currentPrice <= triggerPrice) return true;
        if (side === 'short' && currentPrice >= triggerPrice) return true;
      }

      return false;
    },
    []
  );

  const notify = useCallback((order: TriggerOrder, position: { side: string } | undefined) => {
    if ('Notification' in window && Notification.permission === 'granted') {
      new Notification(`${order.type === 'take_profit' ? 'Take Profit' : 'Stop Loss'} Filled`, {
        body: `${(position?.side ?? '').toUpperCase()} position closed`,
        icon: order.type === 'take_profit' ? '🎯' : '🛑',
      });
    }
  }, []);

  // Commit the close for a trigger
  const executeTriggerOrder = useCallback(
    async (order: TriggerOrder, position: Position, currentPrice: number) => {
      if (processingRef.current.has(order.id)) return;
      processingRef.current.add(order.id);
      try {
        // Full close for now (partial closes can be added later)
        const r = await commitClose(position.address, { markPrice: currentPrice, trigger: true, triggerId: order.id });
        retryAtRef.current.delete(order.id);
        if (r.settled) {
          updateTriggerOrderStatus(order.id, 'triggered');
          notify(order, position);
        } else {
          // Waits for the order's outcome
          updateTriggerOrderStatus(order.id, 'pending');
        }
      } catch (error) {
        console.error(`Failed to commit ${order.type}:`, error);
        // Stays active and retries later: a take-profit refused in the
        // profit-close quiet time after a session open waits it out
        retryAtRef.current.set(order.id, triggerRetryAt(error, Date.now()));
      } finally {
        processingRef.current.delete(order.id);
      }
    },
    [commitClose, updateTriggerOrderStatus, notify]
  );

  // Apply the outcomes of the closes the triggers committed
  useEffect(() => {
    for (const o of Object.values(orders)) {
      if (!o.triggerId || o.phase !== 'resolved' || handledRef.current.has(o.address)) continue;
      handledRef.current.add(o.address);
      const trigger = triggerOrders.find((t) => t.id === o.triggerId);
      if (!trigger || trigger.status !== 'pending') continue;
      if (filled(o)) {
        updateTriggerOrderStatus(trigger.id, 'triggered');
        notify(trigger, { side: o.isLong ? 'long' : 'short' });
      } else {
        retryAtRef.current.set(trigger.id, triggerRetryAt(o.outcome, Date.now()));
        updateTriggerOrderStatus(trigger.id, 'active');
      }
    }
  }, [orders, triggerOrders, updateTriggerOrderStatus, notify]);

  // Monitor trigger orders
  useEffect(() => {
    const interval = setInterval(() => {
      // A pending trigger whose order this app no longer tracks (a reload):
      // waits while its position is close-pending, else is active again
      for (const t of triggerOrders) {
        if (t.status !== 'pending' || Object.values(orders).some((o) => o.triggerId === t.id)) continue;
        const position = positions.find((p) => p.address === t.positionAddress);
        if (!position) updateTriggerOrderStatus(t.id, 'cancelled');
        else if (!position.closePending && !liveCloseFor(orders, position.address)) updateTriggerOrderStatus(t.id, 'active');
      }

      const activeOrders = getActiveTriggerOrders();

      for (const order of activeOrders) {
        const position = positions.find((p) => p.address === order.positionAddress);
        if (!position) {
          // Position no longer exists, cancel the trigger order
          updateTriggerOrderStatus(order.id, 'cancelled');
          continue;
        }

        // Settled markets close at the settlement price, closed markets
        // refuse closes, and a pending close must resolve first, so the feed
        // price can't trigger anything there.
        if (position.settled || position.closeBlockedReason || position.closePending || liveCloseFor(orders, position.address)) continue;

        const marketPrice = markets[position.commodity]?.price;
        if (!marketPrice) continue;

        if ((retryAtRef.current.get(order.id) ?? 0) > Date.now()) continue;

        if (checkTriggerOrder(order, position, marketPrice)) {
          executeTriggerOrder(order, position, marketPrice);
        }
      }
    }, CHECK_INTERVAL_MS);

    return () => clearInterval(interval);
  }, [getActiveTriggerOrders, triggerOrders, orders, positions, markets, checkTriggerOrder, executeTriggerOrder, updateTriggerOrderStatus]);

  // Monitor price alerts
  useEffect(() => {
    const interval = setInterval(() => {
      const activeAlerts = getActiveAlerts();

      for (const alert of activeAlerts) {
        const marketPrice = markets[alert.commodity]?.price;
        if (!marketPrice) continue;

        const triggered =
          (alert.condition === 'above' && marketPrice >= alert.targetPrice) ||
          (alert.condition === 'below' && marketPrice <= alert.targetPrice);

        if (triggered) {
          markAlertTriggered(alert.id);

          // Show notification
          if ('Notification' in window && Notification.permission === 'granted') {
            new Notification('Price Alert', {
              body: `${alert.commodity} is ${alert.condition} $${alert.targetPrice.toFixed(2)}`,
              icon: '📊',
            });
          }
        }
      }
    }, CHECK_INTERVAL_MS);

    return () => clearInterval(interval);
  }, [getActiveAlerts, markets, markAlertTriggered]);

  // Request notification permission
  useEffect(() => {
    if ('Notification' in window && Notification.permission === 'default') {
      Notification.requestPermission();
    }
  }, []);
}
