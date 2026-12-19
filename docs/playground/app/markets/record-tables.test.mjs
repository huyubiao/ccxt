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
      return nextResolve(specifier === "./record-dialog" ? "./record-dialog.tsx" : `${specifier}.ts`, context);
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
const { default: AlertRecords, AlertScoreDetails } = await import("./alert-records.tsx");
const { default: TradeRecords, PositionControls, TradeDetails } = await import("./trade-records.tsx");
const { default: BinanceSettings } = await import("./binance-settings.tsx");
const { default: StrategyRuntimeStatus } = await import("./strategy-runtime-status.tsx");
const { mergeAlertHistory, retainSpikeRecords, relatedTrade, matchesRecord } = await import("../../lib/alert-history.ts");
const { tradeExecution } = await import("../../lib/trading-types.ts");
const { describeTradingError, formatTradingError } = await import("../../lib/trading-error.ts");
const { marketRequestError } = await import("../../lib/market-response.ts");
hooks.deregister();

function renderAlertScore(row, trades = []) {
  return renderToStaticMarkup(createElement(AlertScoreDetails, { row, trades }));
}

function assertScoreGroup(html, name, points) {
  assert.ok(html.includes(`<h4>${name}</h4><strong>${points}</strong>`), html);
}

function assertScoreMetric(html, label, value) {
  assert.ok(html.includes(`<dt>${label}</dt><dd>${value}</dd>`), html);
}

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
    "涨跌幅 / 触发阈值", "监控窗口", "核验结果", "评分",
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

test("find the exact round and use Beijing dates across midnight", () => {
  const at = Date.parse("2026-12-13T16:00:00Z");
  const open = { id: "open", status: "open", strategy: { id: "market-spike" }, symbol: "PORTALUSDT", roundId: "today" };
  const trades = [{ ...open, id: "previous", roundId: "earlier", status: "closed" }, open];
  const row = { symbol: open.symbol, time: at, roundId: open.roundId, level: 1, status: "alerted",
    threshold: 4.1, change: 4.11, previous: 0.01851, price: 0.01927, seconds: 30 };
  assert.equal(relatedTrade(row, trades), open);
  assert.equal(relatedTrade({ ...row, roundId: undefined }, trades), undefined);
  assert.equal(relatedTrade({ ...row, openingOrder: { tradeId: "gone" } }, trades), undefined);
  assert.equal(relatedTrade({ ...row, symbol: "BTCUSDT" }, trades), undefined);
  assert.equal(matchesRecord(row.symbol, at, " portal/usdt ", "2026-12-14"), true);
  assert.equal(matchesRecord(row.symbol, at - 1, "portal", "2026-12-14"), false);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, trades, records: [row], onViewTrade() {} }));
  assert.match(html, /搜索告警交易对/);
  assert.match(html, /仅看进行中/);
  assert.match(html, /持仓中 · 查看下单/);
  const list = renderToStaticMarkup(createElement(TradeRecords, { trades: [{ ...open, orders: [], openedAt: at }],
    activeMode: "demo", alerts: [row, { ...row, roundId: "earlier" }], onViewAlerts() {} }));
  assert.match(list, /关联告警（1）/);
  assert.match(list, /开仓日期/);
});

test("only a confirmed addition at this alert time supersedes an unknown submission", () => {
  const row = { symbol: "PORTALUSDT", time: 123, continuation: {
    status: "unknown", addition: true, tradeId: "x", error: "补仓成交待币安核对。",
  } };
  const order = { kind: "add-entry", status: "filled", increaseTrigger: { alertTime: 123 },
    execution: { filled: 1, quote: 2 } };
  const trade = { id: "x", symbol: row.symbol, strategy: { id: "market-spike" }, orders: [order] };
  const html = renderAlertScore(row, [trade]);
  assertScoreMetric(html, "结果", "已补仓");
  assertScoreMetric(html, "核对前状态", row.continuation.error);
  const scoredEntry = { ...order, kind: "entry" };
  assertScoreMetric(renderAlertScore(row, [{ ...trade, orders: [scoredEntry] }]), "结果", "已补仓");
  assertScoreMetric(renderAlertScore(row, [{ ...trade, orders: [{ ...scoredEntry, increaseTrigger: undefined }] }]),
    "结果", "下单结果待核对");
  assertScoreMetric(renderAlertScore({ ...row, time: 222 }, [trade]), "结果", "下单结果待核对");
  assertScoreMetric(renderAlertScore(row, [{ ...trade, orders: [{ ...order, execution: null }] }]), "结果", "下单结果待核对");
});

