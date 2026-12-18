import { useEffect, useRef, useState, type ReactNode } from "react";
import { matchesRecord, relatedTrade, SPIKE_RECORD_LIMIT, spikeStatusLabels, type AlertHistoryRow } from "@/lib/alert-history";
import { apiUrl } from "@/lib/basePath";
import type { ContinuationResult, OpeningOrder } from "@/lib/background-monitor-types";
import { formatMarketAmount, formatMarketPriceRange, marketNumberFormatter } from "@/lib/market-number";
import { alertDayStart, spikeKey, type SpikeIdentity } from "@/lib/price-alerts";
import { describeTradingError, formatTradingError } from "@/lib/trading-error";
import { confirmedExecution, isTradeActive, type Trade } from "@/lib/trading-types";
import { useRecordSelection } from "./use-record-selection";
import { useRememberedDetails } from "./use-remembered-details";
import RecordDialog from "./record-dialog";
import styles from "./markets.module.css";

const formatTime = new Intl.DateTimeFormat("zh-CN", { timeZone: "Asia/Shanghai", dateStyle: "short", timeStyle: "medium" });
const formatPrice = marketNumberFormatter({ maximumSignificantDigits: 12 });
const formatChange = new Intl.NumberFormat("zh-CN", { minimumFractionDigits: 2, maximumFractionDigits: 2, signDisplay: "exceptZero" });
const formatThreshold = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 4, signDisplay: "exceptZero" });
const formatScorePercent = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 2 });
const continuationLabels: Record<ContinuationResult["status"], string> = {
  pending: "待评分", submitting: "正在下单", ordered: "已开仓", "below-score": "未达下单分数",
  disabled: "已达标，自动下单关闭", "no-account": "已达标，未连接交易账号", unavailable: "历史行情不足或获取失败",
  "observation-unavailable": "历史评分未完成", "breakout-lost": "突破失守，跳过下单",
  "queue-skipped": "评分队列已满", interrupted: "评估已中断或过期", unknown: "下单结果待核对", failed: "自动下单失败",
  "timed-out": "开仓超时", "score-timed-out": "评分超时",
  "flow-unavailable": "告警区间成交分析未完成", evaluated: "评分完成",
  "add-skipped": "已跳过补仓", "add-unfilled": "补仓未成交",
};
const openingLabels: Record<OpeningOrder["status"], string> = {
  pending: "IOC 待提交", submitting: "IOC 提交中", ordered: "IOC 已成交", unfilled: "IOC 未成交",
  "no-account": "未连接交易账号", "timed-out": "IOC 开仓超时", unknown: "IOC 结果待核对",
  interrupted: "IOC 已中断", failed: "IOC 下单失败", "drawdown-paused": "跌幅保护 · 已暂停开仓",
};
const sideLabels = { long: "多头", short: "空头" };
const marketStateLabels = { sideways: "异动前横盘", uptrend: "异动前上升趋势" };
const protectionFailurePrefix = "自动保护单设置失败：";

