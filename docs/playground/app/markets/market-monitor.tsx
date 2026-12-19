"use client";

import { useEffect, useLayoutEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { relatedTrade, type AlertHistoryRow, mergeAlertHistory, readSpikeRecords, retainSpikeRecords, saveSpikeRecords } from "@/lib/alert-history";
import { getContractCoins, type MarketInstrument } from "@/lib/market-lookup";
import {
  DEFAULT_ALERT_OBSERVATION, DEFAULT_ALERT_PERCENT, DEFAULT_ALERT_SECONDS, MAX_ALERT_PERCENT, MAX_ALERT_SECONDS,
  MIN_ALERT_PERCENT, MIN_ALERT_SECONDS,
  clampAlertThreshold, getSpikeSymbols, parseAlertObservation, parseAlertSeconds,
  recordPriceLevel, restorePriceRound, restoreAlertSeconds, restoreAlertThreshold, spikeKey,
  type AlertObservationRule,
  type LeveledPriceState, type PriceAlertLevel, type SpikeIdentity, type SpikeRecord,
} from "@/lib/price-alerts";
import { useBackgroundMonitor } from "./use-background-monitor";
import { defaultContinuationRule, MIN_INITIAL_NOTIONAL, type BackgroundRule } from "@/lib/background-monitor-types";
import { isTradeActive, tradeExecution, tradingModeLabels, type Trade } from "@/lib/trading-types";
import AlertRecords, { AlertScoreDetails } from "./alert-records";
import { useStrategyNotifications } from "./use-strategy-notifications";
import DingTalkSettings from "./dingtalk-settings";
import BinanceSettings from "./binance-settings";
import TradeRecords, { TradeDetails } from "./trade-records";
import StrategyRuntimeStatus from "./strategy-runtime-status";
import { useMarketServiceHealth } from "./use-market-service-health";
import { useRememberedDetails } from "./use-remembered-details";
import { useTrading } from "./use-trading";
import RecordDialog from "./record-dialog";
import styles from "./markets.module.css";

const STREAM = "wss://fstream.binance.com/market/ws/!miniTicker@arr";
const STORAGE_KEY = "ccxt-market-alert-threshold";
const WINDOW_STORAGE_KEY = "ccxt-market-alert-seconds";
const ENABLED_STORAGE_KEY = "ccxt-market-alert-enabled";
const DIRECTION_STORAGE_KEY = "ccxt-market-alert-directions";
const OBSERVATION_STORAGE_KEY = "ccxt-market-alert-observation";
const formatPercent = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 4, signDisplay: "exceptZero" });

type Tick = { e: string; s: string; E: number; c: string; st?: number };

function levelRecord(symbol: string, move: PriceAlertLevel, seconds: number) {
  return {
    symbol, time: move.sample.sampledAt ?? move.sample.time, price: move.sample.price, previous: move.previous,
    originalReference: move.originalReference, observationMinutes: move.observationMinutes,
    change: move.change, threshold: move.threshold, seconds, level: move.level,
  };
}

function observationInputs(rule: AlertObservationRule) {
  return { minutes: String(rule.minutes), upPercent: String(rule.upPercent) };
}

const recordTime = new Intl.DateTimeFormat("zh-CN", { timeZone: "Asia/Shanghai", dateStyle: "short", timeStyle: "medium" });

function RelatedRecords({ show, trade, history, onClose }: {
  show: "alerts" | "trade"; trade?: Trade; history: readonly AlertHistoryRow[]; onClose: () => void;
}) {
  const rows = trade ? history.filter((row) => relatedTrade(row, [trade])).reverse() : [];
  return <RecordDialog onClose={onClose} title={<>{trade?.symbol} · {show === "alerts" ? "关联告警" : "下单详情"}</>}
    subtitle={trade && <>{tradingModeLabels[trade.mode]} · 开仓记录 {recordTime.format(trade.openedAt)}</>}>
    <div className={styles.alertScoreBody}>
      {!trade ? <p>这笔交易已不在当前下单记录中。</p> : show === "trade"
        ? <TradeDetails trade={trade} execution={tradeExecution(trade)} alerts={rows} />
        : rows.length === 0 ? <p>当前记录中没有本轮告警。</p> : rows.map((row, index) =>
          <details key={spikeKey(row)} className={styles.relatedAlert} open={index === 0}>
            <summary>{recordTime.format(row.time)} · {row.level} 级 · 参考价 {row.previous} → 触发价 {row.price} USDT</summary>
            <AlertScoreDetails row={row} trades={[trade]} />
          </details>)}
    </div>
  </RecordDialog>;
}

