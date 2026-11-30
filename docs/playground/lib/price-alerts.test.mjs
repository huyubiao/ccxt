import { test } from "node:test";
import assert from "node:assert/strict";
import {
  alertDayStart, clampAlertThreshold, clampTurnoverMultiple, DEFAULT_ALERT_OBSERVATION,
  getTurnoverBaseline, getTurnoverMultiple, parseAlertObservation, parseAlertSeconds,
  recordPriceLevel,
  restoreAlertSeconds, restoreAlertThreshold, restoreTurnoverMultiple, settlePriceAlert,
} from "./price-alerts.ts";

const checkedVolume = { turnover: 390_000, baseline: 120_000, multiple: 3.25 };

function confirmFirst(state, trigger, confirmedAt = trigger.move.sample.time) {
  settlePriceAlert(state, trigger.pending, { volume: checkedVolume, confirmedAt });
}

test("alert daily changes use the Beijing calendar day of the trigger", () => {
  const midnight = Date.UTC(2026, 10, 23, 16);
  assert.equal(alertDayStart(midnight - 1), Date.UTC(2026, 10, 22, 16));
  assert.equal(alertDayStart(midnight), midnight);
  assert.equal(alertDayStart(midnight + 12 * 3_600_000), midnight);
});

test("observation levels use the original reference even when the first trigger overshoots", () => {
  const state = { samples: [] };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30);
  assert.equal(tick(1000, 100), null);
  const first = tick(11000, 108);
  assert.equal(first.needsTurnover, true);
  assert.equal(first.move.level, 1);
  assert.equal(first.move.target, 105);
  confirmFirst(state, first);
  assert.equal(state.series.latest, first.move);
  assert.equal(tick(40000, 109.2726), null);
  const second = tick(95000, 109.2727);
  assert.equal(second.needsTurnover, false);
  assert.equal(second.move.level, 2);
  assert.ok(Math.abs(second.move.previous - 106.09) < 1e-10);
  assert.ok(Math.abs(second.move.target - 109.2727) < 1e-10);
  assert.equal(second.move.threshold, 3);
  assert.deepEqual(second.volume, checkedVolume);
  assert.equal(second.move.originalReference, 100);
  assert.equal(tick(150000, 112.5508), null);
  assert.equal(tick(151000, 112.550881).move.level, 3);
});

test("fast rises can skip levels, including the first alert", () => {
  const state = { samples: [] };
  const observation = { minutes: 15, upPercent: 5 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, observation);
  assert.equal(tick(1000, 150), null);
  assert.equal(tick(1500, 100), null);
  const first = tick(2000, 116);
  assert.equal(first.move.level, 3);
  assert.equal(first.needsTurnover, true);
  confirmFirst(state, first);
  const next = tick(3000, 128);
  assert.equal(next.move.level, 5);
  assert.equal(next.needsTurnover, false);
});

test("observation starts at confirmation and uses only subsequent prices for upgrades", () => {
  const state = { samples: [] };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30);
  tick(1000, 100);
  const first = tick(2000, 108);
  assert.equal(tick(3000, 116), null);
  assert.equal(tick(2500, 125), null);
  assert.equal(tick(4000, 110), null);
  assert.equal(state.series, undefined);
  confirmFirst(state, first, 5000);
  assert.equal(state.series.latest, first.move);
  assert.equal(tick(4500, 122), null);
  const next = tick(6000, 110.25);
  assert.equal(next.needsTurnover, false);
  assert.equal(next.move.level, 2);
});

test("a failed turnover check allows a fresh short-window trigger immediately", () => {
  const state = { samples: [] };
  const rule = { ...DEFAULT_ALERT_OBSERVATION, minutes: 1 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, rule);
  tick(1000, 100);
  const first = tick(2000, 105);
  assert.equal(tick(3000, 110.25), null);
  settlePriceAlert(state, first.pending, null);
  confirmFirst(state, first);
  assert.equal(state.series, undefined);
  const next = tick(4000, 116);
  assert.equal(next.needsTurnover, true);
  assert.equal(next.move.level, 1);
  assert.equal(next.move.originalReference, 110.25);
});