function continuationFailure(row: AlertHistoryRow, trades: readonly Trade[]) {
  const result = row.continuation;
  if (!result) return;
  // A saved alert may predate reconciliation of the IOC fill.
  if (result.status === "unknown" && result.addition) {
    const order = relatedTrade(row, trades)?.orders.find((item) =>
      (item.kind === "entry" || item.kind === "add-entry") && item.increaseTrigger?.alertTime === row.time);
    if (order?.status === "filled" && confirmedExecution(order)) {
      return { label: "已补仓", reason: "下单记录已确认补仓成交", reconciled: true };
    }
  }
  const label = continuationLabels[result.status];
  const error = result.error?.trim();
  if (!error) return;
  if (!error.startsWith(protectionFailurePrefix)) {
    const trade = result.tradeId ? trades.find((item) => item.id === result.tradeId) : undefined;
    const issue = describeTradingError(error, { mode: trade?.mode, opening: !result.addition });
    return { label: issue.skipped ? (result.addition ? "已跳过补仓" : "已跳过开仓") : label, reason: issue.message, hint: issue.hint };
  }

  const raw = error.slice(protectionFailurePrefix.length);
  // Older alerts have a round ID but did not save the failed order's kind or price.
  for (const trade of trades) {
    if (trade.strategy.id !== "market-spike" || trade.symbol !== row.symbol || trade.side !== result.side ||
      (result.tradeId ? trade.id !== result.tradeId : !row.roundId || trade.roundId !== row.roundId)) continue;
    const failureIndex = trade.orders.findIndex((order) => (order.kind === "stop-loss" || order.kind === "take-profit") &&
      order.error && raw.endsWith(order.error));
    const order = trade.orders[failureIndex];
    if (!order?.error) continue;
    const name = order.kind === "stop-loss" ? "止损" : "止盈";
    const price = order.triggerPrice == null ? "" : `触发价 ${formatPrice(order.triggerPrice)}，`;
    const exits = trade.orders.slice(failureIndex + 1).filter(({ kind }) => kind === "exit");
    const rejected = exits.filter(({ status, error }) => status === "failed" && error);
    const lastError = rejected.at(-1)?.error;
    const exit = exits.findLast(({ status }) => status === "filled");
    const closed = exit && (trade.status === "closed" || (trade.status === "failed" && trade.closedAt != null));
    const followUp = closed
      ? `已市价平仓${trade.exitPrice == null ? "" : `，成交均价 ${formatPrice(trade.exitPrice)}`}`
      : trade.status === "closing" ? "市价平仓处理中" : undefined;
    const retries = lastError && `市价平仓有 ${rejected.length} 次被拒，最近一次原因是${formatTradingError(lastError, { mode: trade.mode })}`;
    return { label: `开仓已成交 · ${name}挂单失败`, reason: price + formatTradingError(order.error, { protection: true }), followUp, retries };
  }
  return { label: "自动保护单设置失败", reason: formatTradingError(raw, { protection: true }) };
}

function ScoreMetric({ label, children }: { label: string; children: ReactNode }) {
  return <div><dt>{label}</dt><dd>{children}</dd></div>;
}

function ScoreGroup({ title, points, children }: { title: string; points?: string; children?: ReactNode }) {
  return <section className={styles.alertScoreGroup}>
    <header><h4>{title}</h4>{points && <strong>{points}</strong>}</header>
    {children && <dl className={styles.alertScoreMetrics}>{children}</dl>}
  </section>;
}

type Score = NonNullable<ContinuationResult["score"]>;

