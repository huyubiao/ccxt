import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { extname } from "node:path";
import { test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import ts from "typescript";

const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith("@/")) {
      return nextResolve(new URL(`../../${specifier.slice(2)}.ts`, import.meta.url).href, context);
    }
    if (/\.tsx?$/.test(context.parentURL ?? "") && specifier.startsWith(".") && !extname(specifier)) {
      return nextResolve(`${specifier}.ts`, context);
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url.endsWith(".module.css")) {
      return { format: "module", source: "export default {}", shortCircuit: true };
    }
    if (/\.tsx?$/.test(url)) {
      const { source } = nextLoad(url, { ...context, format: "module" });
      const { outputText } = ts.transpileModule(source.toString(), {
        compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 },
      });
      return { format: "module", source: outputText, shortCircuit: true };
    }
    return nextLoad(url, context);
  },
});
const { default: AlertRecords } = await import("./alert-records.tsx");
const { default: TradeRecords, PositionControls } = await import("./trade-records.tsx");
const { default: BinanceSettings } = await import("./binance-settings.tsx");
const { default: StrategyRuntimeStatus } = await import("./strategy-runtime-status.tsx");
const { mergeAlertHistory } = await import("../../lib/alert-history.ts");
const { parseMarketStateSettings } = await import("../../lib/background-monitor-types.ts");
const { tradeExecution } = await import("../../lib/trading-types.ts");
hooks.deregister();

test("market state settings default invalid or blank inputs and preserve valid bounds", () => {
  assert.deepEqual(parseMarketStateSettings("", ""), { lookbackHours: 12, maxRangePercent: 5 });
  assert.deepEqual(parseMarketStateSettings("2.5", "0"), { lookbackHours: 12, maxRangePercent: 0 });
  assert.deepEqual(parseMarketStateSettings("18", "50.01"), { lookbackHours: 18, maxRangePercent: 5 });
  assert.deepEqual(parseMarketStateSettings("4294967295", "50"), { lookbackHours: 4_294_967_295, maxRangePercent: 50 });
});

const runtime = {
  health: { state: "online", lastResponse: 2000 },
  background: { mode: "local", data: { rule: { enabled: true, continuation: { autoTrade: true } }, worker: "connected" }, readError: "" },
  browser: { enabled: false, receiving: false },
};

function renderRuntime(props = {}) {
  return renderToStaticMarkup(createElement(StrategyRuntimeStatus, { ...runtime, ...props }));
}

test("the runtime overview shows the service and upward monitor status", () => {
  const html = renderRuntime();
  const labels = Array.from(html.matchAll(/<dt>(.*?)<\/dt>/g), ([, label]) => label);
  assert.deepEqual(labels, ["Rust 行情服务", "异动上涨监控策略"]);
  assert.match(html, /Rust 行情服务<\/dt><dd[^>]*>可访问/);
  assert.match(html, /异动上涨监控策略<\/dt><dd[^>]*>运行中 · 后台/);
  assert.match(html, /datetime="1970-01-01T00:00:02.000Z"/i);
});

test("an unavailable backend or failed status request does not present cached strategies as running", () => {
  const offline = renderRuntime({ health: { ...runtime.health, state: "unavailable" } });
  assert.match(offline, /无法连接 · 重试中/);
  assert.match(offline, /异动上涨监控策略<\/dt><dd[^>]*>状态未知/);
  assert.doesNotMatch(offline, /运行中/);

  const failedRead = renderRuntime({ background: { ...runtime.background, readError: "读取失败" } });
  assert.match(failedRead, /Rust 行情服务<\/dt><dd[^>]*>可访问/);
  assert.match(failedRead, /异动上涨监控策略<\/dt><dd[^>]*>状态未知/);
});

test("worker offline, strategy stopped, and browser monitoring have distinct statuses", () => {
  const updateBackground = (change) => ({ background: { ...runtime.background, data: { ...runtime.background.data, ...change } } });
  const offline = renderRuntime(updateBackground({ worker: "offline" }));
  assert.match(offline, /监控进程离线/);

  const rule = { ...runtime.background.data.rule, enabled: false };
  const stopped = renderRuntime(updateBackground({ rule, worker: "idle" }));
  assert.match(stopped, /异动上涨监控策略<\/dt><dd[^>]*>已停止/);

  const browser = renderRuntime({ background: { mode: "browser", data: null, readError: "" },
    browser: { enabled: true, receiving: true } });
  assert.match(browser, /运行中 · 浏览器/);
});