test("each upgrade resets the configured deadline and expiry requires a fresh check", () => {
  const state = { samples: [] };
  const rule = { minutes: 2, upPercent: 5 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, rule);
  tick(1000, 100);
  const first = tick(2000, 108);
  confirmFirst(state, first, 5000);
  assert.equal(tick(124999, 111).move.level, 2);
  assert.equal(tick(125000, 112), null);
  assert.equal(tick(200000, 115.7625).move.level, 3);
  assert.equal(tick(319998, 101), null);
  assert.equal(tick(319999, 115.7625), null);
  assert.equal(state.series.latest.level, 3);
  assert.equal(tick(320000, 121.56), null);
  assert.equal(state.series, undefined);
  const next = tick(321000, 128);
  assert.equal(next.needsTurnover, true);
  assert.equal(next.move.level, 1);
  assert.equal(next.move.originalReference, 121.56);
  confirmFirst(state, first);
  assert.equal(state.series, undefined);
  confirmFirst(state, next);
  assert.equal(state.series.latest.level, 1);
});

test("compounded observation bands ignore declines and restart after returning to the reference", () => {
  const state = { samples: [] };
  const observation = { minutes: 8, upPercent: 4 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 3, 30, observation);
  tick(1000, 100);
  const first = tick(2000, 103);
  assert.equal(first.move.level, 1);
  confirmFirst(state, first);
  assert.equal(tick(3000, 103.9), null);
  for (const [time, price, level] of [[4000, 104, 2], [96000, 108.16, 3]]) {
    const upgrade = tick(time, price);
    assert.equal(upgrade.move.level, level);
    assert.equal(upgrade.move.threshold, 4);
    assert.equal(upgrade.move.originalReference, 100);
    assert.equal(upgrade.move.observationMinutes, 8);
    assert.equal(upgrade.needsTurnover, false);
  }
  assert.equal(tick(97000, 101), null);
  assert.equal(tick(98000, 108.16), null);
  assert.equal(tick(99000, 100), null);
  assert.equal(state.series, undefined);
  assert.equal(tick(100000, 97), null);
  assert.equal(tick(101000, 90), null);
  const next = tick(102000, 92.7);
  assert.equal(next.needsTurnover, true);
  assert.equal(next.move.threshold, 3);
  assert.equal(next.move.originalReference, 90);
});

test("a late turnover response cannot confirm a round that returned to the reference", () => {
  const state = { samples: [] };
  const rule = { ...DEFAULT_ALERT_OBSERVATION, minutes: 1 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, rule);
  tick(1000, 100);
  const old = tick(2000, 105);
  assert.equal(tick(3000, 99), null);
  assert.equal(state.series, undefined);
  assert.equal(tick(4000, 94), null);
  const next = tick(5000, 99);
  assert.equal(next.move.threshold, 5);
  confirmFirst(state, old);
  settlePriceAlert(state, old.pending, null);
  assert.equal(state.series, undefined);
  confirmFirst(state, next);
  assert.equal(state.series.latest.originalReference, 94);
});

test("observation settings accept integer minutes and a positive upward percentage", () => {
  assert.deepEqual(DEFAULT_ALERT_OBSERVATION, { minutes: 15, upPercent: 3 });
  assert.deepEqual(parseAlertObservation("15", "3"), DEFAULT_ALERT_OBSERVATION);
  assert.deepEqual(parseAlertObservation(22, 3.25), { minutes: 22, upPercent: 3.25 });
  for (const input of [[0, 5], [1.5, 5], [15, ""], [15, Infinity], [15, -5], [15, 101]]) {
    assert.equal(parseAlertObservation(...input), null);
  }
});

test("turnover input clamps numeric values to 2 through 100 times", () => {
  for (const value of ["0", "-2", "1.99", "2"]) assert.equal(clampTurnoverMultiple(value), 2);
  assert.equal(clampTurnoverMultiple(" 2.25 "), 2.25);
  for (const value of ["100", "100.01", "150"]) assert.equal(clampTurnoverMultiple(value), 100);
  for (const value of ["", " ", "Infinity", "abc"]) assert.equal(clampTurnoverMultiple(value), null);
});