export default function MarketMonitor({ contracts, coinCount, directoryError }: {
  contracts: readonly MarketInstrument[] | undefined;
  coinCount: number | null;
  directoryError: boolean;
}) {
  const strategyDetails = useRememberedDetails("market-spike");
  const accountDetails = useRememberedDetails("account-settings");
  const [enabled, setEnabled] = useState(false);
  const [upInput, setUpInput] = useState(String(DEFAULT_ALERT_PERCENT));
  const [secondsInput, setSecondsInput] = useState(String(DEFAULT_ALERT_SECONDS));
  const [upThreshold, setUpThreshold] = useState(DEFAULT_ALERT_PERCENT);
  const [seconds, setSeconds] = useState(DEFAULT_ALERT_SECONDS);
  const [observation, setObservation] = useState(DEFAULT_ALERT_OBSERVATION);
  const [observationInput, setObservationInput] = useState(() => observationInputs(DEFAULT_ALERT_OBSERVATION));
  const [lookbackInput, setLookbackInput] = useState(String(defaultContinuationRule.lookbackHours));
  const [initialNotionalInput, setInitialNotionalInput] = useState(String(defaultContinuationRule.initialNotional));
  const [maxRoundNotionalInput, setMaxRoundNotionalInput] = useState(String(defaultContinuationRule.maxRoundNotional));
  const [invalid, setInvalid] = useState<"up" | "seconds" | null>(null);
  const [spikes, setSpikes] = useState<SpikeRecord[]>([]);
  const [recordsReady, setRecordsReady] = useState(false);
  const background = useBackgroundMonitor();
  const trading = useTrading();
  const held = useRef(new Set<string>());
  useLayoutEffect(() => {
    held.current = new Set(trading.data?.trades.filter(isTradeActive).map(({ symbol }) => symbol));
  }, [trading.data]);
  const [lookup, setLookup] = useState<{ id: string; show: "alerts" | "trade" }>();
  const health = useMarketServiceHealth();
  const server = background.mode === "local";
  const canEdit = background.mode !== "loading" && !background.saving && !background.deleting;
  const candleWarmup = background.data?.candleWarmup;
  const warmingUp = background.mode === "local" && candleWarmup?.ready === false;
  const serverRule = background.data?.configured ? background.data.rule : null;
  const strategyNotifications = useStrategyNotifications();
  const { config: dingTalkConfig, configMessage: dingTalkConfigMessage } = strategyNotifications;
  const [observedSymbols, setObservedSymbols] = useState<ReadonlySet<string>>(() => new Set());
  const [online, setOnline] = useState(false);
  const activeRule = useRef<Pick<BackgroundRule, "up" | "seconds" | "observation">>({
    up: DEFAULT_ALERT_PERCENT, seconds: DEFAULT_ALERT_SECONDS,
    observation: DEFAULT_ALERT_OBSERVATION,
  });
  const symbols = useMemo(() => background.mode === "browser" && enabled && contracts ? getSpikeSymbols(contracts) : null,
    [background.mode, enabled, contracts]);
  const activeSymbols = useRef(symbols);
  const hasSymbols = !!symbols?.size;
  const observedCoins = contracts ? getContractCoins(contracts, observedSymbols).size : 0;
  const strategyEnabled = server ? background.data?.rule.enabled === true : background.mode === "browser" && enabled;
  const strategyNotify = serverRule?.notify ?? false;
  const displayedUp = serverRule?.up ?? upThreshold;
  const displayedSeconds = serverRule?.seconds ?? seconds;
  const displayedObservation = serverRule ? serverRule.observation ?? DEFAULT_ALERT_OBSERVATION : observation;
  const storedContinuation = serverRule?.continuation ?? defaultContinuationRule;
  const continuation = {
    ...storedContinuation,
    stopLossPercent: storedContinuation.stopLossPercent ?? defaultContinuationRule.stopLossPercent,
    takeProfitPercent: storedContinuation.takeProfitPercent ?? defaultContinuationRule.takeProfitPercent,
    initialNotional: storedContinuation.initialNotional ?? defaultContinuationRule.initialNotional,
    maxRoundNotional: storedContinuation.maxRoundNotional ?? storedContinuation.initialNotional ?? defaultContinuationRule.maxRoundNotional,
  };
  const tradingMode = trading.data?.mode ?? "off";
  const serverSpikes = background.data?.spikes;
  const serverRecords = background.data?.records;
  const history = useMemo(() => mergeAlertHistory(spikes, serverSpikes, serverRecords), [spikes, serverSpikes, serverRecords]);

  const linkedTrade = lookup && trading.data?.trades.find((trade) => trade.id === lookup.id);

  const storedUp = serverRule?.up;
  const storedSeconds = serverRule?.seconds;
  const storedMinutes = serverRule?.observation?.minutes;
  const storedObservationUp = serverRule?.observation?.upPercent;
  useEffect(() => {
    if (storedUp === undefined || storedSeconds === undefined) return;
    setUpInput(String(storedUp));
    setSecondsInput(String(storedSeconds));
  }, [storedUp, storedSeconds]);

  useEffect(() => {
    if (storedMinutes === undefined && storedObservationUp === undefined) return;
    setObservationInput(observationInputs(parseAlertObservation(storedMinutes, storedObservationUp)));
  }, [storedMinutes, storedObservationUp]);

  useEffect(() => {
    setLookbackInput(String(continuation.lookbackHours));
  }, [continuation.lookbackHours]);

  useEffect(() => {
    setInitialNotionalInput(String(continuation.initialNotional));
  }, [continuation.initialNotional]);

  useEffect(() => {
    setMaxRoundNotionalInput(String(continuation.maxRoundNotional));
  }, [continuation.maxRoundNotional]);

  useLayoutEffect(() => {
    activeSymbols.current = symbols;
  }, [symbols]);

  useEffect(() => {
    setSpikes(readSpikeRecords());
    setRecordsReady(true);
    try {
      let up = restoreAlertThreshold(localStorage.getItem(STORAGE_KEY) ?? "") ?? DEFAULT_ALERT_PERCENT;
      const raw = localStorage.getItem(DIRECTION_STORAGE_KEY);
      if (raw) {
        try {
          const parsed = JSON.parse(raw);
          if (typeof parsed?.up === "number") up = restoreAlertThreshold(String(parsed.up)) ?? up;
          if (parsed?.up === null) up = DEFAULT_ALERT_PERCENT;
        } catch { /* Fall back to the previously saved signed threshold. */ }
      }
      activeRule.current.up = up;
      setUpThreshold(up);
      setUpInput(String(up));
      const savedSeconds = restoreAlertSeconds(localStorage.getItem(WINDOW_STORAGE_KEY) ?? "");
      if (savedSeconds !== null) {
        activeRule.current.seconds = savedSeconds;
        setSeconds(savedSeconds);
        setSecondsInput(String(savedSeconds));
      }
      setEnabled(localStorage.getItem(ENABLED_STORAGE_KEY) === "true");
      const savedObservation = JSON.parse(localStorage.getItem(OBSERVATION_STORAGE_KEY) ?? "null");
      const observation = parseAlertObservation(savedObservation?.minutes, savedObservation?.upPercent);
      activeRule.current.observation = observation;
      setObservation(observation);
      setObservationInput(observationInputs(observation));
    } catch {
      // Monitoring remains available without browser storage.
    }
  }, []);

  useEffect(() => {
    if (recordsReady) saveSpikeRecords(spikes);
  }, [recordsReady, spikes]);

  useEffect(() => {
    if (!hasSymbols) return;
    let sampledSymbols = activeSymbols.current;
    const samples = new Map<string, LeveledPriceState>();
    const latestPrices = new Map<string, { price: number; eventTime: number }>();
    let sampledRule = activeRule.current;
    for (const row of readSpikeRecords()) {
      if (samples.has(row.symbol) || (!held.current.has(row.symbol) && Date.now() - row.time >= sampledRule.observation.minutes * 60_000)) continue;
      const restored = restorePriceRound(row, sampledRule.observation);
      if (restored) samples.set(row.symbol, restored);
    }
    let samplingTimer: ReturnType<typeof setTimeout>;
    let reconnectTimer: ReturnType<typeof setTimeout>;
    let socket: WebSocket | undefined;
    let lastFrame = 0;
    function addSpikeRecords(batch: SpikeRecord[]) {
      setSpikes((current) => retainSpikeRecords([...batch, ...current]));
    }

    function resetPriceMonitoring(keepSeries = false) {
      for (const [symbol, state] of samples) {
        if (!keepSeries || !state.series) samples.delete(symbol);
      }
    }

    function syncRule() {
      const rule = activeRule.current;
      if (sampledRule.seconds !== rule.seconds || sampledRule.up !== rule.up ||
          sampledRule.observation.minutes !== rule.observation.minutes ||
          sampledRule.observation.upPercent !== rule.observation.upPercent) {
        resetPriceMonitoring(true);
      }
      sampledRule = rule;
      return rule;
    }

    function syncSymbols() {
      if (sampledSymbols === activeSymbols.current) return;
      sampledSymbols = activeSymbols.current;
      const previousSize = latestPrices.size;
      for (const symbol of samples.keys()) {
        if (!sampledSymbols?.has(symbol)) samples.delete(symbol);
      }
      for (const symbol of latestPrices.keys()) {
        if (!sampledSymbols?.has(symbol)) {
          latestPrices.delete(symbol);
        }
      }
      if (latestPrices.size !== previousSize) setObservedSymbols(new Set(latestPrices.keys()));
    }

    function samplePrices() {
      syncSymbols();
      if (socket?.readyState !== WebSocket.OPEN || Date.now() - lastFrame > 15000) return;
      const sampledAt = Date.now();
      const time = Math.floor(sampledAt / 1000) * 1000;
      const rule = syncRule();
      const { seconds } = rule;
      const batch: SpikeRecord[] = [];
      for (const [symbol, { price }] of latestPrices) {
        const state: LeveledPriceState = samples.get(symbol) ?? { samples: [] };
        samples.set(symbol, state);
        const result = recordPriceLevel(state, { time, price, sampledAt }, rule.up, seconds, rule.observation, held.current.has(symbol));
        if (!result) continue;
        batch.push({ ...levelRecord(symbol, result, seconds), roundId: symbol + ":1:" + state.series!.firstTime, status: "alerted" });
      }
      if (!batch.length) return;
      addSpikeRecords(batch);
    }

    function connect() {
      const connection = new WebSocket(STREAM);
      socket = connection;
      lastFrame = Date.now();
      connection.onmessage = ({ data }) => {
        let ticks: Tick[];
        try {
          const frame = JSON.parse(data);
          if (!Array.isArray(frame)) return;
          ticks = frame;
        } catch {
          return;
        }
        lastFrame = Date.now();
        setOnline(true);
        syncSymbols();
        const previousSize = latestPrices.size;
        for (const tick of ticks) {
          if (tick?.e !== "24hrMiniTicker" || tick.st === 2 || !sampledSymbols?.has(tick.s)) continue;
          const price = Number(tick.c);
          if (!Number.isFinite(price) || price <= 0 || !Number.isSafeInteger(tick.E) ||
              tick.E <= (latestPrices.get(tick.s)?.eventTime ?? 0)) continue;
          latestPrices.set(tick.s, { price, eventTime: tick.E });
        }
        if (latestPrices.size !== previousSize) setObservedSymbols(new Set(latestPrices.keys()));
      };
      connection.onerror = () => connection.close();
      connection.onclose = () => {
        resetPriceMonitoring(true);
        latestPrices.clear();
        setObservedSymbols(new Set());
        setOnline(false);
        reconnectTimer = setTimeout(connect, 5000);
      };
    }

    function scheduleSampling() {
      samplingTimer = setTimeout(() => {
        samplePrices();
        scheduleSampling();
      }, 1000 - Date.now() % 1000);
    }

    connect();
    scheduleSampling();
    const watchdog = setInterval(() => {
      if (Date.now() - lastFrame > 15000) socket?.close();
    }, 5000);
    return () => {
      clearTimeout(samplingTimer);
      clearInterval(watchdog);
      clearTimeout(reconnectTimer);
      if (socket) {
        socket.onmessage = socket.onerror = socket.onclose = null;
        socket.close();
      }
      setOnline(false);
      setObservedSymbols(new Set());
      setSpikes((current) => current.map((row) => row.status === "pending" ? { ...row, status: "interrupted" } : row));
    };
  }, [hasSymbols]);

  async function deleteAlertRecords(records: readonly SpikeIdentity[]) {
    if (server) await background.deleteSpikes(records);
    const deleted = new Set(records.map(spikeKey));
    setSpikes((current) => current.filter((row) => !deleted.has(spikeKey(row))));
  }

  function toggleDingTalkNotifications() {
    const next = !strategyNotify;
    if (next && dingTalkConfig !== "ready") {
      const settings = document.getElementById("account-settings");
      if (settings instanceof HTMLDetailsElement) settings.open = true;
      document.getElementById("dingtalk-heading")?.focus();
      return;
    }
    saveServerRule({ notify: next });
  }

  function toggleMonitoring(next: boolean) {
    if (!canEdit || next === strategyEnabled || (next && warmingUp)) return;
    const message = next
      ? server
        ? "确定启用异动上涨监控策略？启用后将按当前规则监控上涨，关闭网页后仍会继续。"
        : "确定启用异动上涨监控策略？启用后将按当前规则监控上涨，请保持网页打开。"
      : "确定关闭异动上涨监控策略？价格监控和待核验告警会停止，已有仓位会保留。";
    if (!window.confirm(message)) return;
    if (server) {
      saveServerRule({ enabled: next });
      return;
    }
    if (!next) {
      activeSymbols.current = null;
    }
    setEnabled(next);
    try {
      localStorage.setItem(ENABLED_STORAGE_KEY, String(next));
    } catch {
      // The current session still uses the switch state.
    }
  }

  function saveServerRule(change: Partial<BackgroundRule>) {
    const rule = serverRule ?? {
      ...activeRule.current, enabled: strategyEnabled, notify: strategyNotify,
    };
    void background.save({ ...rule, observation: rule.observation ?? DEFAULT_ALERT_OBSERVATION, continuation, ...change,
      accountRevision: trading.data?.accountRevision });
  }

  function saveContinuation(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    saveServerRule({ continuation: {
      ...continuation, lookbackHours: Number(lookbackInput),
      initialNotional: Number(initialNotionalInput),
      maxRoundNotional: Number(maxRoundNotionalInput),
    } });
  }

  function toggleAutoTrade(autoTrade: boolean) {
    if (autoTrade && !trading.data?.enabled) return;
    saveServerRule({ continuation: { ...continuation, autoTrade } });
  }

  function normalizeThreshold() {
    const threshold = clampAlertThreshold(upInput);
    if (threshold !== null) {
      setUpInput(String(threshold));
      setInvalid((current) => current === "up" ? null : current);
    }
    return threshold;
  }

  function normalizeObservationInputs() {
    const rule = parseAlertObservation(observationInput.minutes, observationInput.upPercent);
    setObservationInput(observationInputs(rule));
    return rule;
  }

  function saveSettings(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const up = normalizeThreshold();
    const nextSeconds = parseAlertSeconds(secondsInput);
    const nextObservation = normalizeObservationInputs();
    setInvalid(nextSeconds === null ? "seconds" : up === null ? "up" : null);
    if (up === null || nextSeconds === null) return;
    const next = { up, seconds: nextSeconds, observation: nextObservation };
    if (server) {
      saveServerRule(next);
      return;
    }
    activeRule.current = next;
    setUpThreshold(up);
    setSeconds(nextSeconds);
    setObservation(nextObservation);
    try {
      localStorage.setItem(DIRECTION_STORAGE_KEY, JSON.stringify({ up }));
      localStorage.setItem(WINDOW_STORAGE_KEY, String(nextSeconds));
      localStorage.setItem(OBSERVATION_STORAGE_KEY, JSON.stringify(nextObservation));
    } catch {
      // The current session still uses the new threshold.
    }
  }

  const worker = background.data?.worker;
  const monitoringStatus = background.mode !== "browser" && (health.state === "unavailable" || background.readError)
    ? "无法确认监控状态" : background.mode === "loading" ? "正在读取监控状态"
    : warmingUp ? "等待 K 线补齐"
    : !strategyEnabled ? "监控已停止"
    : server ? worker === "connected" ? "行情已连接 · 关闭网页后继续"
      : worker === "offline" ? "监控进程离线，正在重试" : "正在连接行情"
    : !symbols ? "正在准备监控名单" : !hasSymbols ? "暂无可交易币种"
      : `${online ? "行情已连接" : "正在连接行情"} · 已收到 ${observedCoins} 个币种的行情`;

  const strategy = (
    <details className={styles.monitorFeature} {...strategyDetails}>
      <summary className={styles.monitorSummary}>
        <h3>异动上涨监控策略 <small>{monitoringStatus}</small></h3>
      </summary>
      <div className={styles.monitorBody}>
        <div className={styles.monitorHeading}>
          <label className={styles.monitorSwitch}>
            <input type="checkbox" role="switch" checked={strategyEnabled} disabled={!canEdit || (warmingUp && !strategyEnabled)}
              aria-describedby={warmingUp ? "candle-warmup-status" : undefined}
              onChange={(event) => toggleMonitoring(event.target.checked)} />
            启用策略
          </label>
          {background.saving && <span role="status">正在保存策略…</span>}
        </div>
        {warmingUp && <p id="candle-warmup-status" role="status">
          {candleWarmup.total > 0
            ? `正在补齐 24 根已收盘小时线、60 根已收盘分钟线和两个周期的当前 K 线，已完成 ${candleWarmup.complete}/${candleWarmup.total} 个币种。`
            : "正在准备可交易币种的小时线和分钟线。"}全部补齐后才能启用策略。
        </p>}
        {background.error && <p role="alert">{background.error}</p>}
        <section className={`${styles.result} ${styles.monitorSettings}`} aria-label="告警设置">
          <form className={styles.monitorForm} onSubmit={saveSettings}>
            <label htmlFor="alert-seconds">首次触发窗口（{MIN_ALERT_SECONDS}–{MAX_ALERT_SECONDS} 秒）</label>
            <input id="alert-seconds" inputMode="numeric" value={secondsInput} onChange={(event) => setSecondsInput(event.target.value)}
              aria-invalid={invalid === "seconds"} aria-describedby="alert-window-help" placeholder={String(DEFAULT_ALERT_SECONDS)} />
            <label htmlFor="alert-up">上涨幅度（{MIN_ALERT_PERCENT}%–{MAX_ALERT_PERCENT}%）</label>
            <input id="alert-up" inputMode="decimal" value={upInput} onChange={(event) => setUpInput(event.target.value)}
              onBlur={normalizeThreshold}
              aria-invalid={invalid === "up"} aria-describedby="alert-up-help" placeholder={String(DEFAULT_ALERT_PERCENT)} />
            <label htmlFor="alert-observation-minutes">观察期窗口（分钟）</label>
            <input id="alert-observation-minutes" inputMode="numeric" value={observationInput.minutes}
              onChange={(event) => setObservationInput({ ...observationInput, minutes: event.target.value })}
              onBlur={normalizeObservationInputs} aria-describedby="alert-observation-help" />
            <label htmlFor="alert-observation-up">观察期上涨幅度（%）</label>
            <input id="alert-observation-up" inputMode="decimal" value={observationInput.upPercent}
              onChange={(event) => setObservationInput({ ...observationInput, upPercent: event.target.value })}
              onBlur={normalizeObservationInputs} aria-describedby="alert-observation-help" />
            <button type="submit" disabled={!canEdit}>保存设置</button>
            {server && <button type="button" disabled={!canEdit || (!strategyNotify && dingTalkConfig === "checking")}
              aria-describedby="market-spike-dingtalk-status" onClick={toggleDingTalkNotifications}>
              {strategyNotify ? "停止钉钉通知" : "开启钉钉通知"}
            </button>}
          </form>
          {server && <p id="market-spike-dingtalk-status" role="status">
            异动上涨监控策略的钉钉通知{strategyNotify ? "已开启" : "已关闭"}。
            {dingTalkConfig === "ready" ? (strategyNotify ? "自动开仓、补仓成交和全部平仓后会推送本轮首报评分及异动前长线走势，平仓通知还包含盈亏状态。" : "")
              : dingTalkConfig === "checking" ? dingTalkConfigMessage
                : `${dingTalkConfigMessage}。请到「钉钉推送」查看。`}
          </p>}
          {invalid === "seconds" && <p role="alert">请输入 {MIN_ALERT_SECONDS} 至 {MAX_ALERT_SECONDS} 之间的整数秒数。</p>}
          {invalid === "up" && <p role="alert">请输入有效的上涨幅度。</p>}
          <div className={styles.monitorHelp}>
            <p><strong>首次触发窗口</strong> <span id="alert-window-help">填 30 就按最近 30 秒内的最低价计算涨幅。</span></p>
            <p><strong>升级观察</strong> <span id="alert-observation-help">从首次告警确认时开始计时，涨幅达到下一级时升级并重新计时。观察期内或该币仍有进行中的交易时只允许升级，价格回落不会重开一轮。观察期结束且无持仓后才可重新首报。</span></p>
            <p><strong>上涨幅度</strong> <span id="alert-up-help">填 5，价格较窗口内最低价上涨 5% 时立即确认告警，新开仓的趋势止损回撤也为 5%。</span></p>
          </div>
          {coinCount !== null && <p>可交易币种共 {coinCount} 个</p>}
          <p role="status">
            当前设置 {displayedSeconds} 秒 / 上涨 {formatPercent.format(displayedUp)}% / 观察 {displayedObservation.minutes} 分钟
            {" / 观察期上涨幅度 "}{formatPercent.format(displayedObservation.upPercent)}%
            {" · "}{monitoringStatus}
          </p>
          {directoryError && <p role="status">合约列表同步失败，正在重试。</p>}
          <div className={styles.monitorHelp}>
            <p><strong>告警升级</strong> 例如原始参考价为 100，上涨幅度为 5%，观察期上涨幅度为 3%。1 级门槛为 105，之后每级按上一级理论价再涨 3%，依次为 108.15、111.3945。报价可一次跨多级，升级后重新计时。</p>
          </div>
          <p>监控币种深度调研名单里的币安 USDT 本位永续合约，排除 BTCUSDT 和 ETHUSDT。{server
            ? "启用状态保存在本地后台，关闭网页后继续监控。要停止监控，可重新打开本页关闭策略。"
            : background.mode === "browser" ? "请保持行情页打开。" : ""}</p>
        </section>
        <section className={`${styles.result} ${styles.monitorSettings}`} aria-labelledby="spike-continuation-heading">
          <div className={styles.monitorHeading}>
            <h4 id="spike-continuation-heading">自动下单</h4>
            {server && <label className={styles.monitorSwitch}>
              <input type="checkbox" role="switch" checked={continuation.autoTrade}
                disabled={!canEdit || (!continuation.autoTrade && !trading.data?.enabled)}
                onChange={(event) => toggleAutoTrade(event.target.checked)} />
              自动下单{trading.data?.enabled ? `（${tradingModeLabels[tradingMode]}）` : ""}
            </label>}
          </div>
          {server && <form className={styles.monitorForm} onSubmit={saveContinuation}>
            <label htmlFor="spike-initial-notional">基础补仓金额（USDT）</label>
            <input id="spike-initial-notional" type="number" min={MIN_INITIAL_NOTIONAL} step="any" required value={initialNotionalInput}
              onChange={(event) => setInitialNotionalInput(event.target.value)} aria-describedby="spike-order-budget-help" />
            <label htmlFor="spike-max-round-notional">最高投入金额（USDT）</label>
            <input id="spike-max-round-notional" type="number" min={Math.max(MIN_INITIAL_NOTIONAL, Number(initialNotionalInput) || 0)}
              step="any" required value={maxRoundNotionalInput} onChange={(event) => setMaxRoundNotionalInput(event.target.value)}
              aria-describedby="spike-order-budget-help" />
            <label htmlFor="spike-lookback-hours">异动前 n 根小时线</label>
            <input id="spike-lookback-hours" type="number" min={1} max={4_294_967_295} step={1} required value={lookbackInput}
              onChange={(event) => setLookbackInput(event.target.value)} />
            <button type="submit" disabled={!canEdit}>保存自动下单设置</button>
          </form>}
          {server && !trading.data?.enabled && <p>连接「账号设置」中的币安模拟盘或实盘后可启用自动下单。</p>}
          {background.mode === "browser" && <p>自动下单由本地后台监控执行。</p>}
          <div className={styles.monitorHelp}>
            <p><strong>异动前长线走势（100 分）</strong> 只在首次告警时计算。取首报所在小时之前的 {continuation.lookbackHours} 根完整小时线，用（最高价 − 最低价）÷ 最低价计算横盘振幅。升级沿用首报得分。</p>
            <p><strong>异动前横盘</strong> 振幅不超过首报设定上涨幅度（当前 {displayedUp}%）时得 100 分。超出部分每达到上涨幅度的 5% 扣 1 分，扣分向上取整，最低得 0 分。</p>
            {server && background.data && !background.data.scoreOnlyEntry && (
              <p role="alert">当前后台仍会在首报时下单。重启行情服务后，以下评分补仓规则才会生效。</p>
            )}
            <p id="spike-order-budget-help">首报后立即监控并评分，不预先下单。达到 60 分且本轮未达到过 5 级时，立即尝试一次 IOC 限价补仓，限价为标记价的 101%。60 分按基础补仓金额计算，每多 1 分增加基础金额的 4%，不超过本轮和账户单笔上限。</p>
            <p>告警后检查 K 线。较北京时间当日开盘下跌至少 11%，或最近 16 根分钟线（含当前分钟）从开盘到收盘下跌至少 7%，该币暂停自动补仓 1 小时。若数据不全且未命中任一条件，跳过本次补仓。</p>
            <p>每笔成交按数量拆分为 20% 固定止盈、40% 利润保护和 40% 趋势跟踪。固定止盈成交前也受阶梯止损保护。无法拆分的余量归入阶梯止损。</p>
            <p>补仓止损从原始参考价起步。阶梯止损按告警理论门槛从 1 级开始，每 30 秒逐级确认。趋势止损按开仓以来最高的 1 分钟收盘标记价和首报设置的上涨幅度计算，只上移。两者都无需等告警升级。</p>
          </div>
        </section>
        <AlertRecords records={history} onViewTrade={(trade) => setLookup({ id: trade.id, show: "trade" })} trades={trading.data?.trades} canDelete={recordsReady && canEdit} onDelete={deleteAlertRecords} />
      </div>
    </details>
  );

  return (
    <section id="market-alerts" className={styles.monitorPanel} aria-labelledby="market-alert-heading">
      <h2 id="market-alert-heading" className={styles.sectionTitle}>交易策略</h2>
      <StrategyRuntimeStatus health={health} background={background}
        browser={{ enabled, receiving: online && observedCoins > 0 }} />
      <details id="account-settings" className={styles.monitorFeature} {...accountDetails}>
        <summary className={styles.monitorSummary}><h3>账号设置</h3></summary>
        <div className={`${styles.monitorBody} ${styles.accountSettingsGrid}`}>
          <DingTalkSettings {...strategyNotifications} />
          <BinanceSettings availability={trading.mode} status={trading.data} error={trading.error} onChange={trading.changeAccount} />
        </div>
      </details>
      {strategy}
      <TradeRecords historyNotice={trading.historyNotice || trading.error} onViewAlerts={(trade) => setLookup({ id: trade.id, show: "alerts" })}
        trades={trading.data?.trades ?? []} alerts={history} activeMode={trading.data?.enabled ? trading.data.mode : "off"}
        accountRevision={trading.data?.accountRevision} canDelete={trading.mode === "local"}
        onDelete={trading.deleteTrades} onClose={trading.closeTrade} onManage={trading.manageTrade} />
      {lookup && <RelatedRecords show={lookup.show} trade={linkedTrade} history={history} onClose={() => setLookup(undefined)} />}
    </section>
  );
}