const emptyRecords = { records: [], canDelete: true, onDelete: async () => {} };
const cases = [
  ["告警记录", AlertRecords, emptyRecords, [
    "全选", "交易对", "告警级别", "触发时间", "参考价/触发价 (USDT)", "当日涨跌幅度",
    "涨跌幅 / 触发阈值", "监控窗口", "成交额 (USDT)", "核验结果", "延续评分与下单",
  ]],
  ["下单记录", TradeRecords, { trades: [], activeMode: "off", canDelete: true, onDelete: async () => {}, onClose: async () => {} }, [
    "全选", "交易对", "状态", "净盈亏 (USDT)", "实际成交均价", "手续费 (USDT)", "开仓时间", "操作",
  ]],
];

for (const [label, Component, props, columns] of cases) {
  test(`${label} keeps its column headers when empty`, () => {
    const html = renderToStaticMarkup(createElement(Component, props));
    const headers = [...html.matchAll(/<th scope="col"[^>]*>(.*?)<\/th>/g)]
      .map(([, content]) => content.replace(/<[^>]+>/g, ""));
    assert.deepEqual(headers, columns);
    assert.match(html, new RegExp(`<tbody><tr><td[^>]*colSpan="${columns.length}"[^>]*><span role="status">暂无${label}。</span></td></tr></tbody>`));
    if (columns[0] === "全选") assert.match(html, /<input[^>]*disabled=""[^>]*>/);
  });
}

test("alert and entry timeouts are reported separately in the alert records", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 105, previous: 100, change: 5, threshold: 5,
    seconds: 30, requiredMultiple: 5, status: "alerted" };
  const records = mergeAlertHistory([], [{ ...spike, time: 2, status: "timed-out" }, spike], [{
    event: { ...spike, continuation: { status: "timed-out", error: "价格触发后 6 秒内未能提交订单。" } },
  }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /告警确认超时（6 秒）/);
  assert.match(html, /开仓超时（6 秒）/);
  assert.match(html, /价格触发后 6 秒内未能提交订单/);
});

test("an upgrade can report a stop replacement error independently of scoring", () => {
  const spike = { symbol: "BTCUSDT", level: 2, time: 2, price: 109, previous: 106, change: 3,
    threshold: 3, seconds: 30, requiredMultiple: 5, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike,
    continuation: { status: "queue-skipped" }, protectionError: "交易所未确认新止损单",
  } }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /评分队列已满/);
  assert.match(html, /更新旧仓止损失败 · 交易所未确认新止损单/);
});

test("a scored alert shows the submitted direction, the three actual weights, and the breakout observation", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 95, previous: 100, change: -5, threshold: -5,
    seconds: 30, requiredMultiple: 3, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "ordered", side: "short", target: 80,
      score: { total: 80, pricePoints: 60, turnoverPoints: 10, liquidationPoints: 10,
        rangePercent: 4.5, dominantSide: "short", nearSharePercent: 25 },
    }, breakoutObservation: { status: "ready", windowSeconds: 5, buyUsdt: 150, sellUsdt: 350, netPercent: -40,
      position: "recovered", targetPrice: 95, lastPrice: 94, lastTradeTime: 5000 } } }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /80 分 · 做空 · 已开仓/);
  assert.match(html, /涨跌幅 60\/60（振幅 4.5%）/);
  assert.match(html, /成交额 10\/30/);
  assert.match(html, /强平 10\/10（空头占优，同向近价占比 25%）/);
  assert.match(html, /触发后 5 秒主动成交 · 买入 30% · 卖出 70%/);
  assert.match(html, /突破后走势 · 回吐后收复（门槛价 95，最后成交价 94）/);
});