function PreAlertScore({ score, usesFirstAlert }: { score: Score; usesFirstAlert: boolean }) {
  const { marketState, pricePoints, quietness, rangePercent } = score;
  if (score.priceMaxPoints === undefined && marketState === undefined && quietness === undefined) return <ScoreGroup title="历史振幅" points={`${pricePoints}/10`}>
    <ScoreMetric label="振幅">{rangePercent === null ? "历史数据不足" : `${formatScorePercent.format(rangePercent)}%`}</ScoreMetric>
  </ScoreGroup>;

  if (score.priceMaxPoints === 100) return <ScoreGroup title="异动前长线走势" points={`${pricePoints}/${score.priceMaxPoints}`}>
    {usesFirstAlert && <ScoreMetric label="数据来源">沿用本轮首报</ScoreMetric>}
    {marketState ? <>
      <ScoreMetric label="K 线">{marketState.candleCount} 根小时线</ScoreMetric>
      <ScoreMetric label="首报取数区间">{formatTime.format(marketState.start)} 至 {formatTime.format(marketState.end)}</ScoreMetric>
      <ScoreMetric label="异动前横盘">振幅 {formatScorePercent.format(marketState.rangePercent)}%，首报上涨幅度 {formatScorePercent.format(marketState.baselinePercent)}%</ScoreMetric>
    </> : <ScoreMetric label="历史行情">首报历史数据不足或获取失败，计 0 分</ScoreMetric>}
  </ScoreGroup>;

  if (marketState !== undefined) return <ScoreGroup title="异动前长线走势" points={`${pricePoints}/35`}>
    {usesFirstAlert && <ScoreMetric label="数据来源">沿用本轮首报</ScoreMetric>}
    {marketState?.kind !== undefined ? <>
      <ScoreMetric label="判定结果">{marketState.points > 0 ? marketStateLabels[marketState.kind] : "未达到走势评分门槛"}</ScoreMetric>
      <ScoreMetric label="K 线">{marketState.candleCount === undefined ? "1 分钟线（历史评分）" : `${marketState.candleCount} 根小时线`}</ScoreMetric>
      <ScoreMetric label="首报取数区间">{formatTime.format(marketState.start)} 至 {formatTime.format(marketState.end)}</ScoreMetric>
      <ScoreMetric label="异动前横盘">{marketState.sidewaysPoints}/35（振幅 {formatScorePercent.format(marketState.rangePercent)}%，基准 {formatScorePercent.format(marketState.baselinePercent)}%）</ScoreMetric>
      <ScoreMetric label="异动前上升趋势">{marketState.trendPoints}/35（{marketState.candleCount === undefined ? "收盘涨幅" : "触发价涨幅"} {formatScorePercent.format(marketState.trendPercent)}%，最高涨幅 {formatScorePercent.format(marketState.peakPercent)}%）</ScoreMetric>
    </> : <ScoreMetric label="历史行情">首报历史数据不足或获取失败，计 0 分</ScoreMetric>}
  </ScoreGroup>;

  return <ScoreGroup title="异动前横盘平静度" points={`${pricePoints}/30`}>
    <ScoreMetric label="数据来源">沿用本轮首报</ScoreMetric>
    {quietness ? <>
      <ScoreMetric label="首报前回看区间">{formatTime.format(quietness.start)} 至 {formatTime.format(quietness.end)}</ScoreMetric>
      <ScoreMetric label="整体振幅">{formatScorePercent.format(quietness.rangePercent)}% · {quietness.rangePoints}/10</ScoreMetric>
      <ScoreMetric label="前后平均价偏移">{formatScorePercent.format(quietness.driftPercent)}% · {quietness.driftPoints}/10</ScoreMetric>
      <ScoreMetric label="最大单根振幅">{formatScorePercent.format(quietness.maxCandlePercent)}% · {quietness.candlePoints}/10</ScoreMetric>
    </> : <ScoreMetric label="历史行情">首报历史数据不足或获取失败，平静度计 0 分</ScoreMetric>}
  </ScoreGroup>;
}

function ScoreBreakdown({ score, usesFirstAlert }: { score: Score; usesFirstAlert: boolean }) {
  if (score.liquidationPoints === undefined) return <PreAlertScore score={score} usesFirstAlert={usesFirstAlert} />;

  return <div className={styles.alertScoreGroups}>
    <ScoreGroup title="涨跌幅" points={`${score.pricePoints}/60`}>
      {score.rangePercent !== null && <ScoreMetric label="振幅">{formatScorePercent.format(score.rangePercent)}%</ScoreMetric>}
    </ScoreGroup>
    <ScoreGroup title="强平" points={`${score.liquidationPoints}/10`}>
      {score.nearSharePercent === null ? <ScoreMetric label="估算数据">缺少估算</ScoreMetric> : <>
        <ScoreMetric label="多空分布">{score.dominantSide ? `${sideLabels[score.dominantSide]}占优` : "多空持平"}</ScoreMetric>
        <ScoreMetric label="同向近价占比">{formatScorePercent.format(score.nearSharePercent)}%</ScoreMetric>
      </>}
    </ScoreGroup>
  </div>;
}

function continuationLabel(result?: ContinuationResult) {
  if (!result) return "走势观察";
  return result.addition && result.status === "ordered" ? "已补仓" : continuationLabels[result.status];
}

