"use client";

import { Fragment, useId, useState, type FormEvent } from "react";
import { confirmedExecution, isTradeActive, STANDARD_TAKER_FEE_RATE, tradeEntryBreakdown, tradeExecution, tradingModeLabels, type PositionAction,
  type PositionRequest, type ScoredIncreaseTrigger, type Trade, type TradeOrder, type TradingMode } from "@/lib/trading-types";
import type { AlertHistoryRow } from "@/lib/alert-history";
import { marketNumberFormatter } from "@/lib/market-number";
import { formatTradingError } from "@/lib/trading-error";
import { useRecordSelection } from "./use-record-selection";
import { useRememberedDetails } from "./use-remembered-details";
import styles from "./markets.module.css";

const formatPrice = marketNumberFormatter({ maximumSignificantDigits: 10 });
const formatOrderNumber = new Intl.NumberFormat("zh-CN", { maximumSignificantDigits: 15 }).format;
const formatPnl = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 8, signDisplay: "exceptZero" });
const formatFee = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 8 });
const formatTime = new Intl.DateTimeFormat("zh-CN", { timeZone: "Asia/Shanghai", dateStyle: "short", timeStyle: "medium" });
const PAGE_SIZE = 10;
const COLUMN_COUNT = 8;
const statusFilters = { all: "全部状态", active: "进行中", closed: "已平仓", failed: "失败" } as const;
const accountFilters = { all: "全部账户", demo: "模拟盘", live: "实盘" } as const;
const statusLabels: Record<Trade["status"], string> = {
  opening: "开仓中", open: "持仓中", closing: "平仓中", closed: "已平仓", failed: "失败",
};
const orderLabels: Record<TradeOrder["kind"], string> = {
  entry: "开仓", "add-entry": "补仓", "stop-loss": "止损", "take-profit": "止盈", exit: "平仓", "limit-exit": "限价平仓",
};
const orderStatusLabels: Record<TradeOrder["status"], string> = {
  placed: "已挂单", filled: "已成交", canceled: "已撤销", triggered: "已触发", failed: "失败",
};

function canRemoveTrade(trade: Trade) {
  return trade.status === "closed" || trade.status === "failed";
}

function unsuccessfulEntry(trade: Trade, entryPrice: number | null) {
  if (trade.status !== "failed" || trade.entryPrice != null || entryPrice != null) return;
  return trade.orders.some(({ kind, status }) => kind === "entry" && status === "canceled") ? "unfilled" : "failed";
}

function savedIncreaseTrigger(trade: Trade, alerts: readonly AlertHistoryRow[]): ScoredIncreaseTrigger | undefined {
  if (!trade.roundId) return;
  const alert = alerts.find(({ roundId, continuation, openingOrder }) => roundId === trade.roundId &&
    continuation?.addition && (continuation.tradeId ?? openingOrder?.tradeId) === trade.id);
  const score = alert?.continuation?.score?.total;
  const minimumScore = alert?.continuation?.target;
  if (alert && score != null && minimumScore != null) {
    return { alertTime: alert.time, alertLevel: alert.level, score, minimumScore };
  }
}

function orderStatus(order: TradeOrder) {
  const fill = confirmedExecution(order);
  if (order.reportedFilled != null && order.reportedFilled > (fill?.filled ?? 0)) return "成交待核对";
  if (fill && order.status === "canceled") return "部分成交，余单已撤销";
  if (fill && order.status === "placed") return "部分成交";
  if (!fill && (order.stopTriggered || order.status === "triggered")) return "已触发，成交待核对";
  if (!fill && order.status === "filled") return "成交待核对";
  if (order.status === "placed" && !order.exchangeId) return "挂单待核对";
  return orderStatusLabels[order.status];
}

function exitLabel(order: TradeOrder, spikeBatch: boolean) {
  if (order.kind === "limit-exit" && spikeBatch && order.entryIndex != null) return "分批止盈";
  if (order.spikeTrendStop) return confirmedExecution(order) ? "趋势止损平仓" : "趋势止损";
  if (order.kind === "stop-loss" && confirmedExecution(order)) return "止损平仓";
  if (order.kind === "exit") return "市价平仓";
  return orderLabels[order.kind];
}

