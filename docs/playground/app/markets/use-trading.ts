"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiUrl } from "@/lib/basePath";
import { marketRequestError, readMarketResponse } from "@/lib/market-response";
import type { PositionRequest, Trade, TradingAccountRequest, TradingStatus } from "@/lib/trading-types";

const statusEndpoint = apiUrl("/api/trading");
const POLL_MS = 4000;

async function update<T>(path: string, method: "POST" | "PUT" | "DELETE", body: unknown, message: string): Promise<T> {
  const response = await fetch(apiUrl(path), {
    method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    // A position update can require several exchange requests.
    signal: AbortSignal.timeout(45_000),
  });
  return readMarketResponse<T>(response, message);
}

// The first page contains every active trade. Fetch older, finished records separately
// so a slow history request does not delay position updates.
function useTradeHistory(status: TradingStatus | null, refreshKey: number) {
  const total = status?.tradeCount;
  const first = status?.trades;
  const offset = first?.length ?? 0;
  const firstIds = total != null && total > offset ? JSON.stringify(first?.map(({ id }) => id) ?? []) : "";
  const key = firstIds ? [total, refreshKey, firstIds].join(":") : "";
  const [archive, setArchive] = useState<{ key: string; rows: Trade[] }>();
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setArchive(undefined);
    setFailed(false);
    if (!key || total == null) return;
    const controller = new AbortController();
    let retry: ReturnType<typeof setTimeout>;
    async function load(count: number) {
      const rows: Trade[] = [];
      try {
        while (offset + rows.length < count) {
          const response = await fetch(statusEndpoint + "?historyOffset=" + (offset + rows.length), {
            cache: "no-store", signal: AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)]),
          });
          const page = await readMarketResponse<Pick<TradingStatus, "trades" | "tradeCount">>(response, "无法读取历史下单记录。");
          if (controller.signal.aborted) return;
          if (page.tradeCount !== count || !page.trades.length || offset + rows.length + page.trades.length > count) {
            throw new Error("历史记录数量已变化。");
          }
          rows.push(...page.trades);
        }
        const ids = new Set<string>(JSON.parse(firstIds));
        for (const row of rows) ids.add(row.id);
        if (ids.size !== count) throw new Error("历史记录存在重复，正在重新加载。");
        setArchive({ key, rows });
        setFailed(false);
      } catch {
        if (controller.signal.aborted) return;
        setFailed(true);
        retry = setTimeout(() => void load(count), POLL_MS);
      }
    }
    void load(total);
    return () => {
      controller.abort();
      clearTimeout(retry);
    };
  }, [key, firstIds, offset, total]);

  const data = useMemo(() => {
    if (!status || !key || archive?.key !== key) return status;
    return { ...status, trades: [...status.trades, ...archive.rows] };
  }, [status, key, archive]);
  let historyNotice = "";
  if (total === null) historyNotice = "读取下单记录失败，暂时无法统计盈亏，正在重试。";
  else if (total === undefined && offset >= 100) historyNotice = "服务仅返回最近 100 条记录，请更新并重启行情服务后查看完整统计。";
  else if (key && data?.trades.length !== total) {
    historyNotice = failed
      ? "历史记录未能完整加载，暂不显示盈亏合计，正在重试。"
      : "正在加载全部下单记录，加载完成后显示盈亏统计…";
  }
  return { data, historyNotice };
}

/** Polls the execution engine; only available in local settings mode. */
export function useTrading() {
  const [mode, setMode] = useState<"loading" | "local" | "unavailable">("loading");
  const [data, setData] = useState<TradingStatus | null>(null);
  const [error, setError] = useState("");
  const [refreshKey, setRefreshKey] = useState(0);
  const busy = useRef(false);
  const pollRequest = useRef<AbortController | null>(null);

  useEffect(() => {
    if (mode === "unavailable") return;
    const request = new AbortController();
    pollRequest.current = request;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      try {
        const response = await fetch(statusEndpoint, {
          cache: "no-store", signal: AbortSignal.any([request.signal, AbortSignal.timeout(10_000)]),
        });
        if (request.signal.aborted) return;
        if (response.status === 403) {
          setMode("unavailable");
          return;
        }
        const status = await readMarketResponse<TradingStatus>(response, "无法读取下单状态。");
        if (request.signal.aborted) return;
        setMode("local");
        setData(status);
        setError("");
      } catch (caught) {
        if (!request.signal.aborted) setError(marketRequestError(caught, "读取下单状态"));
      }
      if (!request.signal.aborted) timer = setTimeout(poll, POLL_MS);
    }
    void poll();
    return () => {
      request.abort();
      clearTimeout(timer);
      if (pollRequest.current === request) pollRequest.current = null;
    };
  }, [mode, refreshKey]);

  const run = useCallback(async <T,>(work: () => Promise<T>): Promise<T> => {
    if (busy.current) throw new Error("上一笔操作还在进行，请稍候。");
    busy.current = true;
    pollRequest.current?.abort();
    try {
      return await work();
    } finally {
      busy.current = false;
      setRefreshKey((key) => key + 1);
    }
  }, []);

  const closeTrade = useCallback((tradeId: string) =>
    run(() => update<{ trade: Trade }>("/api/trading/close", "POST", { tradeId }, "市价平仓未收到有效回复，请先核对币安订单和持仓。")), [run]);
  const manageTrade = useCallback((request: PositionRequest) =>
    run(async () => {
      const { trade } = await update<{ trade: Trade }>("/api/trading/position", "POST", request, "持仓操作未收到有效回复，请先核对币安订单和持仓。");
      setData((current) => current && { ...current, trades: current.trades.map((row) => row.id === trade.id ? trade : row) });
      return trade;
    }), [run]);
  const deleteTrades = useCallback((tradeIds: readonly string[]) =>
    run(async () => {
      await update("/api/trading", "DELETE", { tradeIds }, "无法删除下单记录。")
        .catch((error) => { throw new Error(marketRequestError(error, "删除下单记录")); });
      const removed = new Set(tradeIds);
      setData((current) => current && {
        ...current, trades: current.trades.filter(({ id }) => !removed.has(id)),
        tradeCount: current.tradeCount == null ? current.tradeCount : current.tradeCount - removed.size,
      });
    }), [run]);
  const changeAccount = useCallback((request: TradingAccountRequest) =>
    run(async () => {
      const message = request.action === "login" ? "无法登录币安账号。" : "无法登出币安账号。";
      setData(await update<TradingStatus>("/api/trading/account", "PUT", request, message));
      setError("");
    }), [run]);

  const history = useTradeHistory(data, refreshKey);
  return { mode, ...history, error, closeTrade, manageTrade, deleteTrades, changeAccount };
}