test("stop history separates changes from replacements and failed requests", () => {
  const entry = { kind: "entry", status: "filled", amount: 10, execution: { filled: 10, quote: 100 },
    spikeExit: { level: 1, stop: 9, triggerTime: 1000 }, spikeSplit: { trend: 4, takeProfit: 2 } };
  const stop = { kind: "stop-loss", entryIndex: 0, spikeTrendStop: true, triggerPrice: 9, amount: 4,
    exchangeId: "a", time: 1010, status: "canceled" };
  const trade = { status: "open", strategy: { id: "market-spike" }, side: "long",
    spikeTrend: { drawdownPercent: 4.1, highestClose: 10 }, orders: [entry, stop,
      { ...stop, time: 1020 }, { ...stop, triggerPrice: 9.8, status: "failed" },
      { ...stop, triggerPrice: 9.59, time: 5000, status: "placed" }] };
  const html = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.match(html, /趋势止损.*1 次.*9 → 9.59/);
  assert.match(html, /最高收盘标记价.*10.*4.1%/);
  assert.match(html, /08:00:05/);
});

test("rounds collapse before filtering, keeping separate symbols and independent rounds", () => {
  const first = { symbol: "ATUSDT", time: 1, level: 1, price: 105, previous: 100, change: 5,
    threshold: 5, roundId: "r", seconds: 30, status: "alerted" };
  const records = [first, { ...first, time: 2, level: 4 }, { ...first, time: 3, level: 2 },
    { ...first, time: 4, roundId: "other" }, { ...first, symbol: "BTCUSDT" }];
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.equal((html.match(/<th scope="row">/g) ?? []).length, 3);
  assert.match(html, /4 级/);
  assert.doesNotMatch(html, /2 级/);
  assert.match(html, /详情（3 条）/);
});

test("alert history keeps and displays the latest 1000 distinct triggers", () => {
  const spike = { symbol: "BTCUSDT", level: 1, price: 105, previous: 100, change: 5,
    threshold: 5, seconds: 30, requiredMultiple: 3, status: "alerted" };
  const triggers = Array.from({ length: 1001 }, (_, index) => ({ ...spike, time: index + 1 }));
  const retained = retainSpikeRecords(triggers);
  const records = mergeAlertHistory(triggers.slice(0, 501), triggers.slice(500), [{ event: triggers[500] }]);
  const expected = triggers.slice(1).reverse().map(({ time }) => time);
  assert.deepEqual(retained.map(({ time }) => time), expected);
  assert.deepEqual(records.map(({ time }) => time), expected);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /最近 1000 条/);
  assert.equal((html.match(/<th scope="row">/g) ?? []).length, 1000);
});

test("alert and entry timeouts are reported separately in the alert records", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 105, previous: 100, change: 5, threshold: 5,
    seconds: 30, requiredMultiple: 5, status: "alerted" };
  const records = mergeAlertHistory([], [{ ...spike, time: 2, status: "timed-out" }, spike], [{
    event: { ...spike, continuation: { status: "timed-out", error: "价格触发后 8 秒内未能提交订单。" } },
  }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /告警确认超时/);
  assert.match(html, /开仓超时/);
  assert.match(html, /价格触发后 8 秒内未能提交订单/);
});

test("an upgrade can report a stop replacement error independently of scoring", () => {
  const spike = { symbol: "BTCUSDT", level: 2, time: 2, price: 109, previous: 106, change: 3,
    threshold: 3, seconds: 30, requiredMultiple: 5, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike,
    continuation: { status: "queue-skipped" }, protectionError: "交易所未确认新止损单",
  } }]);
  const html = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(html, /评分队列已满/);
  assertScoreMetric(renderAlertScore(records[0]), "更新旧仓止损失败", "交易所未确认新止损单");
  const exchangeError = "Order would immediately trigger.（-2021）";
  const details = renderAlertScore({ ...records[0], protectionError: exchangeError });
  assertScoreMetric(details, "更新旧仓止损失败", "提交时标记价已满足触发条件，币安拒绝挂单");
  assertScoreMetric(details, "止损原始错误", exchangeError);
});