function orderErrorReason(trade: Trade, order: TradeOrder) {
  if (!order.error || trade.error?.endsWith(order.error)) return;
  return formatTradingError(order.error, {
    mode: trade.mode, protection: order.kind === "stop-loss" || order.kind === "take-profit",
  });
}

function ExitOverview({ orders, trade, spikeBatch = false, title, showCanceledStop = false }: {
  orders: TradeOrder[]; trade: Trade; spikeBatch?: boolean; title?: string; showCanceledStop?: boolean;
}) {
  const stopHistory = [false, true].map((trend) => {
    const prices: number[] = [];
    for (const order of orders) {
      if (order.kind === "stop-loss" && Boolean(order.spikeTrendStop) === trend &&
          order.triggerPrice != null && order.status !== "failed" &&
          (order.exchangeId || confirmedExecution(order)) && prices.at(-1) !== order.triggerPrice) {
        prices.push(order.triggerPrice);
      }
    }
    return { trend, prices };
  }).filter(({ prices }) => prices.length > 1);
  const orderKey = (order: TradeOrder) => order.spikeTrendStop ? "trend" : order.kind;
  const latestByKind = new Map(orders.map((order) => [orderKey(order), order]));
  const fills = orders.filter((order) => confirmedExecution(order));
  const other = orders.filter((order) => !confirmedExecution(order) && (
    order.stopTriggered || order.reportedFilled || (order.status !== "canceled" && order.status !== "failed") ||
    (latestByKind.get(orderKey(order)) === order && (order.status === "failed" || order.kind !== "stop-loss" || showCanceledStop))
  ));
  if (fills.length === 0 && other.length === 0 && stopHistory.length === 0) return null;
  return <div className={title ? styles.tradeEntry : undefined}>
    {title && <strong>{title}</strong>}
    <dl className={styles.tradeExitOverview}>
      {[...fills, ...other].map((order, index) => {
        const fill = confirmedExecution(order);
        const outcome = orderStatus(order);
        const facts = [
          fill ? `成交 ${formatOrderNumber(fill.filled)} · 均价 ${formatOrderNumber(fill.quote / fill.filled)}`
            : order.amount > 0 && `数量 ${formatOrderNumber(order.amount)}`,
          !fill && order.limitPrice != null && `限价 ${formatOrderNumber(order.limitPrice)}`,
          order.triggerPrice != null && `触发价 ${formatOrderNumber(order.triggerPrice)}`,
          (!fill || !["已触发", "已成交"].includes(outcome)) &&
            (order.status === "canceled" && outcome === "已撤销" ? "已撤销，未见成交" : outcome),
          orderErrorReason(trade, order),
        ].filter(Boolean);
        return <div key={index}>
          <dt>{exitLabel(order, spikeBatch)}</dt>
          <dd>{facts.join(" · ")}</dd>
        </div>;
      })}
      {stopHistory.map(({ trend, prices }) => <div key={String(trend)}>
        <dt>{trend ? "趋势止损价变化" : "止损价变化"}</dt>
        <dd>{prices.map(formatOrderNumber).join(" → ")}</dd>
      </div>)}
    </dl>
  </div>;
}

