"use client";

import { Fragment, useState, type FormEvent } from "react";
import { confirmedExecution, isTradeActive, realizedTrade, summarizeTrades, STANDARD_TAKER_FEE_RATE, tradeEntryBreakdown, tradeExecution, tradingModeLabels, type PositionAction,
  type PositionRequest, type ScoredIncreaseTrigger, type Trade, type TradeOrder, type TradingMode } from "@/lib/trading-types";
import { matchesRecord, relatedTrade, type AlertHistoryRow } from "@/lib/alert-history";
import { marketNumberFormatter } from "@/lib/market-number";
import { describeTradingError, formatTradingError } from "@/lib/trading-error";
import { useRecordSelection } from "./use-record-selection";
import { useRememberedDetails } from "./use-remembered-details";
import { marketRequestError } from "@/lib/market-response";
import RecordDialog from "./record-dialog";
import styles from "./markets.module.css";

const formatPrice = marketNumberFormatter({ maximumSignificantDigits: 10 });
const formatOrderNumber = new Intl.NumberFormat("zh-CN", { maximumSignificantDigits: 15 }).format;
const formatPnl = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 8, signDisplay: "exceptZero" });
const formatFee = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 8 });
const formatTime = new Intl.DateTimeFormat("zh-CN", { timeZone: "Asia/Shanghai", dateStyle: "short", timeStyle: "medium" });
const PAGE_SIZE = 10;
const COLUMN_COUNT = 8;
const statusFilters = { all: "全部状态", active: "进行中", closed: "已平仓", failed: "失败", skipped: "已跳过开仓", unfilled: "未成交" } as const;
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
  if (!order.error || trade.error?.endsWith(order.error) || (trade.status === "failed" && !trade.error && order.kind === "entry")) return;
  return formatTradingError(order.error, {
    mode: trade.mode, limitPrice: order.limitPrice, protection: order.kind === "stop-loss" || order.kind === "take-profit",
  });
}

function ExitOverview({ orders, trade, spikeBatch = false, title, showCanceledStop = false }: {
  orders: TradeOrder[]; trade: Trade; spikeBatch?: boolean; title?: string; showCanceledStop?: boolean;
}) {
  const stopHistory = [false, true].map((trend) => {
    const changes: { price: number; time: number }[] = [];
    for (const order of orders) {
      if (order.kind === "stop-loss" && Boolean(order.spikeTrendStop) === trend &&
          order.triggerPrice != null && order.status !== "failed" &&
          (order.exchangeId || confirmedExecution(order)) && changes.at(-1)?.price !== order.triggerPrice) {
        changes.push({ price: order.triggerPrice, time: order.time });
      }
    }
    return { trend, changes };
  }).filter(({ changes }) => changes.length > 1);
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
        const reason = orderErrorReason(trade, order);
        const facts = [
          fill ? `成交 ${formatOrderNumber(fill.filled)} · 均价 ${formatOrderNumber(fill.quote / fill.filled)}`
            : order.amount > 0 && `数量 ${formatOrderNumber(order.amount)}`,
          !fill && order.limitPrice != null && `限价 ${formatOrderNumber(order.limitPrice)}`,
          order.triggerPrice != null && `触发价 ${formatOrderNumber(order.triggerPrice)}`,
          (!fill || !["已触发", "已成交"].includes(outcome)) &&
            (order.status === "canceled" && outcome === "已撤销" ? "已撤销，未见成交" : outcome),
          reason,
          reason && order.error && reason !== order.error && `原始错误：${order.error}`,
        ].filter(Boolean);
        return <div key={index}>
          <dt>{exitLabel(order, spikeBatch)}</dt>
          <dd>{facts.join(" · ")}</dd>
        </div>;
      })}
      {stopHistory.map(({ trend, changes }) => <div key={String(trend)}>
        <dt>{trend ? "趋势止损历史" : trade.spikeTrend ? "阶梯止损历史" : "止损历史"}</dt>
        <dd><details className={styles.stopHistory}>
          <summary>调整 {changes.length - 1} 次 · {(changes.length <= 3 ? changes : [changes[0], changes.at(-1)!])
            .map(({ price }) => formatOrderNumber(price)).join(" → ")}</summary>
          <ol>{changes.map(({ price, time }, index) => <li key={index}>
            <span>{index ? `第 ${index} 次` : "初始"}</span>
            <span>{time != null ? formatTime.format(time) : "时间未知"}</span>
            <strong>{formatOrderNumber(price)}</strong>
          </li>)}</ol>
        </details></dd>
      </div>)}
    </dl>
  </div>;
}