test("a historical alert keeps its saved total and direction", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 95, previous: 100, change: -5, threshold: -5,
    seconds: 30, requiredMultiple: 3, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "ordered", side: "short", target: 80,
      score: { total: 80, pricePoints: 60, turnoverPoints: 10, liquidationPoints: 10,
        rangePercent: 4.5, dominantSide: "short", nearSharePercent: 25 },
    }, breakoutObservation: { status: "ready", windowSeconds: 5, buyUsdt: 150, sellUsdt: 350, netPercent: -40,
      position: "recovered", targetPrice: 95, lastPrice: 94, lastTradeTime: 5000 } } }]);
  const table = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(table, /aria-haspopup="dialog"[^>]*><span><strong>80 分<\/strong> · 做空 · 已开仓<\/span>/);
  assert.doesNotMatch(table, /同向近价占比/);
  const html = renderAlertScore(records[0]);
  assertScoreMetric(html, "总分", "<strong>80 分</strong>");
  assertScoreMetric(html, "下单门槛", "80 分");
  assertScoreMetric(html, "方向", "做空");
  assertScoreMetric(html, "结果", "已开仓");
  assertScoreGroup(html, "涨跌幅", "60/60");
  assertScoreMetric(html, "振幅", "4.5%");
  assertScoreGroup(html, "强平", "10/10");
  assertScoreMetric(html, "多空分布", "空头占优");
  assertScoreMetric(html, "同向近价占比", "25%");
  assert.doesNotMatch(html, /告警后走势评估|突破后走势|门槛价|最后成交价|<h4>成交额<\/h4>|主动成交/);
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
  const html = renderAlertScore(records[0], [otherRound, trade]);
  assertScoreMetric(html, "总分", "<strong>95 分</strong>");
  assertScoreMetric(html, "结果", "开仓已成交 · 止盈挂单失败");
  assert.match(html, /触发价 0\.01864，提交时标记价已满足触发条件，币安拒绝挂单/);
  assert.match(html, /已市价平仓，成交均价 0\.02479/);
  assert.match(html, /市价平仓有 4 次被拒，最近一次原因是对手方最优价超出币安允许的价格范围/);
  assertScoreMetric(html, "原始错误", `自动保护单设置失败：${rejected}`);

  const missingTrade = renderAlertScore(records[0], [otherRound]);
  assertScoreMetric(missingTrade, "结果", "自动保护单设置失败");
  assert.match(missingTrade, /提交时标记价已满足触发条件/);
  assert.doesNotMatch(missingTrade, /止盈挂单失败|已市价平仓/);
});

test("a saved failure stays readable without a score, observation or linked trade", () => {
  const spike = { symbol: "BTCUSDT", level: 1, time: 1, price: 105, previous: 100,
    change: 5, threshold: 5, seconds: 30, requiredMultiple: 3, status: "alerted" };
  for (const [error, reason] of [
    ["自动保护单设置失败：开仓已成交，止损挂单失败（触发价 104）：Order would immediately trigger.（-2021）",
      "开仓已成交，止损挂单失败（触发价 104）：提交时标记价已满足触发条件，币安拒绝挂单"],
    ["开仓失败：Margin is insufficient.（-2019）", "开仓失败：可用保证金不足"],
    ["开仓失败：Invalid symbol.（-1121）", "开仓失败：当前下单环境不接受这个合约，模拟盘和实盘开放的合约可能不同"],
    ["开仓失败：Invalid symbol status for opening position.（-4140）", "开仓失败：当前交易环境不允许该合约开新仓"],
    ["Invalid symbol status for opening position.", "当前交易环境不允许该合约开新仓"],
    ["补仓失败：Invalid symbol status.（-1122）", "补仓失败：这个合约当前的交易状态不允许下单"],
    ["开仓结果待币安核对：RequestTimeout", "开仓结果待币安核对：币安接口未在请求时限内返回"],
    ["-2021", "提交时已经满足订单的触发条件，币安拒绝挂单"],
    ["-9999", "币安返回错误码 -9999，具体原因待核对"],
    ["开仓失败：Symbol is not ready.（-9999）", "开仓失败：币安返回错误码 -9999，具体原因待核对"],
  ]) {
    const html = renderAlertScore({ ...spike, continuation: { status: "failed", error } });
    assert.ok(html.includes(`>${reason}<`), html);
    if (error.includes("Invalid symbol")) assertScoreMetric(html, "原始错误", error);
  }
});

test("both lists explain a skipped entry before the user opens the details", () => {
  const error = "开仓失败：无法核对最新成交价，跳过首单。";
  const trade = { id: "x", symbol: "EDENUSDT", roundId: "round", strategy: { id: "market-spike" },
    openedAt: 1, mode: "demo", side: "long", status: "failed", error, orders: [] };
  const row = { symbol: trade.symbol, roundId: "round", time: 1, threshold: 5, change: 5, previous: 1, price: 1.05,
    status: "alerted", openingOrder: { status: "failed", error } };
  const props = { trades: [trade], activeMode: "demo", records: [row] };
  for (const component of [TradeRecords, AlertRecords]) {
    const html = renderToStaticMarkup(createElement(component, props));
    assert.match(html, /已跳过开仓/);
    assert.match(html, /模拟盘没有返回有效的最新成交价。可能是合约未开放交易、暂无成交，或接口返回的价格为空、小于等于 0 或格式异常。/);
    assert.doesNotMatch(html, /开仓失败|下单失败|尚未开放交易/);
  }
  const details = renderAlertScore(row, [trade]);
  assertScoreMetric(details, "原始错误", error);
  assert.match(details, /未提交/);
  const pending = "开仓失败：合约列表显示该合约尚未开放交易，未取得最新成交价，已跳过首单。";
  const known = formatTradingError(pending, { mode: "demo" });
  assert.match(known, /模拟盘合约尚未开放交易/);
  assert.doesNotMatch(known, /可能/);
  const missing = "开仓失败：未取得有效的最新成交价，已跳过首单。";
  assert.equal(formatTradingError(missing, { mode: "demo" }), formatTradingError(error, { mode: "demo" }));
  assert.match(formatTradingError(missing, { mode: "live" }), /实盘没有返回有效的最新成交价。可能/);
  assert.match(renderAlertScore(row), /当前交易环境没有返回有效的最新成交价。可能/);
  const tradeDetails = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  for (const html of [tradeDetails, details]) {
    assert.match(html, /可能是合约未开放交易、暂无成交/);
    assert.match(html, /首单未提交到币安/);
  }
  assert.doesNotMatch(formatTradingError(error, { mode: "live" }), /模拟盘/);
  assert.equal(describeTradingError("开仓结果待币安核对：RequestTimeout").skipped, false);
  assert.match(describeTradingError("开仓结果待币安核对：RequestTimeout").hint, /重复下单/);
});