test("a historical protection failure shows the rejected order, trigger price and eventual close", () => {
  const spike = { symbol: "HAEDALUSDT", level: 3, time: 1795748456110, price: 0.02129, previous: 0.020230875,
    change: 5.24, threshold: 5, seconds: 60, requiredMultiple: 5, status: "alerted" };
  const roundId = "HAEDALUSDT:1:1795748456110";
  const rejected = "Order would immediately trigger.（-2021）";
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, roundId, continuation: {
    status: "failed", side: "long", target: 80, error: `自动保护单设置失败：${rejected}`,
    score: { total: 95, breakoutPoints: 35, flowPoints: 30, pricePoints: 10, turnoverPoints: 20, rangePercent: 3.75 },
  } } }]);
  const trade = { id: "trade", strategy: { id: "market-spike" }, symbol: spike.symbol, side: "long", roundId,
    status: "closed", exitPrice: 0.02479, orders: [
      { kind: "stop-loss", status: "canceled", triggerPrice: 0.01828 },
      { kind: "take-profit", status: "failed", triggerPrice: 0.01864, error: rejected },
      ...Array.from({ length: 4 }, () => ({ kind: "exit", status: "failed", error: "Market order rejected.（-4131）" })),
      { kind: "exit", status: "filled" },
    ] };
  const otherRound = { ...trade, id: "other", roundId: "earlier", exitPrice: 0.02 };
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records, trades: [otherRound, trade] }));
  assert.match(html, /<summary>95 分 · 做多 · 开仓已成交 · 止盈挂单失败<span[^>]*>触发价 0\.01864，提交时标记价已满足触发条件，币安拒绝挂单<\/span><\/summary>/);
  assert.match(html, /已市价平仓，成交均价 0\.02479/);
  assert.match(html, /市价平仓有 4 次被拒，最近一次原因是对手方最优价超出币安允许的价格范围/);
  assert.match(html, /原始错误 · 自动保护单设置失败：Order would immediately trigger\.（-2021）/);

  const missingTrade = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records, trades: [otherRound] }));
  assert.match(missingTrade, /自动保护单设置失败<span[^>]*>提交时标记价已满足触发条件/);
  assert.doesNotMatch(missingTrade, /止盈挂单失败|已市价平仓/);
});

test("a saved failure stays readable without a score, observation or linked trade", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 105, previous: 100,
    change: 5, threshold: 5, seconds: 30, requiredMultiple: 3, status: "alerted" };
  for (const [error, reason] of [
    ["自动保护单设置失败：开仓已成交，止损挂单失败（触发价 104）：Order would immediately trigger.（-2021）",
      "开仓已成交，止损挂单失败（触发价 104）：提交时标记价已满足触发条件，币安拒绝挂单"],
    ["开仓失败：Margin is insufficient.（-2019）", "开仓失败：可用保证金不足"],
    ["-2021", "提交时已经满足订单的触发条件，币安拒绝挂单"],
    ["-9999", "币安返回错误码 -9999，具体原因待核对"],
    ["开仓失败：Symbol is not ready.（-9999）", "开仓失败：Symbol is not ready.（-9999）"],
  ]) {
    const records = [{ ...spike, continuation: { status: "failed", error } }];
    const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
    assert.ok(html.includes(`<span>${reason}</span></summary>`), html);
  }
});

test("the new score shows all four weights and explains why a lost breakout skips entry", () => {
  const spike = { symbol: "BTCUSDT", level: 2, time: 1, price: 111, previous: 105, originalReference: 100, change: 5.71, threshold: 5,
    seconds: 30, requiredMultiple: 3, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "breakout-lost", side: "long", target: 80,
      score: { total: 55, pricePoints: 0, turnoverPoints: 20, breakoutPoints: 0, flowPoints: 35, rangePercent: 40.54 },
    } } }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /55 分 · 做多 · 突破失守，跳过下单/);
  assert.match(html, /105 \/ 111<div>原始参考价 100<\/div>/);
  assert.match(html, /告警后走势评估 0\/35/);
  assert.match(html, /同向主动成交 35\/35/);
  assert.match(html, /成交额 20\/20/);
  assert.match(html, /历史振幅 0\/10（40\.54%）/);
  assert.doesNotMatch(html, /强平 0\/10/);
});