function ContinuationCell({ row, trades, onOpen }: { row: AlertHistoryRow; trades: readonly Trade[]; onOpen: () => void }) {
  const { continuation: result, openingOrder } = row;
  const opening = openingOrderDetails(row, trades);
  const protection = row.protectionError ?? result?.protectionError;
  const failure = continuationFailure(row, trades);
  const label = failure?.label ?? continuationLabel(result);
  const { score, side } = result ?? {};
  if (!score && !failure && !row.protectionError && !result?.protectionError && !openingOrder) return result ? label : "—";
  return <div className={styles.alertContinuation}>
    <button type="button" className={styles.alertScoreButton} aria-haspopup="dialog" title="查看评分详情" onClick={onOpen}>
      <span>{score && <><strong>{score.total} 分</strong> · {side === "long" ? "做多" : "做空"} · </>}{label}</span>
    </button>
    {opening && opening.label !== label && <span>{opening.label}</span>}
    {openingOrder?.status === "drawdown-paused" && openingOrder.pausedUntil != null &&
      <span className={styles.alertFailureReason} data-warning="true">暂停至 {formatTime.format(openingOrder.pausedUntil)}</span>}
    {opening?.reason && opening.reason !== failure?.reason && !opening.fill && openingOrder?.status !== "drawdown-paused" &&
      <span className={styles.alertFailureReason} data-warning={opening.skipped || openingOrder?.status === "unknown"}>{opening.reason.replace(/^开仓失败：/, "")}</span>}
    {failure && !failure.reconciled && <span className={styles.alertFailureReason} data-warning={result?.status !== "failed"}>{failure.reason}</span>}
    {protection && protection !== result?.error &&
      <span className={styles.alertFailureReason}>更新止损失败：{formatTradingError(protection, { protection: true })}</span>}
  </div>;
}

function openingOrderDetails(row: AlertHistoryRow, trades: readonly Trade[]) {
  const order = row.openingOrder;
  if (!order) return;
  const trade = order.status === "drawdown-paused" ? undefined : relatedTrade(row, trades);
  const entry = trade?.orders.find(({ kind }) => kind === "entry");
  const fill = entry?.execution;
  let label = openingLabels[order.status];
  if (entry?.status === "canceled") label = openingLabels.unfilled;
  if (trade?.status === "failed" && !fill && entry?.status !== "canceled") {
    label = openingLabels.failed;
  }
  if (entry && fill) label = fill.filled < entry.amount - entry.amount * 1e-8 ? "IOC 部分成交" : openingLabels.ordered;
  // A later stop or exit error must not be attributed to a filled entry.
  const error = (fill ? undefined : trade?.error) ?? order.error ?? entry?.error;
  const issue = error ? describeTradingError(error, { mode: trade?.mode, opening: true, limitPrice: entry?.limitPrice ?? order.limitPrice }) : undefined;
  if (!fill && issue?.skipped) label = "已跳过开仓";
  return { label, fill, entry, reason: issue?.message, hint: issue?.hint, skipped: issue?.skipped,
    rawError: issue?.message !== error ? error : undefined };
}

export function AlertScoreDetails({ row, trades }: { row: AlertHistoryRow; trades: readonly Trade[] }) {
  const { continuation: result, openingOrder } = row;
  const failure = continuationFailure(row, trades);
  const { score, side, target, plannedNotional, error, addition } = result ?? {};
  const protectionError = row.protectionError ?? result?.protectionError;
  const protectionReason = protectionError ? formatTradingError(protectionError, { protection: true }) : undefined;
  const rawError = error && error !== failure?.reason ? error : undefined;
  const opening = openingOrderDetails(row, trades);
  return <div className={styles.alertScoreBody}>
    <dl className={styles.alertScoreOverview}>
      {score && <ScoreMetric label="总分"><strong>{score.total} 分</strong></ScoreMetric>}
      {score && target != null && <ScoreMetric label="下单门槛">{target} 分</ScoreMetric>}
      {(score || side) && <ScoreMetric label="方向">{side === "long" ? "做多" : "做空"}</ScoreMetric>}
      <ScoreMetric label="结果">{failure?.label ?? continuationLabel(result)}</ScoreMetric>
    </dl>
    {failure && <div className={failure.reconciled ? undefined : styles.alertScoreFailure}>{failure.reason}</div>}
    {failure?.hint && failure.hint !== opening?.hint && <div>{failure.hint}</div>}
    {score && <ScoreBreakdown score={score} usesFirstAlert={row.observationMinutes !== undefined} />}
    {openingOrder && opening && <ScoreGroup title={openingOrder.status === "drawdown-paused" ? "开仓保护" : "首报 IOC 开仓"}>
      <ScoreMetric label="结果">{opening.label}</ScoreMetric>
      {openingOrder.pausedUntil != null && <ScoreMetric label="暂停至">
        <time dateTime={new Date(openingOrder.pausedUntil).toISOString()}>{formatTime.format(openingOrder.pausedUntil)}</time>
      </ScoreMetric>}
      {openingOrder.plannedNotional != null && <ScoreMetric label="历史首单金额">{formatMarketAmount(openingOrder.plannedNotional)} USDT</ScoreMetric>}
      {openingOrder.limitPrice != null && <ScoreMetric label="买入限价">{formatPrice(openingOrder.limitPrice)} USDT</ScoreMetric>}
      {opening.fill && <ScoreMetric label="实际成交">{opening.fill.filled} / {opening.entry?.amount}</ScoreMetric>}
      {opening.reason && <ScoreMetric label="原因">{opening.reason}</ScoreMetric>}
      {opening.hint && <ScoreMetric label="处理提示">{opening.hint}</ScoreMetric>}
      {opening.rawError && <ScoreMetric label="原始错误">{opening.rawError}</ScoreMetric>}
    </ScoreGroup>}
    {(plannedNotional != null || protectionError || failure?.followUp || failure?.retries || rawError) &&
      <ScoreGroup title="下单详情">
        {plannedNotional != null && <ScoreMetric label={addition ? "补仓计划投入" : "首报计划投入"}>{formatMarketAmount(plannedNotional)} USDT</ScoreMetric>}
        {protectionReason && <ScoreMetric label="更新旧仓止损失败">{protectionReason}</ScoreMetric>}
        {protectionError && protectionReason !== protectionError && <ScoreMetric label="止损原始错误">{protectionError}</ScoreMetric>}
        {failure?.followUp && <ScoreMetric label="后续处理">{failure.followUp}</ScoreMetric>}
        {failure?.retries && <ScoreMetric label="平仓重试">{failure.retries}</ScoreMetric>}
        {rawError && <ScoreMetric label={failure?.reconciled ? "核对前状态" : "原始错误"}>{rawError}</ScoreMetric>}
      </ScoreGroup>}
  </div>;
}