test("exchange limits include actual prices, preserve codes in details and avoid guessing unknown prices", () => {
  const error = "开仓失败：Limit price can't be higher than 0.0226783.（-4016）";
  const trade = { id: "x", symbol: "JOEUSDT", openedAt: 1, mode: "demo", strategy: { id: "market-spike" },
    side: "long", status: "failed", amount: 1, notional: 1, error,
    orders: [{ kind: "entry", side: "buy", status: "failed", amount: 1, limitPrice: 0.02337 }] };
  const props = { trades: [trade], activeMode: "demo" };
  const table = renderToStaticMarkup(createElement(TradeRecords, props));
  assert.match(table, /限价 0.02337 高于币安上限 0.0226783/);
  const detail = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.match(detail, /-4016/);
  assert.match(formatTradingError("Limit price can't be lower than 1.2300. (-4024)"), /低于币安下限 1.2300/);
  assert.match(formatTradingError("-4016"), /价格.*上限/);
  assert.match(formatTradingError("限价平仓失败：InvalidOrder"), /限价平仓失败：订单参数/);
  assert.match(formatTradingError("下单失败：-4023"), /数量步长/);
  assert.equal(formatTradingError("账户已切换，请刷新。"), "账户已切换，请刷新。");
});

test("risk limits and missing contracts explain why nothing was submitted", () => {
  for (const [error, expected] of [
    ["进行中的交易已达上限 3 笔（PLAYGROUND_MAX_OPEN_TRADES）。", "进行中的交易已达 3 笔上限"],
    ["交易客户端中找不到 STAR/USDT:USDT。", "当前交易环境的合约列表中没有 STAR/USDT:USDT"],
    ["开仓超时：价格触发后 6 秒内未能提交订单。", "信号触发后 6 秒内未能提交首单"],
  ]) {
    const html = renderAlertScore({ openingOrder: { status: "failed", error } });
    assertScoreMetric(html, "结果", "已跳过开仓");
    assertScoreMetric(html, "原因", expected);
    assertScoreMetric(html, "原始错误", error);
  }
  assert.equal(describeTradingError("平仓失败：标记价已跌到本批初始止损价，跳过下单。").skipped, false);
  assert.equal(describeTradingError("补仓失败：交易客户端中找不到 STAR/USDT:USDT。").skipped, false);
});

test("local connection errors distinguish missing replies from exchange rejections", () => {
  assert.match(marketRequestError(new TypeError("Failed to fetch"), "读取行情"), /读取行情.*连接/);
  assert.match(marketRequestError(new DOMException("Timed out", "TimeoutError"), "市价平仓", true), /市价平仓.*超时.*核对/);
  assert.equal(marketRequestError(new Error("已有挂单"), "市价平仓", true), "市价平仓：已有挂单");
});

test("a rejected demo IOC shows the same reason in the trade record and first-alert score", () => {
  const exchangeError = "Invalid symbol status for opening position.（-4140）";
  const error = `开仓失败：${exchangeError}`;
  const reason = "开仓失败：币安模拟盘当前不允许该合约开新仓";
  const trade = {
    id: "trade", roundId: "SOMIUSDT:1:1796733962126", symbol: "SOMIUSDT", mode: "demo", side: "long",
    strategy: { id: "market-spike", name: "异动上涨监控策略" }, leverage: 1, lastSpikeLevel: 1,
    status: "failed", openedAt: 1796733965154, closedAt: 1796733965329, error,
    amount: 121, notional: 19.8803, entryPrice: null, orders: [
      { kind: "entry", side: "buy", status: "failed", triggerPrice: null, limitPrice: 0.1643, error: exchangeError },
    ],
  };
  const row = { symbol: trade.symbol, roundId: trade.roundId, continuation: { status: "evaluated" },
    openingOrder: { status: "failed", error, plannedNotional: 20 } };
  const score = renderAlertScore(row, [trade]);
  assertScoreMetric(score, "结果", "IOC 下单失败");
  assertScoreMetric(score, "原因", reason);
  assertScoreMetric(score, "原始错误", error);
  assertScoreMetric(renderAlertScore(row), "原因", "开仓失败：当前交易环境不允许该合约开新仓");
  const table = renderToStaticMarkup(createElement(TradeRecords, {
    trades: [trade], activeMode: "demo", canDelete: true, onDelete: async () => {}, onClose: async () => {},
  }));
  assert.match(table, /data-status="failed">开仓失败<\/span>/);
  const details = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assertScoreMetric(details, "失败原因", reason);
  assertScoreMetric(details, "原始错误", error);
  assertScoreMetric(details, "计划数量 / 金额 (USDT)", "121 / 19.8803");
  assert.match(details, /<dt>失败时间<\/dt>/);
  assert.doesNotMatch(details, /平仓时间/);
  assert.equal(details.split(exchangeError).length, 2);

  const unfilled = { ...trade, error: "IOC 限价单未成交，剩余委托已取消。",
    orders: [{ ...trade.orders[0], status: "canceled", error: null }] };
  const unfilledDetails = renderToStaticMarkup(createElement(TradeDetails, { trade: unfilled, execution: tradeExecution(unfilled) }));
  assertScoreMetric(unfilledDetails, "详情", unfilled.error);
  assert.match(unfilledDetails, /<dt>结束时间<\/dt>/);
});

