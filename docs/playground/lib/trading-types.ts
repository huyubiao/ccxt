/** Mirrors `market-service/src/trading.rs`. */
export type TradingMode = "off" | "demo" | "live";
export type TradeSide = "long" | "short";
export type TradeStatus = "opening" | "open" | "closing" | "closed" | "failed";
export const STANDARD_TAKER_FEE_RATE = 0.0005;

export type TradeExecution = { filled: number; quote: number };

export type ScoredIncreaseTrigger = { alertTime: number; alertLevel: number; score: number; minimumScore: number };

export type TradeOrder = {
  kind: "entry" | "add-entry" | "stop-loss" | "take-profit" | "exit" | "limit-exit";
  side: "buy" | "sell";
  amount: number;
  triggerPrice: number | null;
  limitPrice?: number | null;
  entryIndex?: number;
  spikeExit?: { level: number; triggerTime: number; stop: number; target: number };
  spikeSplit?: { takeProfit: number; trend: number };
  spikeTrendStop?: boolean;
  increaseTrigger?: ScoredIncreaseTrigger;
  exchangeId: string | null;
  average: number | null;
  execution?: TradeExecution | null;
  reportedFilled?: number;
  stopTriggered?: boolean;
  status: "placed" | "filled" | "canceled" | "triggered" | "failed";
  error: string | null;
  time: number;
};

export type Trade = {
  id: string;
  strategy: { id: string; name: string };
  roundId?: string;
  lastSpikeLevel?: number;
  spikeTrend?: { nextMinute: number; highestClose: number | null; drawdownPercent: number };
  mode: TradingMode;
  symbol: string;
  unifiedSymbol: string;
  side: TradeSide;
  amount: number;
  notional: number;
  leverage: number;
  entryPrice: number | null;
  stopLoss: number | null;
  takeProfit: number | null;
  stopLossPercent: number;
  takeProfitPercent: number;
  pendingLimitExitPercent?: number;
  deadline: number | null;
  status: TradeStatus;
  openedAt: number;
  closedAt: number | null;
  exitPrice: number | null;
  exitReason: string | null;
  error: string | null;
  note: string;
  orders: TradeOrder[];
};

export type TradingBalance = {
  asset: "USDT";
  available: number | null;
  total: number | null;
  unrealizedPnl: number | null;
  time: number;
} | { error: string };

export type TradingStatus = {
  mode: TradingMode;
  accountRevision: string;
  logoutBlockedByStrategy?: boolean;
  enabled: boolean;
  problem: string | null;
  limits: { maxNotional: number; maxOpenTrades: number; maxLeverage: number };
  balance: TradingBalance | null;
  trades: Trade[];
};

export type TradingLoginMode = Exclude<TradingMode, "off">;

export type PositionAction =
  | { action: "limit-close"; price: number }
  | { action: "cancel-limit-close" }
  | { action: "set-protection"; stopLossPrice?: number; takeProfitPrice?: number };

export type PositionRequest = PositionAction & { tradeId: string; accountRevision: string };

export type TradingAccountRequest = {
  action: "login";
  mode: TradingLoginMode;
  apiKey: string;
  secret: string;
  confirmLive: boolean;
} | { action: "logout"; accountRevision: string };

export const tradingModeLabels: Record<TradingMode, string> = { off: "未开启", demo: "模拟盘", live: "实盘" };

export function isTradeActive(trade: Pick<Trade, "status">) {
  return trade.status === "opening" || trade.status === "open" || trade.status === "closing";
}

function isEntry(order: TradeOrder) {
  return order.kind === "entry" || order.kind === "add-entry";
}

export function confirmedExecution(order: TradeOrder) {
  const fill = order.execution;
  return fill && Number.isFinite(fill.filled) && Number.isFinite(fill.quote) && fill.filled > 0 && fill.quote > 0
    ? fill : null;
}

function sameQuantity(a: number, b: number) {
  return Math.abs(a - b) <= Math.max(a, b) * 1e-8;
}

function addExecution(total: TradeExecution, fill: TradeExecution) {
  total.filled += fill.filled;
  total.quote += fill.quote;
}

function netPnl(side: TradeSide, entryQuote: number, exitQuote: number) {
  return (exitQuote - entryQuote) * (side === "long" ? 1 : -1) -
    entryQuote * STANDARD_TAKER_FEE_RATE - exitQuote * STANDARD_TAKER_FEE_RATE;
}