test("combined flow score shows its interval, notional depth and the cap used by each alert", () => {
  const spike = { symbol: "CFGUSDT", level: 2, time: 2000, price: 111, previous: 105, change: 5,
    threshold: 3, seconds: 60, requiredMultiple: null, status: "alerted" };
  for (const side of ["long", "short"]) {
    const isLong = side === "long";
    const flow = {
      start: 1001, end: 2000, buyUsdt: isLong ? 700 : 300, sellUsdt: isLong ? 300 : 700, alignedPercent: 70,
      activePoints: 25, depthPercent: 80, depthPoints: 25, depthMaxPoints: 25, points: 30, maxPoints: 30,
      depth: { time: 3000, bidUsdt: isLong ? 8000 : 2000, askUsdt: isLong ? 2000 : 8000, bidLevels: 1000, askLevels: 900 },
    };
    const renderFlow = (evidence) => {
      const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
        status: "evaluated", side, target: 80,
        score: { total: 55 + evidence.points, breakoutPoints: 35, flowPoints: evidence.points, pricePoints: 0,
          turnoverPoints: 20, rangePercent: 40, flow: evidence },
      } } }]);
      return renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
    };
    const html = renderFlow(flow);
    assert.match(html, /同向主动成交 \+ 订单簿深度 30\/30/);
    assert.match(html, /完整告警区间/);
    assert.match(html, new RegExp(`同向主动${isLong ? "买入" : "卖出"} 70% · 25 分`));
    assert.match(html, /订单簿深度补充 25\/25/);
    assert.match(html, /买盘 1000 档/);
    assert.match(html, /卖盘 900 档/);
    assert.match(html, /两项合计封顶 30 分/);
    const missing = renderFlow({ ...flow, depth: null, depthPercent: null, depthPoints: 0, points: 25 });
    assert.match(missing, /快照不可用，补充分数为 0/);
    const historical = renderFlow({ ...flow, maxPoints: undefined, activePoints: 30, points: 35 });
    assert.match(historical, /同向主动成交 \+ 订单簿深度 35\/35/);
    assert.match(historical, /两项合计封顶 35 分/);
  }
});

test("six movement labels show the trigger, reference and worst prices alongside the saved score", () => {
  const spike = { symbol: "CFGUSDT", level: 2, time: 2000, price: 110, previous: 100, change: 10,
    threshold: 3, seconds: 60, requiredMultiple: null, status: "alerted" };
  for (const [position, points, label] of [
    ["held", 35, "突破后站稳"], ["recovered", 30, "回吐后收复"],
    ["retained", 20, "回吐未失守"], ["half", 15, "回吐一半"],
    ["endangered", 5, "回吐即将失守"], ["lost", 0, "失守"],
  ]) {
    const records = mergeAlertHistory([], [spike], [{ event: { ...spike,
      continuation: { status: "below-score", side: "long", target: 80,
        score: { total: points, breakoutPoints: points, flowPoints: 0, pricePoints: 0, turnoverPoints: 0, rangePercent: null } },
      breakoutObservation: { status: "ready", windowSeconds: 5, buyUsdt: 100, sellUsdt: 100, netPercent: 0,
        position, targetPrice: 110, referencePrice: 100, worstPrice: 99, lastPrice: 108, lastTradeTime: 7000 },
    } }]);
    const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
    assert.match(html, new RegExp(`突破后走势 · ${label}`));
    assert.match(html, new RegExp(`告警后走势评估 ${points}/35`));
    assert.match(html, /门槛价 110/);
    assert.match(html, /参考价 100，5 秒内最不利成交价 99/);
  }
});

test("historical quietness displays its original 30-point breakdown", () => {
  const spike = { symbol: "CFGUSDT", level: 2, time: 2000, price: 110, previous: 100, change: 10,
    threshold: 3, seconds: 60, requiredMultiple: null, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
    status: "evaluated", side: "long", target: 80,
    score: { total: 105, breakoutPoints: 35, flowPoints: 35, pricePoints: 25, turnoverPoints: 10,
      rangePercent: 4, turnoverBonus: { first: false, multiple: 21, points: 10 },
      quietness: { start: 1, end: 1000, rangePercent: 4, driftPercent: 1.5, maxCandlePercent: 0.8,
        rangePoints: 10, driftPoints: 5, candlePoints: 10, points: 25 } },
  } } }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /异动前横盘平静度 25\/30 · 沿用本轮首报/);
  assert.match(html, /整体振幅 4% · 10\/10/);
  assert.match(html, /前后平均价偏移 1.5% · 5\/10/);
  assert.match(html, /最大单根振幅 0.8% · 10\/10/);
  assert.match(html, /告警成交额额外加分 \+10\/20/);
  assert.doesNotMatch(html, /历史振幅 25\/10/);
});