test("a drawdown pause shows the deadline and the reason, including upgrades after a filled entry", () => {
  const pausedUntil = Date.parse("2026-12-10T18:00:00+08:00");
  const error = "近期跌幅触发保护，已暂停该币自动开仓。";
  const row = {
    symbol: "SOLUSDT", roundId: "round",
    continuation: { status: "evaluated" },
    openingOrder: { status: "drawdown-paused", pausedUntil, error },
  };
  const trade = {
    symbol: row.symbol, roundId: row.roundId, strategy: { id: "market-spike" },
    orders: [{ kind: "entry", status: "filled", amount: 1, execution: { filled: 1 } }],
  };
  for (const html of [renderAlertScore(row), renderAlertScore({ ...row, observationMinutes: 15 }, [trade])]) {
    assertScoreMetric(html, "结果", "跌幅保护 · 已暂停开仓");
    assertScoreMetric(html, "原因", error);
    assert.match(html, /<dt>暂停至<\/dt><dd><time dateTime="2026-12-10T10:00:00.000Z">/);
  }
});

test("order details explain a failed protection order after a filled entry", () => {
  const trade = {
    strategy: { name: "异动上涨监控策略" }, status: "closed", side: "long", mode: "live", closedAt: 5000,
    orders: [
      { kind: "entry", side: "buy", triggerPrice: null, status: "filled", execution: { filled: 1, quote: 100 } },
      { kind: "stop-loss", side: "sell", triggerPrice: 99, status: "failed", error: "Order would immediately trigger.（-2021）" },
    ],
  };
  const details = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.match(details, /<dt>平仓时间<\/dt>/);
  assert.match(details, /<dt>止损<\/dt><dd>触发价 99 · 失败 · 提交时标记价已满足触发条件，币安拒绝挂单/);
});

test("a historical lost breakout keeps its reason and hides retired score components", () => {
  const spike = { symbol: "BTCUSDT", level: 2, time: 1, price: 111, previous: 105, originalReference: 100, change: 5.71, threshold: 5,
    seconds: 30, requiredMultiple: 3, status: "alerted" };
  const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "breakout-lost", side: "long", target: 80,
      score: { total: 55, pricePoints: 0, turnoverPoints: 20, breakoutPoints: 0, flowPoints: 35, rangePercent: 40.54 },
    } } }]);
  const table = renderToStaticMarkup(createElement(AlertRecords, { ...emptyRecords, records }));
  assert.match(table, /<strong>55 分<\/strong> · 做多 · 突破失守，跳过下单/);
  assert.match(table, /105 \/ 111<div>原始参考价 100<\/div>/);
  const html = renderAlertScore(records[0]);
  assertScoreGroup(html, "历史振幅", "0/10");
  assertScoreMetric(html, "振幅", "40.54%");
  assert.doesNotMatch(html, /<h4>(告警后走势评估|强平|同向主动成交|成交额)<\/h4>|在币种深度调研查看强平估算|#coin-research/);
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
  const html = renderAlertScore(records[0]);
  assertScoreGroup(html, "异动前横盘平静度", "25/30");
  assertScoreMetric(html, "数据来源", "沿用本轮首报");
  assertScoreMetric(html, "整体振幅", "4% · 10/10");
  assertScoreMetric(html, "前后平均价偏移", "1.5% · 5/10");
  assertScoreMetric(html, "最大单根振幅", "0.8% · 10/10");
  assert.doesNotMatch(html, /<h4>历史振幅<\/h4>|告警成交额额外加分/);
});