function OrderDetails({ trade, alerts }: { trade: Trade; alerts: readonly AlertHistoryRow[] }) {
  const { entries, sharedExitAllocated, unallocatedExit } = tradeEntryBreakdown(trade);
  let additions = 0;
  const groups = new Map(entries.map((batch) => {
    const order = trade.orders[batch.index];
    const label = order.kind === "add-entry" || order.increaseTrigger ? `第 ${++additions} 次补仓` : "首单";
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
          ? (order.status === "canceled" ? "未成交" : order.kind === "entry" && tradeFailure(trade)?.skipped ? "已跳过开仓" : orderStatusLabels[order.status])
          : fullyClosed ? "已平仓" : trade.status === "closed" ? "待核对" : exit ? "部分平仓" : "未平仓";
        return <div key={index} className={styles.tradeEntry}>
          <div className={styles.tradeEntryHeader}>
            <div className={styles.tradeEntryTitle}>
              <h5>{label}</h5>
              <span className={styles.tradeStatus} data-status={status === "已跳过开仓" ? "skipped" : status === "未平仓" || status === "部分平仓" ? "active" : order.status === "failed" ? "failed" : undefined}>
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
          {(order.kind === "add-entry" || order.increaseTrigger) && <p>{trigger
            ? `长线走势评分 ${trigger.score} 分（门槛 ${trigger.minimumScore} 分） · 首报 ${trigger.alertLevel} 级 · ${formatTime.format(trigger.alertTime)}`
            : "历史记录缺少补仓触发评分"}</p>}
          <dl className={styles.tradeDetailGrid}>
            <div><dt>{entry ? "开仓成交" : "计划开仓"}</dt><dd>{entry
              ? `${formatOrderNumber(entry.filled)} · 均价 ${formatOrderNumber(entry.quote / entry.filled)}`
              : order.amount > 0 ? formatOrderNumber(order.amount) : "—"}{!entry && order.limitPrice != null && <> · 限价 {formatOrderNumber(order.limitPrice)}</>}</dd></div>
            {showExitTotal && <div><dt>累计平仓</dt><dd>{formatOrderNumber(exit.filled)} · 均价 {formatOrderNumber(exit.quote / exit.filled)}</dd></div>}
          </dl>
          {reason && <p>{reason}</p>}
          {reason && order.error && reason !== order.error && <p>原始错误：{order.error}</p>}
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

const legacyMismatch = "交易所持仓数量与分批成交记录不符，等待核对。";

function positionWarning(trade: Trade) {
  if (!isTradeActive(trade)) return;
  const check = trade.positionCheck;
  if (!check) return trade.error === legacyMismatch ? "曾有持仓核对告警，旧记录未保存币安数量，等待重新核对" : undefined;
  if (check.actual == null) return "未能读取币安持仓数量";
  if ((trade.side === "long" ? 1 : -1) * check.actual < 0) return "币安持仓方向与本地记录相反";
  const delta = Math.abs(check.actual) - check.expected;
  const unit = trade.unifiedSymbol?.split("/")[0] || trade.symbol.replace(/USDT$/, "");
  return "持仓数量不一致，币安比本地" + (delta > 0 ? "多 " : "少 ") + formatOrderNumber(Number(Math.abs(delta).toPrecision(12))) + " " + unit;
}

function PositionWarning({ trade }: { trade: Trade }) {
  const title = positionWarning(trade);
  if (!title) return null;
  const check = trade.positionCheck;
  const unit = trade.unifiedSymbol?.split("/")[0] || trade.symbol.replace(/USDT$/, "");
  return <section className={styles.positionWarning} aria-label="持仓核对">
    <strong>{trade.symbol} · {title}</strong>
    {check && <>
      <div>
        <span>本地应剩 {formatOrderNumber(check.expected)} {unit}（{trade.side === "long" ? "多仓" : "空仓"}）</span>
        <span>币安返回 {check.actual == null ? "未取得" : formatOrderNumber(Math.abs(check.actual)) + " " + unit + (check.actual < 0 ? "（空仓）" : "（多仓）")}</span>
        <span>核对时间 {formatTime.format(check.checkedAt)}（北京）</span>
      </div>
      <p>{check.actual == null
        ? "可能是网络超时或接口异常，尚无法判断数量是否一致。"
        : "本地按开仓和补仓数量减去已平仓数量计算。可能是成交或持仓数据尚未同步，也可能是在程序外调整过仓位。"}</p>
      <p>本轮暂缓自动调整保护单。后台重新核对一致后会自动解除提示。若持续出现，请核对币安{tradingModeLabels[trade.mode]}的持仓和成交明细。</p>
    </>}
  </section>;
}

function tradeFailure(trade: Trade) {
  const entry = trade.orders.find((order) => order.kind === "entry");
  const error = trade.error || (trade.status === "failed" && entry?.error);
  if (!error || (error === legacyMismatch && isTradeActive(trade))) return;
  const source = trade.orders.findLast((order) => order.error && error.endsWith(order.error));
  return describeTradingError(error, {
    mode: trade.mode,
    opening: trade.status === "failed" && trade.entryPrice == null,
    limitPrice: source?.limitPrice ?? (error.startsWith("开仓失败") ? entry?.limitPrice : null),
    protection: source?.kind === "stop-loss" || source?.kind === "take-profit",
  });
}

function recordStatus(trade: Trade) {
  if (trade.status !== "failed") return trade.status;
  const entry = unsuccessfulEntry(trade, tradeExecution(trade).entryPrice);
  if (entry === "unfilled") return "unfilled";
  return entry === "failed" && tradeFailure(trade)?.skipped ? "skipped" : "failed";
}

export function TradeDetails({ trade, execution, alerts = [] }: {
  trade: Trade; execution: ReturnType<typeof tradeExecution>; alerts?: readonly AlertHistoryRow[];
}) {
  const { entryFee, exitFee } = execution;
  const entryResult = unsuccessfulEntry(trade, execution.entryPrice);
  const failure = tradeFailure(trade);
  const errorReason = failure?.message;
  const rawError = trade.error || (entryResult === "failed" && trade.orders.find((order) => order.kind === "entry")?.error);
  return (
    <>
      <PositionWarning trade={trade} />
      {trade.spikeTrend && <div className={styles.stopHelp}>
        <strong>止损可独立上移，无需等告警升级</strong>
        <p>阶梯止损每 30 秒检查成交价。窗口最低价高于门槛时跟到门槛，跌破后收回时跟到窗口最低价。</p>
        <p>趋势止损跟随开仓以来已收盘的 1 分钟标记价，回撤比例为 {formatOrderNumber(trade.spikeTrend.drawdownPercent)}%。
          {trade.spikeTrend.highestClose != null && <>最高收盘标记价 {formatOrderNumber(trade.spikeTrend.highestClose)} ×
            （1 − {formatOrderNumber(trade.spikeTrend.drawdownPercent)}%）= {formatOrderNumber(trade.spikeTrend.highestClose * (1 - trade.spikeTrend.drawdownPercent / 100))}，按价格步长向下取整。</>}
        </p>
        <p>各批次分别记录止损调整。展开调整次数可查看每次挂单的北京时间和止损价。</p>
      </div>}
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
        {trade.closedAt != null && <div><dt>{failure?.skipped ? "跳过时间" : entryResult === "failed" ? "失败时间" : entryResult === "unfilled" ? "结束时间" : "平仓时间"}</dt><dd>{formatTime.format(trade.closedAt)}</dd></div>}
        {trade.exitReason && <div><dt>平仓原因</dt><dd>{trade.exitReason}</dd></div>}
        {trade.note && <div><dt>备注</dt><dd>{trade.note}</dd></div>}
        {errorReason && <div className={styles.tradeErrorDetail}><dt>{failure?.skipped ? "跳过原因" : trade.status === "failed" && entryResult !== "unfilled" ? "失败原因" : "详情"}</dt><dd>{errorReason}</dd></div>}
        {failure?.hint && <div className={styles.tradeErrorDetail}><dt>处理提示</dt><dd>{failure.hint}</dd></div>}
        {rawError && rawError !== errorReason && <div className={styles.tradeErrorDetail}><dt>原始错误</dt><dd>{rawError}</dd></div>}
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
      const operation = { "limit-close": "限价平仓", "cancel-limit-close": "撤销平仓单", "set-protection": "设置止盈止损" }[action.action];
      setFeedback({ error: true, text: formatTradingError(marketRequestError(caught, `${trade.symbol} ${operation}`, true),
        { mode: trade.mode, protection: action.action === "set-protection", limitPrice: action.action === "limit-close" ? action.price : null }) });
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

function strategyKey(trade: Trade) {
  return trade.strategy?.id || trade.strategy?.name || "unknown";
}

function accountKey(trade: Trade) {
  return trade.mode + ":" + (trade.accountTag ?? "unknown");
}

function PnlAmount({ value }: { value: number | null }) {
  return <strong className={!value ? undefined : value > 0 ? styles.buy : styles.sell}>
    {value === null ? "—" : formatPnl.format(value)}
  </strong>;
}

function PnlSummary({ trades }: { trades: readonly Trade[] }) {
  const stats = summarizeTrades(trades);
  const checks = trades.filter((trade) => positionWarning(trade));
  const warnings = trades.filter((trade) => isTradeActive(trade) && trade.error && trade.error !== legacyMismatch);
  const mixed = trades.some(({ mode }) => mode === "live") && trades.some(({ mode }) => mode === "demo");
  return <section className={styles.pnlSummary} aria-label="盈亏统计">
    <div className={styles.pnlHeading}>
      <h4>盈亏统计 · USDT</h4>
      <span>{mixed && "模拟盘与实盘合计 · "}共 {stats.total} 条 · 进行中 {stats.active} 笔</span>
    </div>
    <dl>
      <div><dt>已实现净盈亏</dt><dd><PnlAmount value={stats.pnl} /></dd></div>
      <div><dt>累计盈利</dt><dd><PnlAmount value={stats.profit} /></dd></div>
      <div><dt>累计亏损</dt><dd><PnlAmount value={stats.loss} /></dd></div>
    </dl>
    <dl>
      <div><dt>已平仓净盈亏 · {stats.closed} 笔</dt><dd><PnlAmount value={stats.closedPnl} /></dd></div>
      <div><dt>部分平仓已实现 · {stats.partial} 笔</dt><dd><PnlAmount value={stats.partialPnl} /></dd></div>
      <div><dt>已扣手续费（估算）</dt><dd>{stats.fees === null ? "—" : formatFee.format(stats.fees)}</dd></div>
      <div><dt>已平仓胜率</dt><dd>{stats.winRate === null ? "—" : (stats.winRate * 100).toFixed(2) + "%"}</dd>
        <small>{stats.wins} 盈 · {stats.losses} 亏 · {stats.flat} 平</small></div>
    </dl>
    {checks.map((trade) => <PositionWarning key={trade.id} trade={trade} />)}
    {warnings.length > 0 && <p role="status">{warnings.map(({ symbol }) => symbol).join("、")} 有持仓告警，请查看对应行。统计仅计入已核实的平仓成交。</p>}
    {stats.pending > 0 && <p role="status">{stats.pending} 笔成交待核对，未确认的部分暂未计入。</p>}
    <small>按北京时间开仓日期筛选。每笔交易的已实现净盈亏按正负分别计入累计盈利和累计亏损。仅计已平掉的数量，开平仓各按 {STANDARD_TAKER_FEE_RATE * 100}% 估算手续费，不含浮动盈亏和资金费。胜率只计成交完整的已平仓交易。</small>
  </section>;
}

export default function TradeRecords({ trades, historyNotice, alerts, activeMode, accountRevision, canDelete, onDelete, onClose, onManage, onViewAlerts }: {
  historyNotice?: string;
  onViewAlerts?: (trade: Trade) => void;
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
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [strategy, setStrategy] = useState("all");
  const [status, setStatus] = useState<keyof typeof statusFilters>("all");
  const [account, setAccount] = useState("all");
  const [page, setPage] = useState(1);
  const [expanded, setExpanded] = useState<string | null>(null);
  const currentTrade = trades.find(({ id }) => id === expanded);
  const active = trades.filter(isTradeActive).length;
  const alertCounts = new Map<string, number>();
  for (const row of alerts ?? []) {
    const linked = relatedTrade(row, trades);
    if (linked) alertCounts.set(linked.id, (alertCounts.get(linked.id) ?? 0) + 1);
  }
  const strategies = new Map<string, string>();
  const accounts = new Map<string, string>();
  for (const trade of trades) {
    if (!strategies.has(strategyKey(trade))) strategies.set(strategyKey(trade), trade.strategy?.name || trade.strategy?.id || "未标注策略");
    accounts.set(accountKey(trade), tradingModeLabels[trade.mode] + " · " + (trade.accountTag ?? "无账户标识"));
  }
  const since = from ? Date.parse(from + "T00:00:00+08:00") : -Infinity;
  const until = to ? Date.parse(to + "T00:00:00+08:00") + 86_400_000 : Infinity;
  const invalidRange = !(since < until);
  const filtered = trades.filter((trade) =>
    matchesRecord(trade.symbol, trade.openedAt, symbol, "") &&
    trade.openedAt >= since && trade.openedAt < until &&
    (strategy === "all" || strategyKey(trade) === strategy) &&
    (status === "all" || (status === "active" ? isTradeActive(trade) : recordStatus(trade) === status)) &&
    (account === "all" || trade.mode === account || accountKey(trade) === account),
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
      setCloseError(formatTradingError(marketRequestError(caught, `${trade.symbol} 市价平仓`, true), { mode: trade.mode }));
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
              <select aria-label="筛选策略" value={strategy} disabled={deleting}
                onChange={(event) => { setStrategy(event.currentTarget.value); resetView(); }}>
                <option value="all">全部策略</option>
                {strategy !== "all" && !strategies.has(strategy) && <option value={strategy}>所选策略暂无记录</option>}
                {Array.from(strategies, ([id, name]) => <option key={id} value={id}>{name}</option>)}
              </select>
              <div className={styles.tradeDates}>
                <span>开仓日期（北京）</span>
                <input type="date" aria-label="开仓开始日期（北京时间）" value={from} disabled={deleting}
                  onChange={(event) => { setFrom(event.target.value); resetView(); }} />
                <span>至</span>
                <input type="date" aria-label="开仓结束日期（北京时间）" value={to} disabled={deleting}
                  onChange={(event) => { setTo(event.target.value); resetView(); }} />
              </div>
              <select aria-label="筛选下单状态" value={status} disabled={deleting}
                onChange={(event) => { setStatus(event.currentTarget.value as typeof status); resetView(); }}>
                {Object.entries(statusFilters).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
              </select>
              <select aria-label="筛选账户" value={account} disabled={deleting}
                onChange={(event) => { setAccount(event.currentTarget.value); resetView(); }}>
                {Object.entries(accountFilters).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
                {account.includes(":") && !accounts.has(account) && <option value={account}>所选账户暂无记录</option>}
                {Array.from(accounts, ([id, label]) => <option key={id} value={id}>{label}</option>)}
              </select>
              <button type="button" disabled={deleting || (!symbol && !from && !to && strategy === "all" && status === "all" && account === "all")}
                onClick={() => { setSymbol(""); setFrom(""); setTo(""); setStrategy("all"); setStatus("all"); setAccount("all"); resetView(); }}>清空筛选</button>
              <span role="status">匹配 {filtered.length} / {trades.length} 条</span>
            </div>
            <div className={styles.alertActions}>
              <span>已选 {count} 条{count > 100 && "，每次最多删除 100 条，请缩小筛选范围"}</span>
              <button type="button" disabled={!canSelect || deleting || count === 0 || count > 100} onClick={() => void deleteSelected()}>
                {deleting ? "正在删除…" : "删除选中记录"}
              </button>
            </div>
          </div>
        )}
        {invalidRange ? <p role="alert">开始日期不能晚于结束日期，请调整开仓日期。</p>
          : historyNotice ? <p role="status">{historyNotice}</p> : <PnlSummary trades={filtered} />}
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
                const { entryPrice, exitPrice, entryFee, exitFee } = execution;
                const realized = realizedTrade(trade, execution);
                const entryResult = unsuccessfulEntry(trade, entryPrice);
                const failure = tradeFailure(trade);
                const skipped = entryResult === "failed" && failure?.skipped;
                const fee = entryFee === null && exitFee === null ? null : (entryFee ?? 0) + (exitFee ?? 0);
                const canRemove = canRemoveTrade(trade);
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
                      <small className={styles.tradeOrigin}>{trade.strategy?.name || strategies.get(strategyKey(trade))}{trade.accountTag && " · " + trade.accountTag}</small>
                      {onViewAlerts && alertCounts.has(trade.id) && <button type="button" className={styles.recordLink}
                        aria-haspopup="dialog" onClick={() => onViewAlerts(trade)}>关联告警（{alertCounts.get(trade.id)}）</button>}
                      <div className={styles.tradeMeta}>
                        <span>{trade.side === "long" ? "做多" : "做空"} · {trade.leverage}x</span>
                        <span className={trade.mode === "live" ? styles.tradingLive : styles.tradingDemo}>{tradingModeLabels[trade.mode]}</span>
                      </div>
                    </th>
                    <td>
                      <span className={styles.tradeStatus} data-status={skipped || entryResult === "unfilled" ? "skipped" : isTradeActive(trade) ? "active" : trade.status}>
                        {skipped ? "已跳过开仓" : entryResult === "failed" ? "开仓失败" : entryResult === "unfilled" ? "未成交" : statusLabels[trade.status]}</span>
                      {positionWarning(trade) && <span className={styles.tradeReason} data-warning="true">{positionWarning(trade)} · 查看详情</span>}
                      {failure && <span className={styles.tradeReason} data-warning={skipped || entryResult === "unfilled" || isTradeActive(trade)}>
                        {failure.message.replace(/^开仓失败：/, "")}</span>}
                    </td>
                    <td className={styles.tradeNumeric}>
                      <PnlAmount value={realized.pnl} />
                      {!realized.settled && realized.pnl !== null && <small className={styles.tradeOrigin}>部分已实现</small>}
                      {realized.pending && <small className={styles.tradeOrigin}>成交待核对</small>}
                    </td>
                    <td className={styles.tradePrices}>
                      <div><small>开仓</small>{formatPrice(entryPrice ?? undefined)}</div>
                      <div><small>平仓</small>{formatPrice(exitPrice ?? undefined)}</div>
                    </td>
                    <td className={styles.tradeNumeric}>{fee === null ? "—" : formatFee.format(fee)}</td>
                    <td><time dateTime={new Date(trade.openedAt).toISOString()}>{formatTime.format(trade.openedAt)}</time></td>
                    <td>
                      <div className={styles.tradeActions}>
                        <button type="button" aria-haspopup="dialog" onClick={() => setExpanded(trade.id)}>
                          {manageable && trade.lastSpikeLevel == null ? "管理持仓" : "详情"}
                        </button>
                        {isTradeActive(trade) && <button type="button" className={styles.tradingClose}
                          disabled={deleting || closing !== null || managing || confirmingEntry || activeMode !== trade.mode} onClick={() => void close(trade)}>
                          {closing === trade.id ? "平仓中…" : "市价平仓"}
                        </button>}
                      </div>
                    </td>
                  </tr>
                </Fragment>;
              })}
            </tbody>
          </table>
        </div>
        {currentTrade && <RecordDialog title={currentTrade.symbol + " · 下单详情"} onClose={() => setExpanded(null)}
          subtitle={tradingModeLabels[currentTrade.mode] + " · " + statusLabels[currentTrade.status] + " · " + formatTime.format(currentTrade.openedAt)}>
          <div className={styles.alertScoreBody}>
            {currentTrade.status === "open" && currentTrade.mode === activeMode && accountRevision &&
              currentTrade.pendingLimitExitPercent == null && currentTrade.lastSpikeLevel == null &&
              <PositionControls trade={currentTrade} disabled={deleting || closing !== null || managing}
                onManage={(action) => manage(currentTrade.id, action)} />}
            <TradeDetails trade={currentTrade} execution={tradeExecution(currentTrade)} alerts={alerts} />
          </div>
        </RecordDialog>}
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