function roundKey(row: AlertHistoryRow) {
  return row.roundId ? JSON.stringify([row.symbol, row.roundId]) : spikeKey(row);
}

function AlertScoreDialog({ rows, trades, onClose }: { rows: AlertHistoryRow[]; trades: readonly Trade[]; onClose: () => void }) {
  const row = rows[0];
  return <RecordDialog onClose={onClose} title={row.symbol + " · 告警详情"}
    subtitle={<>最高 {row.level} 级 · {formatTime.format(row.time)} · 本轮 {rows.length} 条</>}>
    <AlertScoreDetails row={row} trades={trades} />
    {rows.length > 1 && <div className={styles.alertScoreBody}>
      <strong>本轮历史告警</strong>
      {rows.slice(1).map((prior) => <details key={spikeKey(prior)} className={styles.relatedAlert}>
        <summary>{prior.level} 级 · {formatTime.format(prior.time)} · 触发价 {prior.price} USDT</summary>
        <AlertScoreDetails row={prior} trades={trades} />
      </details>)}
    </div>}
  </RecordDialog>;
}

function dayKey({ symbol, time }: AlertHistoryRow) {
  return JSON.stringify([alertDayStart(time), symbol]);
}

export default function AlertRecords({ records, trades = [], canDelete, onDelete, onViewTrade }: {
  onViewTrade?: (trade: Trade) => void;
  records: readonly AlertHistoryRow[];
  trades?: readonly Trade[];
  canDelete: boolean;
  onDelete: (records: readonly SpikeIdentity[]) => Promise<void>;
}) {
  const details = useRememberedDetails("alert-records");
  const [symbol, setSymbol] = useState("");
  const [date, setDate] = useState("");
  const [level, setLevel] = useState("");
  const [scope, setScope] = useState("");
  const rounds = new Map<string, AlertHistoryRow[]>();
  for (const row of records) {
    const key = roundKey(row);
    const group = rounds.get(key) ?? [];
    group.push(row);
    rounds.set(key, group);
  }
  const members = (row: AlertHistoryRow) => rounds.get(roundKey(row))!;
  const highest = Array.from(rounds.values(), (rows) => rows.sort((a, b) => b.level - a.level || b.time - a.time)[0])
    .sort((a, b) => b.time - a.time);
  const linked = new Map(highest.map((row) => [row, members(row).map((item) => relatedTrade(item, trades)).find(Boolean)]));
  const levels = [...new Set(highest.map((row) => row.level))].sort((a, b) => a - b);
  const filtered = highest.filter((row) => {
    const trade = linked.get(row);
    return matchesRecord(row.symbol, row.time, symbol, date) && (!level || row.level === Number(level)) &&
      (!scope || (scope === "active" ? trade && isTradeActive(trade) : scope === "linked" ? trade : members(row).some((item) => item.openingOrder && item.openingOrder.status !== "drawdown-paused" && item.openingOrder.limitPrice != null)));
  });
  const { selected, count, deleting, error, deletedCount, allSelected, partlySelected, select, selectAll, deleteSelected } =
    useRecordSelection(filtered, spikeKey, {
      label: "告警记录", canDelete, confirmation: " 将一并删除所选轮次的首报及升级记录，不影响持仓。",
      onDelete: (rows) => onDelete(rows.flatMap(members).map(({ symbol, time, threshold }) => ({ symbol, time, threshold }))),
    });
  const cache = useRef(new Map<string, number>());
  const [opens, setOpens] = useState<ReadonlyMap<string, number>>(new Map());
  const [scoreRow, setScoreRow] = useState<AlertHistoryRow>();
  const visibleRound = scoreRow && rounds.get(roundKey(scoreRow));
  const keys = JSON.stringify([...new Set(filtered.map(dayKey))].sort().reverse());

  useEffect(() => {
    if (!details.open) return;
    const controller = new AbortController();
    const current = cache.current;
    const targets = JSON.parse(keys) as string[];
    const pending = targets.filter((key) => !current.has(key));
    if (current.size + pending.length > 2 * SPIKE_RECORD_LIMIT) {
      const retained = new Set(targets);
      for (const key of current.keys()) {
        if (!retained.has(key)) current.delete(key);
      }
    }
    async function load() {
      while (!controller.signal.aborted && pending.length) {
        const key = pending.shift()!;
        const [day, symbol] = JSON.parse(key) as [number, string];
        const params = new URLSearchParams({ symbol, time: String(day), view: "day-open" });
        try {
          const response = await fetch(apiUrl(`/api/markets/alert-context?${params}`), {
            signal: AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)]),
          });
          if (!response.ok) continue;
          const { open } = await response.json();
          if (!controller.signal.aborted && typeof open === "number" && Number.isFinite(open) && open > 0) {
            current.set(key, open);
            setOpens(new Map(current));
          }
        } catch { /* Leave the daily change unavailable if the request fails. */ }
      }
    }
    void load();
    void load();
    return () => controller.abort();
  }, [details.open, keys]);

  return (
    <details className={styles.turnover} {...details}>
      <summary className={styles.monitorSectionSummary}>
        <h4>告警记录 <span>最近 {SPIKE_RECORD_LIMIT} 条</span></h4>
      </summary>
      {records.length > 0 && (
        <div className={styles.tradeToolbar}>
          <div className={styles.tradeFilters}>
            <input type="search" aria-label="搜索告警交易对" placeholder="搜索交易对" value={symbol} disabled={deleting}
              onChange={(event) => { setSymbol(event.target.value); selectAll(false); }} />
            <input type="date" aria-label="告警日期（北京时间）" title="告警日期（北京时间）" value={date} disabled={deleting}
              onChange={(event) => { setDate(event.target.value); selectAll(false); }} />
            <select aria-label="筛选告警级别" value={level} disabled={deleting}
              onChange={(event) => { setLevel(event.target.value); selectAll(false); }}>
              <option value="">全部级别</option>
              {levels.map((value) => <option key={value} value={value}>{value} 级</option>)}
            </select>
            <select aria-label="筛选关联交易" value={scope} disabled={deleting}
              onChange={(event) => { setScope(event.target.value); selectAll(false); }}>
              <option value="">全部告警</option><option value="active">仅看进行中</option>
              <option value="linked">有关联交易</option><option value="first">有历史首单记录</option>
            </select>
            <button type="button" disabled={deleting || !(symbol || date || level || scope)}
              onClick={() => { setSymbol(""); setDate(""); setLevel(""); setScope(""); selectAll(false); }}>清空筛选</button>
            <span role="status">匹配 {filtered.length} / {highest.length} 轮 · 每轮只显示最高级别</span>
          </div>
          <div className={styles.alertActions}>
            <span>已选 {count} 条</span>
            <button type="button" disabled={!canDelete || deleting || !count} onClick={() => void deleteSelected()}>
              {deleting ? "正在删除…" : "删除选中记录"}
            </button>
          </div>
        </div>
      )}
      {error && <p role="alert">{error}</p>}
      {deletedCount > 0 && <p role="status">已删除 {deletedCount} 条告警记录。</p>}
      <div className={`${styles.tableScroll} ${styles.alertScroll}`}>
        <table className={styles.alertTable}>
          <thead><tr>
            <th scope="col">
              <label className={styles.alertSelectAll}>
                <input type="checkbox" checked={allSelected} disabled={deleting || filtered.length === 0}
                  aria-label="全选当前显示的告警记录"
                  ref={(input) => { if (input) input.indeterminate = partlySelected; }}
                  onChange={(event) => selectAll(event.currentTarget.checked)} />
                全选
              </label>
            </th>
            <th scope="col">交易对</th><th scope="col">告警级别</th><th scope="col">触发时间</th>
            <th scope="col">参考价/触发价 (USDT)</th>
            <th scope="col" title="按北京时间当日开盘价到触发价计算">当日涨跌幅度</th>
            <th scope="col">涨跌幅 / 触发阈值</th><th scope="col">监控窗口</th>
            <th scope="col">核验结果</th><th scope="col">评分</th>
          </tr></thead>
          <tbody>
            {filtered.length === 0 && (
              <tr><td colSpan={10} className={styles.emptyTableCell}><span role="status">{records.length ? "没有符合筛选条件的告警记录。" : "暂无告警记录。"}</span></td></tr>
            )}
            {filtered.map((row) => {
              const trade = linked.get(row);
              const key = spikeKey(row);
              const triggerTime = formatTime.format(row.time);
              const open = opens.get(dayKey(row));
              const change = open === undefined ? NaN : (row.price - open) / open * 100;
              const dailyChange = Number.isFinite(change) ? change : null;
              return <tr key={key}>
                <td>
                  <input type="checkbox" checked={selected.has(key)} disabled={deleting}
                    aria-label={`选择 ${row.symbol} ${triggerTime} ${row.threshold > 0 ? "上涨" : "下跌"}告警`}
                    onChange={(event) => select(key, event.target.checked)} />
                </td>
                <th scope="row">{row.symbol}
                  {trade && onViewTrade && <button type="button" className={styles.recordLink} data-active={isTradeActive(trade)}
                    aria-haspopup="dialog" onClick={() => onViewTrade(trade)}>
                    {trade.status === "open" ? "持仓中 · " : isTradeActive(trade) ? "进行中 · " : ""}查看下单
                  </button>}
                </th>
                <td>{row.level} 级
                  <button type="button" className={styles.recordLink} aria-haspopup="dialog" onClick={() => setScoreRow(row)}>
                    详情{members(row).length > 1 ? "（" + members(row).length + " 条）" : ""}
                  </button>
                </td>
                <td><time dateTime={new Date(row.time).toISOString()}>{triggerTime}</time></td>
                <td>
                  {formatMarketPriceRange(row.previous, row.price, formatPrice, " / ")}
                  {row.originalReference !== undefined && row.originalReference !== row.previous &&
                    <div>原始参考价 {formatPrice(row.originalReference)}</div>}
                </td>
                <td className={dailyChange === null || dailyChange === 0 ? undefined : dailyChange < 0 ? styles.sell : styles.buy}>
                  {dailyChange === null ? "—" : `${formatChange.format(dailyChange)}%`}
                </td>
                <td><span className={row.change < 0 ? styles.sell : styles.buy}>{formatChange.format(row.change)}%</span>
                  {" / "}{formatThreshold.format(row.threshold)}%</td>
                <td>{row.observationMinutes !== undefined ? `${row.observationMinutes} 分钟观察` : `${row.seconds} 秒`}</td>
                <td>{spikeStatusLabels[row.status]}</td>
                <td><ContinuationCell row={row} trades={trades} onOpen={() => setScoreRow(row)} /></td>
              </tr>;
            })}
          </tbody>
        </table>
      </div>
      {visibleRound && <AlertScoreDialog rows={visibleRound} trades={trades} onClose={() => setScoreRow(undefined)} />}
    </details>
  );
}