test("pre-alert score shows the hourly sideways range and preserves historical scores", () => {
  const spike = { symbol: "CFGUSDT", level: 2, time: 2000, price: 110, previous: 100, change: 10,
    threshold: 3, seconds: 60, observationMinutes: 15, requiredMultiple: null, status: "alerted" };
  const renderState = (marketState, priceMaxPoints) => {
    const pricePoints = marketState?.points ?? 0;
    const records = mergeAlertHistory([], [spike], [{ event: { ...spike, continuation: {
      status: "evaluated", side: "long",
      score: { total: pricePoints, pricePoints, priceMaxPoints,
        rangePercent: marketState?.rangePercent ?? null, marketState },
    } } }]);
    return renderAlertScore(records[0]);
  };
  const current = renderState({ start: 1, end: 1000, candleCount: 12, baselinePercent: 4, rangePercent: 5, points: 95 }, 100);
  assertScoreMetric(current, "总分", "<strong>95 分</strong>");
  assertScoreGroup(current, "异动前长线走势", "95/100");
  assertScoreMetric(current, "数据来源", "沿用本轮首报");
  assertScoreMetric(current, "K 线", "12 根小时线");
  assertScoreMetric(current, "异动前横盘", "振幅 5%，首报上涨幅度 4%");
  assert.doesNotMatch(current, /告警后走势评估|重点监控|异动前上升趋势|同向主动成交|订单簿深度|告警成交额/);
  assertScoreGroup(renderState(null, 100), "异动前长线走势", "0/100");

  const state = { start: 1, end: 1000, baselinePercent: 5, rangePercent: 6.5, trendPercent: 1.25,
    peakPercent: 1.25, sidewaysPoints: 20, trendPoints: 35, points: 35, kind: "uptrend" };
  const html = renderState({ ...state, candleCount: 12 });
  assertScoreGroup(html, "异动前长线走势", "35/35");
  assertScoreMetric(html, "判定结果", "异动前上升趋势");
  assertScoreMetric(html, "数据来源", "沿用本轮首报");
  assertScoreMetric(html, "K 线", "12 根小时线");
  assert.match(html, /首报取数区间/);
  assertScoreMetric(html, "异动前横盘", "20/35（振幅 6.5%，基准 5%）");
  assertScoreMetric(html, "异动前上升趋势", "35/35（触发价涨幅 1.25%，最高涨幅 1.25%）");
  const sideways = renderState({ ...state, rangePercent: 4, sidewaysPoints: 35, kind: "sideways" });
  assertScoreGroup(sideways, "异动前长线走势", "35/35");
  assertScoreMetric(sideways, "判定结果", "异动前横盘");
  assertScoreMetric(sideways, "K 线", "1 分钟线（历史评分）");
  assertScoreMetric(sideways, "异动前上升趋势", "35/35（收盘涨幅 1.25%，最高涨幅 1.25%）");
  const belowScore = renderState({ ...state, candleCount: 1, points: 0, sidewaysPoints: 0, trendPoints: 0, kind: "sideways" });
  assertScoreMetric(belowScore, "判定结果", "未达到走势评分门槛");
  const unavailable = renderState(null);
  assertScoreGroup(unavailable, "异动前长线走势", "0/35");
  assertScoreMetric(unavailable, "数据来源", "沿用本轮首报");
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
  assert.doesNotMatch(long, /持仓到期/);
  assert.match(long, />限价平多<\/button>/);
  assert.match(long, /name="stopLossPrice"/);
  assert.match(long, /name="takeProfitPrice"/);
  assert.match(controls({ ...trade, side: "short" }), />限价平空<\/button>/);
  const pending = controls({ ...trade, orders: [{ kind: "limit-exit", status: "placed", limitPrice: 103, amount: 2,
    execution: { filled: 0.5, quote: 51.5 } }] });
  assert.match(pending, /已成交 0.5 \/ 2/);
  assert.match(pending, />撤销限价平仓单<\/button>/);
});

