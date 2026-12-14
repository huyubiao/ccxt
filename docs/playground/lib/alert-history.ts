import type { BackgroundAlert, BackgroundRecord, ContinuationResult } from "./background-monitor-types";
import type { Trade } from "./trading-types";
import { spikeKey, type SpikeRecord } from "./price-alerts";

export const SPIKE_RECORD_LIMIT = 1_000;
const STORAGE_KEY = "ccxt-market-spike-records";

export const spikeStatusLabels: Record<SpikeRecord["status"], string> = {
  pending: "排队核验",
  alerted: "已触发告警",
  upgraded: "成交额已达标，告警已升级",
  "below-threshold": "成交额未达标",
  unavailable: "成交额数据不足或查询失败",
  "timed-out": "告警确认超时",
  skipped: "队列已满，未核验",
  interrupted: "核验已中断",
};

export type AlertHistoryRow = SpikeRecord & Pick<BackgroundAlert, "openingOrder"> & {
  roundId?: string;
  continuation?: ContinuationResult;
  protectionError?: string;
};

// The same symbol can have multiple independent rounds on the same day.
export function relatedTrade(row: AlertHistoryRow, trades: readonly Trade[]) {
  const id = row.openingOrder?.tradeId ?? row.continuation?.tradeId;
  if (!id && !row.roundId) return;
  return trades.find((trade) => trade.strategy.id === "market-spike" && trade.symbol === row.symbol &&
    (id ? trade.id === id : trade.roundId === row.roundId));
}

const beijingDay = new Intl.DateTimeFormat("sv-SE", { timeZone: "Asia/Shanghai" });

export function matchesRecord(symbol: string, time: number, query: string, date: string) {
  const search = query.toUpperCase().replace(/[\s/\-_]/g, "");
  return symbol.toUpperCase().includes(search) && (!date || beijingDay.format(time) === date);
}

export function mergeAlertHistory(
  browser: readonly SpikeRecord[], server: readonly SpikeRecord[] = [], confirmed: readonly BackgroundRecord[] = [],
): AlertHistoryRow[] {
  const rows = new Map<string, AlertHistoryRow>(browser.map((row) => [spikeKey(row), row]));
  for (const { event } of confirmed) {
    rows.set(spikeKey(event), { ...event, status: "alerted" });
  }
  for (const row of server) {
    const key = spikeKey(row);
    const confirmedRow = rows.get(key);
    rows.set(key, row.status === "alerted" && confirmedRow?.status === "alerted"
      ? { ...row,
        originalReference: row.originalReference ?? confirmedRow.originalReference,
        observationMinutes: row.observationMinutes ?? confirmedRow.observationMinutes,
        roundId: confirmedRow.roundId ?? row.roundId, continuation: confirmedRow.continuation, openingOrder: confirmedRow.openingOrder,
        protectionError: confirmedRow.protectionError }
      : row);
  }
  return [...rows.values()].sort((a, b) => b.time - a.time).slice(0, SPIKE_RECORD_LIMIT);
}

export function readSpikeRecords(): SpikeRecord[] {
  try {
    const rows = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "[]");
    if (!Array.isArray(rows)) return [];
    return rows.filter((row): row is SpikeRecord => row && typeof row.symbol === "string" &&
      Number.isSafeInteger(row.time) && row.time > 0 && row.time <= 8.64e15 &&
      [row.price, row.previous, row.change, row.threshold, row.seconds].every(Number.isFinite) &&
      Object.hasOwn(spikeStatusLabels, row.status))
      .slice(0, SPIKE_RECORD_LIMIT)
      .map((row) => ({
        ...row,
        level: Number.isSafeInteger(row.level) && row.level > 0 ? row.level : 1,
        status: row.status === "pending" ? "interrupted" : row.status,
      }));
  } catch {
    return [];
  }
}

export function retainSpikeRecords(rows: readonly SpikeRecord[]) {
  return rows.toSorted((a, b) => b.time - a.time).slice(0, SPIKE_RECORD_LIMIT);
}

export function saveSpikeRecords(rows: SpikeRecord[]) {
  try { localStorage.setItem(STORAGE_KEY, JSON.stringify(rows)); } catch { /* Keep the current session records. */ }
}