export function tradeExecution(trade: Pick<Trade, "side" | "orders">) {
  const entry = { filled: 0, quote: 0 };
  const exit = { filled: 0, quote: 0 };
  for (const order of trade.orders) {
    const execution = confirmedExecution(order);
    if (execution) addExecution(isEntry(order) ? entry : exit, execution);
  }
  const entryFee = entry.filled > 0 ? entry.quote * STANDARD_TAKER_FEE_RATE : null;
  const exitFee = exit.filled > 0 ? exit.quote * STANDARD_TAKER_FEE_RATE : null;
  return {
    entryPrice: entry.filled > 0 ? entry.quote / entry.filled : null,
    exitPrice: exit.filled > 0 ? exit.quote / exit.filled : null,
    entryFee,
    exitFee,
    netPnl: sameQuantity(entry.filled, exit.filled) && entryFee !== null && exitFee !== null
      ? netPnl(trade.side, entry.quote, exit.quote) : null,
  };
}

function unconfirmedFill(order: TradeOrder, execution: TradeExecution | null) {
  const filled = execution?.filled ?? 0;
  const reported = order.reportedFilled ?? 0;
  return (!execution && (order.status === "filled" || order.status === "triggered")) ||
    (reported > filled && !sameQuantity(reported, filled));
}

export function tradeEntryBreakdown(trade: Pick<Trade, "side" | "orders">) {
  const entries = new Map<number, { index: number; entry: TradeExecution | null; exit: TradeExecution; needsReview: boolean }>();
  trade.orders.forEach((order, index) => {
    if (!isEntry(order)) return;
    const entry = confirmedExecution(order);
    entries.set(index, {
      index, entry, exit: { filled: 0, quote: 0 },
      needsReview: unconfirmedFill(order, entry) || (!entry && order.status === "placed"),
    });
  });
  const shared = { filled: 0, quote: 0 };
  let sharedPending = false;
  let unmatched = false;
  trade.orders.forEach((order) => {
    if (isEntry(order)) return;
    const execution = confirmedExecution(order);
    const pending = unconfirmedFill(order, execution);
    if (order.entryIndex == null) {
      if (execution) addExecution(shared, execution);
      sharedPending ||= pending;
    } else {
      const batch = entries.get(order.entryIndex);
      if (batch?.entry) {
        if (execution) addExecution(batch.exit, execution);
        batch.needsReview ||= pending;
      } else {
        unmatched ||= !!execution || pending;
      }
    }
  });

  const batches = [...entries.values()];
  const remaining = batches.flatMap((batch) => {
    if (!batch.entry || sameQuantity(batch.entry.filled, batch.exit.filled)) return [];
    const amount = batch.entry.filled - batch.exit.filled;
    if (amount > 0) return [{ batch, amount }];
    batch.needsReview = true;
    unmatched = true;
    return [];
  });
  const totalRemaining = remaining.reduce((sum, { amount }) => sum + amount, 0);
  // An incomplete shared exit has no unique attribution while multiple batches still have an open balance.
  const canAllocate = shared.filled > 0 && !unmatched && !sharedPending &&
    !batches.some(({ needsReview }) => needsReview) &&
    (sameQuantity(totalRemaining, shared.filled) || (remaining.length === 1 && shared.filled < totalRemaining));
  if (canAllocate) {
    for (const { batch, amount } of remaining) {
      const share = amount / totalRemaining;
      addExecution(batch.exit, { filled: shared.filled * share, quote: shared.quote * share });
    }
  }
  return {
    entries: batches.map(({ index, entry, exit, needsReview }) => {
      const fullyClosed = !!entry && sameQuantity(entry.filled, exit.filled);
      const confirmed = entry && exit.filled > 0 && (fullyClosed || exit.filled < entry.filled) ? exit : null;
      return {
        index, entry, exit: confirmed, needsReview, fullyClosed: fullyClosed && !needsReview,
        netPnl: entry && confirmed
          ? netPnl(trade.side, entry.quote * (fullyClosed ? 1 : confirmed.filled / entry.filled), confirmed.quote)
          : null,
      };
    }),
    sharedExitAllocated: canAllocate && remaining.length > 1,
    unallocatedExit: unmatched || sharedPending || (shared.filled > 0 && !canAllocate),
  };
}