function OrderDetails({ trade, alerts }: { trade: Trade; alerts: readonly AlertHistoryRow[] }) {
  const { entries, sharedExitAllocated, unallocatedExit } = tradeEntryBreakdown(trade);
  let additions = 0;
  const groups = new Map(entries.map((batch) => {
    const order = trade.orders[batch.index];
    const label = order.kind === "add-entry" ? `第 ${++additions} 次补仓` : "首单";
    return [batch.index, { ...batch, order, label, exits: [] as TradeOrder[] }] as const;
  }));
  const legacyTrigger = additions === 1 ? savedIncreaseTrigger(trade, alerts) : undefined;
  const onlyEntry = entries.length === 1 ? groups.get(entries[0].index) : undefined;
  const shared: TradeOrder[] = [];
  const unmatched: TradeOrder[] = [];
  trade.orders.forEach((order, index) => {
    if (groups.has(index)) return;
    const group = order.entryIndex == null ? onlyEntry : groups.get(order.entryIndex);
    (group?.exits ?? (order.entryIndex == null ? shared : unmatched)).push(order);
  });

  return <section className={styles.tradeEntryBreakdown} aria-label="逐笔开仓收益">
    <h4>订单明细</h4>
    <div className={styles.tradeEntryList}>
      {[...groups.values()].map(({ index, order, label, entry, exit, needsReview, fullyClosed, netPnl, exits }) => {
        const trigger = order.increaseTrigger ?? legacyTrigger;
        const reason = orderErrorReason(trade, order);
        const filledExits = exits.map(confirmedExecution).filter((fill) => fill !== null);
        const showExitTotal = exit && (filledExits.length !== 1 || filledExits[0].filled !== exit.filled);
        const status = needsReview ? "待核对" : !entry
          ? (order.status === "canceled" ? "未成交" : orderStatusLabels[order.status])
          : fullyClosed ? "已平仓" : trade.status === "closed" ? "待核对" : exit ? "部分平仓" : "未平仓";
        return <div key={index} className={styles.tradeEntry}>
          <div className={styles.tradeEntryHeader}>
            <div className={styles.tradeEntryTitle}>
              <h5>{label}</h5>
              <span className={styles.tradeStatus} data-status={status === "未平仓" || status === "部分平仓" ? "active" : order.status === "failed" ? "failed" : undefined}>
                {status}
              </span>
              {order.time != null && <time dateTime={new Date(order.time).toISOString()}>{formatTime.format(order.time)}</time>}
            </div>
            <div className={styles.tradeEntryPnl}>
              <small>已实现净盈亏 (USDT)</small>
              <strong className={netPnl === null || netPnl === 0 ? undefined : netPnl > 0 ? styles.buy : styles.sell}>
                {netPnl === null ? "—" : formatPnl.format(netPnl)}
              </strong>
            </div>
          </div>
          {order.kind === "add-entry" && <p>{trigger
            ? `长线走势评分 ${trigger.score} 分（门槛 ${trigger.minimumScore} 分） · 首报 ${trigger.alertLevel} 级 · ${formatTime.format(trigger.alertTime)}`
            : "历史记录缺少补仓触发评分"}</p>}
          <dl className={styles.tradeDetailGrid}>
            <div><dt>{entry ? "开仓成交" : "计划开仓"}</dt><dd>{entry
              ? `${formatOrderNumber(entry.filled)} · 均价 ${formatOrderNumber(entry.quote / entry.filled)}`
              : order.amount > 0 ? formatOrderNumber(order.amount) : "—"}{!entry && order.limitPrice != null && <> · 限价 {formatOrderNumber(order.limitPrice)}</>}</dd></div>
            {showExitTotal && <div><dt>累计平仓</dt><dd>{formatOrderNumber(exit.filled)} · 均价 {formatOrderNumber(exit.quote / exit.filled)}</dd></div>}
          </dl>
          {reason && <p>{reason}</p>}
          <ExitOverview orders={exits} trade={trade} spikeBatch={!!order.spikeExit} showCanceledStop={!!entry && !fullyClosed && isTradeActive(trade)} />
        </div>;
      })}
      <ExitOverview orders={shared} trade={trade} title="整仓平仓订单" showCanceledStop={isTradeActive(trade)} />
      <ExitOverview orders={unmatched} trade={trade} title="归属待核对" />
    </div>
    {sharedExitAllocated && <p>整仓平仓成交额按各笔剩余数量比例分摊。</p>}
    {unallocatedExit && <p>部分平仓成交待核对归属，逐笔盈亏仅计入已匹配成交。</p>}
  </section>;
}

