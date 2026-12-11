import assert from "node:assert/strict";
import { test } from "node:test";
import { tradeEntryBreakdown, tradeExecution } from "./trading-types.ts";

test("combines partial exits before calculating long and short net PnL", () => {
  const orders = [
    { kind: "entry", execution: { filled: 1, quote: 100 } },
    { kind: "stop-loss", execution: { filled: 0.4, quote: 36 } },
    { kind: "exit", execution: { filled: 0.6, quote: 57 } },
  ];
  const summary = tradeExecution({ side: "long", orders });
  assert.equal(summary.entryPrice, 100);
  assert.equal(summary.exitPrice, 93);
  assert.equal(summary.entryFee, 0.05);
  assert.equal(summary.exitFee, 0.0465);
  assert.ok(Math.abs(summary.netPnl - (-7.0965)) < 1e-10);
  assert.ok(Math.abs(tradeExecution({ side: "short", orders }).netPnl - 6.9035) < 1e-10);
});

test("does not turn a trigger or unverified historic price into an execution", () => {
  const orders = [
    { kind: "entry", execution: { filled: 1, quote: 100 } },
    { kind: "take-profit", triggerPrice: 110, average: 110, execution: null },
  ];
  assert.deepEqual(tradeExecution({ side: "long", orders }), {
    entryPrice: 100, exitPrice: null, entryFee: 0.05, exitFee: null, netPnl: null,
  });
  orders[1].execution = { filled: 0.5, quote: 55 };
  assert.equal(tradeExecution({ side: "long", orders }).netPnl, null);
});

const fill = (kind, filled, quote, entryIndex) => ({ kind, execution: { filled, quote }, entryIndex });

test("attributes linked exits to the matching first entry and addition", () => {
  const trade = { side: "long", orders: [
    fill("entry", 2, 200),
    fill("limit-exit", 1, 115, 0),
    fill("add-entry", 1, 108),
    fill("stop-loss", 1, 98, 2),
    fill("stop-loss", 1, 105, 0),
  ] };
  const { entries: [first, addition], sharedExitAllocated } = tradeEntryBreakdown(trade);
  assert.equal(sharedExitAllocated, false);
  assert.equal(first.exit.quote, 220);
  assert.equal(addition.exit.quote, 98);
  assert.equal(first.netPnl.toFixed(3), "19.790");
  assert.equal(addition.netPnl.toFixed(3), "-10.103");
  assert.ok(Math.abs(first.netPnl + addition.netPnl - tradeExecution(trade).netPnl) < 1e-10);
});

test("splits a complete shared exit by the remaining quantities after linked exits", () => {
  const trade = { side: "short", orders: [
    fill("entry", 2, 200),
    fill("add-entry", 2, 180),
    fill("limit-exit", 1, 95, 0),
    fill("exit", 3, 240),
  ] };
  const result = tradeEntryBreakdown(trade);
  assert.equal(result.sharedExitAllocated, true);
  assert.deepEqual(result.entries.map(({ exit, fullyClosed }) => [exit.filled, exit.quote, fullyClosed]),
    [[2, 175, true], [2, 160, true]]);
  assert.ok(Math.abs(result.entries.reduce((sum, entry) => sum + entry.netPnl, 0) - tradeExecution(trade).netPnl) < 1e-10);
});

test("uses matched partial fills while a shared exit and a fill price are still unverified", () => {
  const { entries: [first, addition, canceled], unallocatedExit } = tradeEntryBreakdown({ side: "long", orders: [
    fill("entry", 2, 200),
    { ...fill("limit-exit", 1, 110, 0), reportedFilled: 1.5 },
    fill("add-entry", 1, 108),
    fill("exit", 0.5, 52),
    { kind: "add-entry", status: "canceled" },
  ] });
  assert.equal(first.exit.filled, 1);
  assert.equal(first.netPnl.toFixed(3), "9.895");
  assert.equal(first.fullyClosed, false);
  assert.equal(first.needsReview, true);
  assert.equal(addition.netPnl, null);
  assert.equal(canceled.entry, null);
  assert.equal(unallocatedExit, true);
});

test("keeps a linked exit with a missing reference unattributed", () => {
  const { entries: [first], unallocatedExit } = tradeEntryBreakdown({ side: "long", orders: [
    fill("entry", 1, 100),
    fill("exit", 1, 112, 99),
  ] });
  assert.equal(first.netPnl, null);
  assert.equal(unallocatedExit, true);
});