test("pre-alert market state shows the selected 35-point result and both component scores", () => {
  const spike = { symbol: "CFGUSDT", level: 2, time: 2000, price: 110, previous: 100, change: 10,
    threshold: 3, seconds: 60, observationMinutes: 15, requiredMultiple: null, status: "alerted" };
  const renderState = (marketState) => {
    const pricePoints = marketState?.points ?? 0;
    const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "evaluated", side: "long", target: 80,
      score: { total: 70 + pricePoints, breakoutPoints: 35, flowPoints: 25, pricePoints, turnoverPoints: 10,
        rangePercent: marketState?.rangePercent ?? null, turnoverBonus: { first: false, multiple: 21, points: 10 },
        marketState },
    } } }]);
    return renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  };
  const state = { start: 1, end: 1000, baselinePercent: 5, rangePercent: 6.5, trendPercent: 1.25,
    peakPercent: 1.25, sidewaysPoints: 20, trendPoints: 35, points: 35, kind: "uptrend" };
  const html = renderState(state);
  assert.match(html, /异动前行情状态 35\/35 · 异动前上升趋势 · 沿用本轮首报/);
  assert.match(html, /首报前回看区间/);
  assert.match(html, /异动前横盘 20\/35（振幅 6\.5%，基准 5%）/);
  assert.match(html, /异动前上升趋势 35\/35（收盘涨幅 1\.25%，最高涨幅 1\.25%）/);
  const sideways = renderState({ ...state, rangePercent: 4, sidewaysPoints: 35, kind: "sideways" });
  assert.match(sideways, /异动前行情状态 35\/35 · 异动前横盘/);
  const unavailable = renderState(null);
  assert.match(unavailable, /异动前行情状态 0\/35 · 沿用本轮首报/);
  assert.match(unavailable, /首报历史数据不足或获取失败，计 0 分/);
});

test("trade selection includes finished trades and protects active trades", () => {
  const fixture = {
    mode: "demo", side: "long", strategy: { name: "异动上涨监控策略" }, leverage: 2,
    amount: 1, notional: 20, entryPrice: 20, exitPrice: null, orders: [],
    openedAt: Date.UTC(2026, 10, 24), deadline: Date.UTC(2026, 10, 25),
  };
  const html = renderToStaticMarkup(createElement(TradeRecords, {
    trades: [
      { ...fixture, id: "active", symbol: "BTCUSDT", status: "open" },
      { ...fixture, id: "finished", symbol: "ETHUSDT", status: "closed" },
    ],
    activeMode: "demo", canDelete: true, onDelete: async () => {}, onClose: async () => {},
  }));
  assert.match(html, /^<details(?![^>]*\bopen=)[^>]*>/);
  const checkboxes = [...html.matchAll(/<input[^>]+type="checkbox"[^>]*>/g)].map(([input]) => input);
  assert.equal(checkboxes.length, 3);
  assert.doesNotMatch(checkboxes[0], /disabled=""/);
  assert.match(checkboxes[1], /disabled="".*选择 BTCUSDT/);
  assert.doesNotMatch(checkboxes[2], /disabled=""/);
  assert.match(checkboxes[0], /全选筛选结果中所有已结束的下单记录/);
});