export function TradeDetails({ trade, execution, alerts = [] }: {
  trade: Trade; execution: ReturnType<typeof tradeExecution>; alerts?: readonly AlertHistoryRow[];
}) {
  const { entryFee, exitFee } = execution;
  const entryResult = unsuccessfulEntry(trade, execution.entryPrice);
  const errorReason = trade.error ? formatTradingError(trade.error, { mode: trade.mode }) : undefined;
  return (
    <>
      {trade.orders.length > 0 && <OrderDetails trade={trade} alerts={alerts} />}
      <dl className={`${styles.tradeDetailGrid} ${styles.tradeOverview}`}>
        <div><dt>策略</dt><dd>{trade.strategy.name}</dd></div>
        <div><dt>{entryResult ? "计划数量 / 金额 (USDT)" : "数量 / 金额 (USDT)"}</dt><dd>{trade.amount} / {formatPrice(trade.notional)}</dd></div>
        {trade.lastSpikeLevel == null && <div><dt>止损 / 止盈触发价</dt><dd>{formatPrice(trade.stopLoss ?? undefined)} / {formatPrice(trade.takeProfit ?? undefined)}</dd></div>}
        {trade.spikeTrend && trade.orders.some((order) => (order.spikeSplit?.trend ?? 0) > 0) &&
          <div><dt>趋势止损回撤</dt><dd>{formatOrderNumber(trade.spikeTrend.drawdownPercent)}%</dd></div>}
        {trade.pendingLimitExitPercent != null && <div><dt>自动出场</dt><dd>正在核对并挂单，后台会自动处理</dd></div>}
        <div><dt>开仓手续费 (USDT)</dt><dd>{entryFee === null ? "—" : formatFee.format(entryFee)}</dd></div>
        <div><dt>平仓手续费 (USDT)</dt><dd>{exitFee === null ? "—" : formatFee.format(exitFee)}</dd></div>
        {isTradeActive(trade) && trade.deadline != null && <div><dt>到期时间</dt><dd>{formatTime.format(trade.deadline)}</dd></div>}
        {trade.closedAt != null && <div><dt>{entryResult === "failed" ? "失败时间" : entryResult === "unfilled" ? "结束时间" : "平仓时间"}</dt><dd>{formatTime.format(trade.closedAt)}</dd></div>}
        {trade.exitReason && <div><dt>平仓原因</dt><dd>{trade.exitReason}</dd></div>}
        {trade.note && <div><dt>备注</dt><dd>{trade.note}</dd></div>}
        {errorReason && <div className={styles.tradeErrorDetail}><dt>{trade.status === "failed" && entryResult !== "unfilled" ? "失败原因" : "详情"}</dt><dd>{errorReason}</dd></div>}
        {trade.error && trade.error !== errorReason && <div className={styles.tradeErrorDetail}><dt>原始错误</dt><dd>{trade.error}</dd></div>}
      </dl>
    </>
  );
}