test("saved turnover settings are clamped to the current limits", () => {
  assert.equal(restoreTurnoverMultiple("1.25"), 2);
  assert.equal(restoreTurnoverMultiple("120"), 100);
  assert.equal(restoreTurnoverMultiple("3.5"), 3.5);
  assert.equal(restoreTurnoverMultiple(""), null);
});

test("turnover baseline scales the median of 60 complete minutes to the configured window", () => {
  const minutes = [...Array(30).fill(200), ...Array(29).fill(100), 1_000_000,];
  assert.equal(getTurnoverBaseline(minutes, 30), 100);
  assert.equal(getTurnoverBaseline(minutes, 300), 1000);
  assert.equal(getTurnoverBaseline([...minutes.slice(0, -1), undefined], 60), null);
  assert.equal(getTurnoverBaseline(minutes.slice(1), 60), null);
  assert.equal(getTurnoverBaseline(Array(60).fill(0), 60), null);
});

test("turnover multiples distinguish missing data from a measured zero", () => {
  assert.equal(getTurnoverMultiple({ turnover: 300, baseline: 100 }), 3);
  assert.equal(getTurnoverMultiple({ turnover: 0, baseline: 100 }), 0);
  assert.equal(getTurnoverMultiple({ turnover: null, baseline: 100 }), null);
  assert.equal(getTurnoverMultiple({ turnover: 300, baseline: null }), null);
  assert.equal(getTurnoverMultiple({ turnover: 300, baseline: 0 }), null);
});

test("threshold inputs clamp to the upward range and support percent formatting", () => {
  assert.equal(clampAlertThreshold("+3.5"), 3.5);
  for (const value of ["-5", "0", "1.99%", "2%"]) assert.equal(clampAlertThreshold(value), 2);
  for (const value of ["100%", "100.01", "250"]) assert.equal(clampAlertThreshold(value), 100);
  for (const value of ["", "%", "Infinity", "abc"]) assert.equal(clampAlertThreshold(value), null);
});

test("custom windows accept whole seconds within the supported range", () => {
  for (const seconds of [10, 180, 300]) assert.equal(parseAlertSeconds(String(seconds)), seconds);
  for (const value of ["", "0", "-1", "9", "10.5", "301", "3600", "Infinity"]) assert.equal(parseAlertSeconds(value), null);
});

test("older settings restore only positive thresholds within the supported bounds", () => {
  assert.equal(restoreAlertThreshold("0.5%"), 2);
  assert.equal(restoreAlertThreshold("-2.5%"), null);
  assert.equal(restoreAlertThreshold("150%"), 100);
  assert.equal(restoreAlertSeconds("3600"), 300);
  assert.equal(restoreAlertSeconds("60"), 60);
  assert.equal(restoreAlertSeconds("5"), 10);
  assert.equal(restoreAlertSeconds("1.5"), null);
});

test("upward thresholds use the earlier low and ignore out-of-order ticks", () => {
  const state = { samples: [] };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 25, 30);
  tick(1000, 80);
  assert.equal(tick(2000, 40), null);
  assert.equal(tick(1500, 1), null);
  const alert = tick(3000, 50);
  assert.equal(alert.move.originalReference, 40);
  assert.equal(alert.needsTurnover, true);
});

test("the upward threshold includes an exact trigger at the window boundary", () => {
  for (const [seconds, threshold, baseline, target] of [[10, 2, 0.01, 0.0102], [30, 5, 100, 105], [180, 50, 100, 150]]) {
    const time = 1000 + seconds * 1000;
    const state = { samples: [] };
    recordPriceLevel(state, { time: 1000, price: baseline }, threshold, seconds);
    assert.equal(recordPriceLevel(state, { time, price: target }, threshold, seconds).needsTurnover, true);

    const expired = { samples: [] };
    recordPriceLevel(expired, { time: 1000, price: baseline }, threshold, seconds);
    assert.equal(recordPriceLevel(expired, { time, price: target * 0.99999 }, threshold, seconds), null);
    assert.equal(recordPriceLevel(expired, { time: time + 1, price: target }, threshold, seconds), null);
  }
});