test("position controls distinguish long and short exits and preserve a partial limit fill", () => {
  const trade = { symbol: "BTCUSDT", side: "long", stopLoss: 95, takeProfit: 110, orders: [] };
  const controls = (trade) => renderToStaticMarkup(createElement(PositionControls, { trade, disabled: false, onManage: async () => {} }));
  const long = controls(trade);
  assert.match(long, />限价平多<\/button>/);
  assert.match(long, /name="stopLossPrice"/);
  assert.match(long, /name="takeProfitPrice"/);
  assert.match(controls({ ...trade, side: "short" }), />限价平空<\/button>/);
  const pending = controls({ ...trade, orders: [{ kind: "limit-exit", status: "placed", limitPrice: 103, amount: 2,
    execution: { filled: 0.5, quote: 51.5 } }] });
  assert.match(pending, /已成交 0.5 \/ 2/);
  assert.match(pending, />撤销限价平仓单<\/button>/);
});

test("trade rows show confirmed fills and combined fees with details collapsed", () => {
  const trade = {
    id: "trade", mode: "demo", side: "long", symbol: "BTCUSDT", strategy: { name: "异动上涨监控策略" },
    leverage: 1, amount: 1, notional: 100, entryPrice: 100, exitPrice: 110, status: "closed",
    openedAt: 1, deadline: 2, stopLoss: 90, takeProfit: 110, orders: [
      { kind: "entry", side: "buy", triggerPrice: null, status: "filled", execution: { filled: 1, quote: 100 } },
      { kind: "take-profit", side: "sell", triggerPrice: 110, status: "triggered", execution: { filled: 1, quote: 108 } },
    ],
  };
  const html = renderToStaticMarkup(createElement(TradeRecords, {
    trades: [trade], activeMode: "demo", canDelete: true, onDelete: async () => {}, onClose: async () => {},
  }));
  assert.match(html, /开仓<\/small>100/);
  assert.match(html, /平仓<\/small>108/);
  assert.match(html, />0\.104<\/td>/);
  assert.match(html, /\+7\.896/);
  assert.match(html, /aria-expanded="false">详情/);
  assert.doesNotMatch(html, /止损 \/ 止盈触发价|>订单明细</);
});

test("an addition contributes to entry price, fees and PnL on the original trade", () => {
  const execution = tradeExecution({ side: "long", orders: [
    { kind: "entry", execution: { filled: 2, quote: 200 } },
    { kind: "add-entry", execution: { filled: 1, quote: 94 } },
    { kind: "exit", execution: { filled: 3, quote: 330 } },
  ] });
  assert.equal(execution.entryPrice, 98);
  assert.equal(execution.entryFee?.toFixed(3), "0.147");
  assert.equal(execution.netPnl?.toFixed(3), "35.688");
});

test("trade records limit each page while preserving cross-page select all", () => {
  const trades = Array.from({ length: 12 }, (_, index) => ({
    id: String(index), symbol: `TEST${index}USDT`, strategy: { name: "异动上涨监控策略" },
    mode: "demo", side: "long", leverage: 1, status: "closed", openedAt: index + 1, orders: [],
  }));
  const html = renderToStaticMarkup(createElement(TradeRecords, {
    trades, activeMode: "demo", canDelete: true, onDelete: async () => {}, onClose: async () => {},
  }));
  assert.equal((html.match(/<th scope="row">/g) ?? []).length, 10);
  assert.match(html, /TEST9USDT/);
  assert.doesNotMatch(html, /TEST10USDT/);
  assert.match(html, /第 1–10 条，共 12 条/);
  assert.match(html, /全选（跨页）/);
  assert.match(html, /<button type="button">下一页<\/button>/);
});

test("the account settings only show logout while an account is connected", () => {
  const html = renderToStaticMarkup(createElement(BinanceSettings, {
    availability: "local", status: { mode: "live", enabled: true }, error: "",
  }));
  assert.match(html, /已登录 实盘/);
  assert.match(html, />登出<\/button>/);
  assert.doesNotMatch(html, /<select|type="password"|>登录<\/button>/);
});

test("while signed out, only demo and live can be selected for login", () => {
  const html = renderToStaticMarkup(createElement(BinanceSettings, {
    availability: "local", status: { mode: "off", enabled: false }, error: "",
  }));
  assert.match(html, />登录<\/button>/);
  assert.deepEqual([...html.matchAll(/<option value="([^"]+)"/g)].map(([, value]) => value), ["demo", "live"]);
  assert.equal((html.match(/type="password"/g) ?? []).length, 2);
});