export function PositionControls({ trade, disabled, onManage }: {
  trade: Trade;
  disabled: boolean;
  onManage: (action: PositionAction) => Promise<unknown>;
}) {
  const [feedback, setFeedback] = useState<{ error: boolean; text: string } | null>(null);
  const order = trade.orders.findLast((order) => order.kind === "limit-exit" && order.status === "placed");
  const label = trade.side === "long" ? "限价平多" : "限价平空";

  async function manage(action: PositionAction, success: string, form?: HTMLFormElement) {
    setFeedback(null);
    try {
      await onManage(action);
      setFeedback({ error: false, text: success });
      form?.reset();
    } catch (caught) {
      setFeedback({ error: true, text: caught instanceof Error ? caught.message : "持仓操作失败。" });
    }
  }

  function submitLimit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const price = Number(new FormData(form).get("price"));
    if (!Number.isFinite(price) || price <= 0) {
      setFeedback({ error: true, text: "请输入大于 0 的平仓限价。" });
      return;
    }
    if (!window.confirm(`确认以限价 ${price} USDT 对 ${trade.symbol} 提交${label}单（${tradingModeLabels[trade.mode]}）？`)) return;
    void manage({ action: "limit-close", price }, "已提交限价平仓单，请查看订单明细。", form);
  }

  function submitProtection(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const fields = new FormData(form);
    const stop = fields.get("stopLossPrice");
    const take = fields.get("takeProfitPrice");
    const stopLossPrice = stop ? Number(stop) : undefined;
    const takeProfitPrice = take ? Number(take) : undefined;
    if ((stopLossPrice === undefined && takeProfitPrice === undefined) ||
        [stopLossPrice, takeProfitPrice].some((price) => price !== undefined && (!Number.isFinite(price) || price <= 0))) {
      setFeedback({ error: true, text: "请至少输入一个大于 0 的触发价。" });
      return;
    }
    void manage({ action: "set-protection", stopLossPrice, takeProfitPrice }, "币安保护单已更新。", form);
  }

  return <section className={styles.tradePositionControls} aria-label={`${trade.symbol} 持仓管理`}>
    {order ? <div className={styles.tradeActions}>
      <span>{label} {formatPrice(order.limitPrice ?? undefined)} USDT · {order.execution ? `已成交 ${order.execution.filled} / ` : ""}{order.amount}</span>
      <button type="button" disabled={disabled} onClick={() => void manage({ action: "cancel-limit-close" }, "已核对限价单终态，请查看订单明细。")}>撤销限价平仓单</button>
    </div> : <form className={styles.monitorForm} onSubmit={submitLimit}>
      <label>平仓限价（USDT） <input name="price" type="number" min={0} step="any" required disabled={disabled} /></label>
      <button type="submit" disabled={disabled}>{label}</button>
    </form>}
    <form className={styles.monitorForm} onSubmit={submitProtection}>
      <label>止损触发价 <input name="stopLossPrice" type="number" min={0} step="any" disabled={disabled}
        placeholder={trade.stopLoss?.toString()} /></label>
      <label>止盈触发价 <input name="takeProfitPrice" type="number" min={0} step="any" disabled={disabled}
        placeholder={trade.takeProfit?.toString()} /></label>
      <button type="submit" disabled={disabled}>设置止损止盈</button>
    </form>
    <small>限价单针对当前剩余仓位。{trade.deadline != null && "持仓到期时，系统撤销未完成的限价单并市价平仓。"}</small>
    <small>止损和止盈按标记价触发，平掉对应方向的剩余仓位。只填写要修改的触发价，单位为 USDT。</small>
    {feedback && <div role={feedback.error ? "alert" : "status"}>{feedback.text}</div>}
  </section>;
}

