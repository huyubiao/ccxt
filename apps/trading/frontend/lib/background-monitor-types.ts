import type { AlertMarketContext, AlertObservationRule, SpikeRecord } from "./price-alerts";
import type { AutoOrderRequest, AutoOrderWatch } from "./auto-order";
import type { TradeSide } from "./trading-types";

export const MIN_INITIAL_NOTIONAL = 5;
export const defaultContinuationRule = {
  autoTrade: false, lookbackHours: 12,
  stopLossPercent: 1, takeProfitPercent: 1,
  initialNotional: MIN_INITIAL_NOTIONAL,
  maxRoundNotional: MIN_INITIAL_NOTIONAL,
};

export type ContinuationRule = typeof defaultContinuationRule;
type MetricIssue = { reason: string };

export type ContinuationResult = {
  status: "pending" | "submitting" | "ordered" | "below-score" | "disabled" | "no-account" |
    "unavailable" | "flow-unavailable" | "evaluated" | "observation-unavailable" | "breakout-lost" | "queue-skipped" | "interrupted" |
    "timed-out" | "score-timed-out" | "unknown" | "failed" | "add-skipped" | "add-unfilled";
  score?: {
    total: number;
    pricePoints: number;
    priceMaxPoints?: number;
    rangePercent: number | null;
    marketState?: {
      start: number;
      end: number;
      baselinePercent: number;
      rangePercent: number;
      points: number;
    } & ({
      candleCount: number;
      kind?: never;
    } | {
      candleCount?: number;
      trendPercent: number;
      peakPercent: number;
      sidewaysPoints: number;
      trendPoints: number;
      kind: "sideways" | "uptrend";
    }) | null;
    quietness?: {
      start: number; end: number;
      rangePercent: number; driftPercent: number; maxCandlePercent: number;
      rangePoints: number; driftPoints: number; candlePoints: number; points: number;
    } | null;
  } & ({
    liquidationPoints?: never;
  } | {
    liquidationPoints: number;
    dominantSide: TradeSide | null;
    nearSharePercent: number | null;
  });
  side?: TradeSide;
  target?: number;
  plannedNotional?: number;
  addition?: boolean;
  protectionError?: string;
  tradeId?: string;
  error?: string;
  issue?: MetricIssue;
};

export type OpeningOrder = {
  status: "pending" | "submitting" | "ordered" | "unfilled" | "no-account" | "timed-out" | "unknown" | "interrupted" | "failed" | "drawdown-paused";
  plannedNotional?: number;
  limitPrice?: number;
  pausedUntil?: number | null;
  tradeId?: string;
  error?: string | null;
};

export type BackgroundAlert = Pick<SpikeRecord, "symbol" | "time" | "level" | "seconds" | "previous" |
  "originalReference" | "observationMinutes" | "price" | "change" | "threshold"> & {
  kind: "market-spike";
  roundId?: string;
  context?: AlertMarketContext | "request-failed" | "queue-skipped";
  continuation?: ContinuationResult;
  openingOrder?: OpeningOrder;
  protectionError?: string;
};
export type BackgroundRule = {
  enabled: boolean;
  notify: boolean;
  up: number;
  seconds: number;
  observation: AlertObservationRule;
  continuation: ContinuationRule;
};
export type DeliveryState = "disabled" | "queued" | "sending" | "sent" | "duplicate" |
  "rate-limited" | "failed" | "paused" | "unconfigured" | "invalid" | "config-unavailable" | "unknown";
export type BackgroundRecord = {
  id: string;
  event: BackgroundAlert;
  confirmedAt: number;
  delivery: DeliveryState;
  attempts: number;
  lastAttempt: number | null;
  lastResult: DeliveryState | null;
};
export type BackgroundMonitorStatus = {
  scoreOnlyEntry?: boolean;
  configured: boolean;
  candleWarmup?: { ready: boolean; complete: number; total: number };
  rule: BackgroundRule;
  worker: "offline" | "idle" | "connecting" | "connected";
  records: BackgroundRecord[];
  spikes: SpikeRecord[];
  autoOrders: AutoOrderWatch[];
  autoOrderRequests: AutoOrderRequest[];
};