test("active trade details display only an applicable holding deadline", () => {
  const trade = {
    id: "trade", symbol: "BTCUSDT", strategy: { id: "market-spike", name: "异动上涨监控策略" },
    mode: "demo", side: "long", status: "open", amount: 1, notional: 100, entryPrice: 100,
    stopLoss: 95, takeProfit: 110, orders: [], deadline: null,
  };
  const details = (trade) => renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.doesNotMatch(details(trade), /到期时间/);
  assert.match(details({ ...trade, strategy: { id: "other-strategy", name: "Other" }, deadline: 1_800_000 }), /到期时间/);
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
  assert.match(html, /aria-haspopup="dialog">详情/);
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

test("a score-gated entry is displayed as a single addition without a first order", () => {
  const trade = {
    id: "scored", roundId: "round", strategy: { name: "异动上涨监控策略" }, mode: "demo", side: "long",
    status: "open", amount: 1, notional: 100, orders: [
      { kind: "entry", status: "filled", execution: { filled: 1, quote: 100 },
        increaseTrigger: { score: 85, minimumScore: 60, alertLevel: 1, alertTime: 1000 } },
    ],
  };
  const html = renderToStaticMarkup(createElement(TradeDetails, { trade, alerts: [], execution: tradeExecution(trade) }));
  assert.match(html, /第 1 次补仓.*长线走势评分 85 分（门槛 60 分）/);
  assert.doesNotMatch(html, /首单/);
  const skipped = describeTradingError("首报告警已超过开仓时限，已跳过补仓。");
  assert.equal(skipped.message, "已超过补仓提交时限");
  assert.equal(skipped.skipped, true);
});

test("trade details display separate entry profits, the addition trigger and shared exit allocation", () => {
  const trade = {
    id: "trade", roundId: "round", strategy: { name: "异动上涨监控策略" }, mode: "demo", side: "long",
    status: "closed", amount: 2, notional: 220, orders: [
      { kind: "entry", status: "filled", execution: { filled: 1, quote: 100 } },
      { kind: "add-entry", status: "filled", execution: { filled: 1, quote: 120 },
        increaseTrigger: { score: 75, minimumScore: 60, alertLevel: 2, alertTime: 1000 } },
      { kind: "exit", status: "filled", execution: { filled: 2, quote: 220 } },
    ],
  };
  const details = (alerts = []) => renderToStaticMarkup(createElement(TradeDetails, { trade, alerts, execution: tradeExecution(trade) }));
  const html = details();
  assert.match(html, /逐笔开仓收益/);
  assert.match(html, /首单.*\+9\.895.*第 1 次补仓.*-10\.115/);
  assert.match(html, /长线走势评分 75 分（门槛 60 分） · 首报 2 级/);
  assert.match(html, /整仓平仓成交额按各笔剩余数量比例分摊/);

  delete trade.orders[1].increaseTrigger;
  assert.match(details(), /历史记录缺少补仓触发评分/);
  const alert = { roundId: "round", level: 1, time: 1000, openingOrder: { tradeId: "trade" },
    continuation: { addition: true, score: { total: 68 }, target: 60 } };
  assert.match(details([alert]), /长线走势评分 68 分（门槛 60 分） · 首报 1 级/);
  assert.match(details([{ ...alert, roundId: "other" }]), /历史记录缺少补仓触发评分/);
});

test("order details group the first entry and addition by their exits and condense stop replacements", () => {
  const fill = (filled, price) => ({ filled, quote: filled * price });
  const spikeExit = { level: 1, triggerTime: 1000, stop: 0.001344, target: 0.00146 };
  const stop = (entryIndex, amount, triggerPrice, exchangeId, executed = false) => ({
    kind: "stop-loss", side: "sell", entryIndex, amount, triggerPrice, exchangeId,
    status: executed ? "triggered" : "canceled", execution: executed ? fill(amount, 0.001414) : null,
  });
  const trade = {
    strategy: { name: "异动上涨监控策略" }, mode: "demo", side: "long", status: "closed", lastSpikeLevel: 1,
    amount: 33996, notional: 47.37936, orders: [
      { kind: "entry", side: "buy", amount: 14124, spikeExit, status: "filled", exchangeId: "310736528",
        execution: fill(14124, 0.001416) },
      stop(0, 14124, 0.001344, "1000000322274789"),
      { kind: "limit-exit", entryIndex: 0, side: "sell", amount: 4237, limitPrice: 0.00146, status: "canceled",
        exchangeId: "310736535" },
      { kind: "add-entry", side: "buy", amount: 19872, spikeExit, status: "filled", exchangeId: "310736598",
        execution: fill(19872, 0.001378) },
      stop(3, 19872, 0.001344, "1000000322274883"),
      { kind: "limit-exit", entryIndex: 3, side: "sell", amount: 5961, limitPrice: 0.001421,
        status: "filled", exchangeId: "310736955", execution: fill(5961, 0.001421) },
      stop(3, 13911, 0.001344, "1000000322278526"),
      stop(0, 14124, 0.001367, "1000000322278637"),
      stop(3, 13911, 0.001367, "1000000322278646"),
      stop(0, 14124, 0.001418, "1000000322279166", true),
      stop(3, 13911, 0.001418, "1000000322279170", true),
    ],
  };
  const details = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  const [first, addition] = details.split("第 1 次补仓");
  assert.match(first, /首单.*14,124.*0\.001416/);
  assert.match(first, /止损平仓.*成交 14,124.*均价 0\.001414.*触发价 0\.001418/);
  assert.match(first, /分批止盈.*4,237.*已撤销，未见成交/);
  assert.match(addition, /分批止盈.*成交 5,961.*均价 0\.001421/);
  assert.match(addition, /止损平仓.*成交 13,911.*均价 0\.001414.*触发价 0\.001418/);
  assert.equal((details.match(/0\.001344 → 0\.001367 → 0\.001418/g) ?? []).length, 2);
  assert.doesNotMatch(details, /订单号|订单流水|310736|100000032227/);
  assert.doesNotMatch(first, /累计平仓/);
  assert.match(addition, /累计平仓.*19,872/);
});

test("a triggered stop with pending fills is visible without implying that it closed the position", () => {
  const trade = {
    strategy: { name: "异动上涨监控策略" }, mode: "demo", side: "long", status: "closing", orders: [
      { kind: "entry", status: "filled", execution: { filled: 1, quote: 100 } },
      { kind: "stop-loss", status: "placed", triggerPrice: 99, stopTriggered: true, entryIndex: 0, amount: 1 },
    ],
  };
  const details = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.match(details, /止损.*已触发，成交待核对/);
  assert.doesNotMatch(details, /止损平仓|已平仓/);
});

test("the concise order details retain the reason for a rejected addition", () => {
  const trade = {
    strategy: { name: "异动上涨监控策略" }, mode: "demo", side: "long", status: "open", orders: [
      { kind: "entry", status: "filled", execution: { filled: 1, quote: 100 } },
      { kind: "add-entry", status: "failed", amount: 2, limitPrice: 102, error: "Invalid symbol status.（-1122）" },
    ],
  };
  const details = renderToStaticMarkup(createElement(TradeDetails, { trade, execution: tradeExecution(trade) }));
  assert.match(details, /第 1 次补仓.*失败.*计划开仓.*2 · 限价 102.*这个合约当前的交易状态不允许下单/);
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

test("the account settings disable logout while the strategy is running", () => {
  const html = renderToStaticMarkup(createElement(BinanceSettings, {
    availability: "local", status: { mode: "demo", enabled: true, logoutBlockedByStrategy: true }, error: "",
  }));
  assert.match(html, /<button[^>]*\bdisabled\b[^>]*>登出<\/button>/);
  assert.match(html, /请先停止策略再登出/);
});

test("while signed out, only demo and live can be selected for login", () => {
  const html = renderToStaticMarkup(createElement(BinanceSettings, {
    availability: "local", status: { mode: "off", enabled: false }, error: "",
  }));
  assert.match(html, />登录<\/button>/);
  assert.deepEqual([...html.matchAll(/<option value="([^"]+)"/g)].map(([, value]) => value), ["demo", "live"]);
  assert.equal((html.match(/type="password"/g) ?? []).length, 2);
});

test("trade report defaults to all strategies and accounts across pages and hides incomplete totals", () => {
  const trades = Array.from({ length: 12 }, (_, i) => ({
    id: String(i), symbol: "TESTUSDT", side: "long", status: "closed", openedAt: i + 1,
    mode: i ? "demo" : "live", accountTag: i ? "abcdef" : "ghijkl",
    strategy: { id: i ? "a" : "b", name: i ? "策略一" : "策略二" },
    orders: [{ kind: "entry", execution: { filled: 1, quote: 100 } }, { kind: "exit", execution: { filled: 1, quote: 110 } }],
  }));
  const render = (historyNotice) => renderToStaticMarkup(createElement(TradeRecords, { trades, historyNotice }));
  const html = render();
  for (const text of ["全部策略", "策略一", "策略二", "开仓开始日期", "开仓结束日期", "全部账户", "模拟盘 · abcdef", "实盘 · ghijkl",
    "模拟盘与实盘合计", "累计盈利", "累计亏损", "已平仓净盈亏 · 12 笔", "+118.74", "100.00%", "12 盈 · 0 亏 · 0 平"]) assert.ok(html.includes(text), text);
  assert.doesNotMatch(render("加载中"), /已实现净盈亏/);
  trades.push({ ...trades[0], id: "warning", status: "open", error: "持仓数量待核对", orders: [] });
  assert.match(render(), /TESTUSDT 有持仓告警/);
});

test("position warning distinguishes direction, missing exchange data, legacy and resolved checks", () => {
  const trade = { id: "at", mode: "demo", status: "open", side: "long", symbol: "ATUSDT",
    strategy: { id: "market-spike" }, orders: [], openedAt: 1, error: null };
  const render = (actual) => renderToStaticMarkup(createElement(TradeRecords, {
    trades: [{ ...trade, positionCheck: actual === undefined ? undefined : { checkedAt: 100, expected: 393, actual } }],
  }));
  const more = render(523);
  for (const text of ["币安比本地多 130 AT", "本地应剩 393 AT", "币安返回 523 AT", "核对时间", "暂缓自动调整保护单"]) {
    assert.ok(more.includes(text), text);
  }
  assert.match(render(261), /币安比本地少 132 AT/);
  assert.match(render(-393), /持仓方向与本地记录相反/);
  assert.match(render(null), /未能读取币安持仓数量/);
  assert.doesNotMatch(render(null), /持仓数量不一致|币安返回 0/);
  assert.doesNotMatch(render(), /持仓核对/);
  trade.error = "交易所持仓数量与分批成交记录不符，等待核对。";
  assert.match(render(), /旧记录未保存币安数量/);
});