export default function TradeRecords({ trades, alerts, activeMode, accountRevision, canDelete, onDelete, onClose, onManage }: {
  trades: readonly Trade[];
  alerts?: readonly AlertHistoryRow[];
  activeMode: TradingMode;
  accountRevision?: string;
  canDelete: boolean;
  onDelete: (ids: readonly string[]) => Promise<void>;
  onClose: (tradeId: string) => Promise<unknown>;
  onManage: (request: PositionRequest) => Promise<unknown>;
}) {
  const details = useRememberedDetails("trade-records");
  const [closing, setClosing] = useState<string | null>(null);
  const [managing, setManaging] = useState(false);
  const [closeError, setCloseError] = useState("");
  const [symbol, setSymbol] = useState("");
  const [status, setStatus] = useState<keyof typeof statusFilters>("all");
  const [account, setAccount] = useState<keyof typeof accountFilters>("all");
  const [page, setPage] = useState(1);
  const [expanded, setExpanded] = useState<string | null>(null);
  const detailId = useId();
  const active = trades.filter(isTradeActive).length;
  const search = symbol.trim().toUpperCase();
  const filtered = trades.filter((trade) =>
    trade.symbol.toUpperCase().includes(search) &&
    (status === "all" || (status === "active" ? isTradeActive(trade) : trade.status === status)) &&
    (account === "all" || trade.mode === account),
  );
  const pageCount = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  const currentPage = Math.min(page, pageCount);
  const start = (currentPage - 1) * PAGE_SIZE;
  const visible = filtered.slice(start, start + PAGE_SIZE);
  const removable = filtered.filter(canRemoveTrade);
  const canSelect = canDelete && closing === null && !managing;
  const { selected, count, deleting, error, deletedCount, allSelected, partlySelected, select, selectAll, deleteSelected } =
    useRecordSelection(removable, (trade) => trade.id, {
      label: "下单记录", canDelete: canSelect,
      onDelete: (rows) => onDelete(rows.map(({ id }) => id)),
      confirmation: " 此操作仅删除本地下单记录。",
    });

  function resetView() {
    setPage(1);
    setExpanded(null);
    selectAll(false);
  }

  async function close(trade: Trade) {
    if (!window.confirm(`确认按市价平掉 ${trade.symbol} ${trade.side === "long" ? "多仓" : "空仓"}（${tradingModeLabels[trade.mode]}）？`)) return;
    setClosing(trade.id);
    setCloseError("");
    try {
      await onClose(trade.id);
    } catch (caught) {
      setCloseError(caught instanceof Error ? caught.message : "平仓失败。");
    } finally {
      setClosing(null);
    }
  }

  async function manage(tradeId: string, action: PositionAction) {
    if (!accountRevision) throw new Error("请重新读取币安账号状态。");
    setManaging(true);
    try {
      return await onManage({ ...action, tradeId, accountRevision });
    } finally {
      setManaging(false);
    }
  }

  return (
    <details className={styles.monitorFeature} {...details}>
      <summary className={styles.monitorSummary}>
        <h3>下单记录 <small>{trades.length} 条{active ? ` · ${active} 笔进行中` : ""}</small></h3>
      </summary>
      <div className={styles.monitorBody}>
        {trades.length > 0 && (
          <div className={styles.tradeToolbar}>
            <div className={styles.tradeFilters}>
              <input aria-label="搜索交易对" placeholder="搜索交易对" type="search" value={symbol} disabled={deleting}
                onChange={(event) => { setSymbol(event.currentTarget.value); resetView(); }} />
              <select aria-label="筛选下单状态" value={status} disabled={deleting}
                onChange={(event) => { setStatus(event.currentTarget.value as typeof status); resetView(); }}>
                {Object.entries(statusFilters).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
              </select>
              <select aria-label="筛选账户" value={account} disabled={deleting}
                onChange={(event) => { setAccount(event.currentTarget.value as typeof account); resetView(); }}>
                {Object.entries(accountFilters).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
              </select>
            </div>
            <div className={styles.alertActions}>
              <span>已选 {count} 条</span>
              <button type="button" disabled={!canSelect || deleting || count === 0} onClick={() => void deleteSelected()}>
                {deleting ? "正在删除…" : "删除选中记录"}
              </button>
            </div>
          </div>
        )}
        {closeError && <p role="alert">{closeError}</p>}
        {error && <p role="alert">{error}</p>}
        {deletedCount > 0 && <p role="status">已删除 {deletedCount} 条下单记录。</p>}
        <div className={styles.tableScroll}>
          <table className={`${styles.alertTable} ${styles.tradeTable}`}>
            <thead><tr>
              <th scope="col">
                <label className={styles.alertSelectAll}>
                  <input type="checkbox" checked={allSelected} disabled={!canSelect || deleting || removable.length === 0}
                    aria-label="全选筛选结果中所有已结束的下单记录"
                    title="全选筛选结果中的已结束记录，包含其他页"
                    ref={(input) => { if (input) input.indeterminate = partlySelected; }}
                    onChange={(event) => selectAll(event.currentTarget.checked)} />
                  全选{pageCount > 1 ? "（跨页）" : ""}
                </label>
              </th>
              <th scope="col">交易对</th>
              <th scope="col">状态</th>
              <th scope="col" className={styles.tradeNumeric}>净盈亏 (USDT)</th>
              <th scope="col">实际成交均价</th>
              <th scope="col" className={styles.tradeNumeric}>手续费 (USDT)</th>
              <th scope="col">开仓时间</th>
              <th scope="col">操作</th>
            </tr></thead>
            <tbody>
              {visible.length === 0 && (
                <tr><td colSpan={COLUMN_COUNT} className={styles.emptyTableCell}>
                  <span role="status">{trades.length === 0 ? "暂无下单记录。" : "没有符合筛选条件的下单记录。"}</span>
                </td></tr>
              )}
              {visible.map((trade) => {
                const execution = tradeExecution(trade);
                const { entryPrice, exitPrice, entryFee, exitFee, netPnl } = execution;
                const entryResult = unsuccessfulEntry(trade, entryPrice);
                const fee = entryFee === null && exitFee === null ? null : (entryFee ?? 0) + (exitFee ?? 0);
                const canRemove = canRemoveTrade(trade);
                const isExpanded = expanded === trade.id;
                const manageable = trade.status === "open" && activeMode === trade.mode && !!accountRevision && trade.pendingLimitExitPercent == null;
                const confirmingEntry = trade.status === "opening" && trade.pendingLimitExitPercent != null;
                return <Fragment key={trade.id}>
                  <tr className={styles.tradeRow}>
                    <td>
                      <input type="checkbox" checked={canRemove && selected.has(trade.id)}
                        disabled={!canSelect || deleting || !canRemove}
                        aria-label={`选择 ${trade.symbol} ${formatTime.format(trade.openedAt)} 的下单记录`}
                        onChange={(event) => select(trade.id, event.currentTarget.checked)} />
                    </td>
                    <th scope="row">
                      <strong>{trade.symbol}</strong>
                      <div className={styles.tradeMeta}>
                        <span>{trade.side === "long" ? "做多" : "做空"} · {trade.leverage}x</span>
                        <span className={trade.mode === "live" ? styles.tradingLive : styles.tradingDemo}>{tradingModeLabels[trade.mode]}</span>
                      </div>
                    </th>
                    <td><span className={styles.tradeStatus} data-status={isTradeActive(trade) ? "active" : trade.status}>
                      {entryResult === "failed" ? "开仓失败" : entryResult === "unfilled" ? "未成交" : statusLabels[trade.status]}</span></td>
                    <td className={styles.tradeNumeric}>
                      <strong className={netPnl === null || netPnl === 0 ? undefined : netPnl > 0 ? styles.buy : styles.sell}>
                        {netPnl === null ? "—" : formatPnl.format(netPnl)}
                      </strong>
                    </td>
                    <td className={styles.tradePrices}>
                      <div><small>开仓</small>{formatPrice(entryPrice ?? undefined)}</div>
                      <div><small>平仓</small>{formatPrice(exitPrice ?? undefined)}</div>
                    </td>
                    <td className={styles.tradeNumeric}>{fee === null ? "—" : formatFee.format(fee)}</td>
                    <td><time dateTime={new Date(trade.openedAt).toISOString()}>{formatTime.format(trade.openedAt)}</time></td>
                    <td>
                      <div className={styles.tradeActions}>
                        <button type="button" aria-expanded={isExpanded} aria-controls={isExpanded ? detailId : undefined}
                          onClick={() => setExpanded(isExpanded ? null : trade.id)}>
                          {isExpanded ? "收起" : manageable && trade.lastSpikeLevel == null ? "管理持仓" : "详情"}
                        </button>
                        {isTradeActive(trade) && <button type="button" className={styles.tradingClose}
                          disabled={deleting || closing !== null || managing || confirmingEntry || activeMode !== trade.mode} onClick={() => void close(trade)}>
                          {closing === trade.id ? "平仓中…" : "市价平仓"}
                        </button>}
                      </div>
                    </td>
                  </tr>
                  {isExpanded && <tr><td id={detailId} colSpan={COLUMN_COUNT} className={styles.tradeDetailCell}>
                    {manageable && trade.lastSpikeLevel == null && <PositionControls trade={trade} disabled={deleting || closing !== null || managing}
                      onManage={(action) => manage(trade.id, action)} />}
                    <TradeDetails trade={trade} execution={execution} alerts={alerts} />
                  </td></tr>}
                </Fragment>;
              })}
            </tbody>
          </table>
        </div>
        {filtered.length > 0 && (
          <div className={styles.tradePagination}>
            <span role="status">第 {start + 1}–{start + visible.length} 条，共 {filtered.length} 条</span>
            {pageCount > 1 && <div>
              <button type="button" disabled={currentPage === 1} onClick={() => { setPage(currentPage - 1); setExpanded(null); }}>上一页</button>
              <button type="button" disabled={currentPage === pageCount} onClick={() => { setPage(currentPage + 1); setExpanded(null); }}>下一页</button>
            </div>}
          </div>
        )}
        <p className={styles.tradeFeeNote}>手续费汇总已核实的成交，按普通用户 Taker 费率 {(STANDARD_TAKER_FEE_RATE * 100).toFixed(2)}% 估算。
          净盈亏扣除开仓和平仓手续费，未计资金费。</p>
      </div>
    </details>
  );
}
