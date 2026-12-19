import { test } from "node:test";
import assert from "node:assert/strict";
import {
  alertDayStart, clampAlertThreshold, DEFAULT_ALERT_OBSERVATION,
  getSpikeSymbols, parseAlertObservation, parseAlertSeconds,
  recordPriceLevel, restorePriceRound,
  restoreAlertSeconds, restoreAlertThreshold,
} from "./price-alerts.ts";

test("the spike monitor excludes BTCUSDT and ETHUSDT by exact contract ID", () => {
  const contracts = ["BTCUSDT", "ETHUSDT", "SOLUSDT", "ETHFIUSDT"].map((id) => ({ id }));
  assert.deepEqual(getSpikeSymbols(contracts), new Set(["SOLUSDT", "ETHFIUSDT"]));
});

test("alert daily changes use the Beijing calendar day of the trigger", () => {
  const midnight = Date.UTC(2026, 10, 23, 16);
  assert.equal(alertDayStart(midnight - 1), Date.UTC(2026, 10, 22, 16));
  assert.equal(alertDayStart(midnight), midnight);
  assert.equal(alertDayStart(midnight + 12 * 3_600_000), midnight);
});

test("upgrades compound from the first theoretical target even when the first quote overshoots", () => {
  const state = { samples: [] };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30);
  assert.equal(tick(1000, 100), null);
  const first = tick(11000, 108);
  assert.equal(first.level, 1);
  assert.equal(first.target, 105);
  assert.equal(state.series.latest, first);
  assert.equal(tick(40000, 108.1499), null);
  const second = tick(95000, 108.15);
  assert.equal(second.level, 2);
  assert.ok(Math.abs(second.previous - 105) < 1e-10);
  assert.ok(Math.abs(second.target - 108.15) < 1e-10);
  assert.equal(second.threshold, 3);
  assert.equal(second.originalReference, 100);
  assert.equal(tick(150000, 111.3944), null);
  assert.equal(tick(151000, 111.3945).level, 3);
});

test("a direct jump and a staged rise reach the same levels and fifth-level cutoff", () => {
  for (const prices of [[100], [100, 105, 107, 110]]) {
    const state = { samples: [] };
    let time = 0;
    const tick = (price) => recordPriceLevel(state, { time: ++time, price }, 5, 30);
    prices.forEach(tick);
    const fourth = tick(116);
    assert.equal(fourth.level, 4);
    assert.ok(Math.abs(fourth.target - 114.736335) < 1e-10);
    if (prices.length === 1) assert.equal(fourth.change, 16);
    assert.equal(tick(108), null);
    assert.equal(tick(118.1784), null);
    const fifth = tick(118.17842505);
    assert.equal(fifth.level, 5);
    assert.equal(fifth.previous, fourth.target);
  }
});

test("fast rises can skip levels, including the first alert", () => {
  const state = { samples: [] };
  const observation = { minutes: 15, upPercent: 5 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, observation);
  assert.equal(tick(1000, 150), null);
  assert.equal(tick(1500, 100), null);
  const first = tick(2000, 116);
  assert.equal(first.level, 3);
  const next = tick(3000, 128);
  assert.equal(next.level, 5);
});

test("each upgrade resets the configured deadline and expiry starts a fresh round", () => {
  const state = { samples: [] };
  const rule = { minutes: 2, upPercent: 5 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 5, 30, rule);
  tick(1000, 100);
  const first = tick(2000, 108);
  assert.equal(first.level, 1);
  assert.equal(tick(121999, 111).level, 2);
  assert.equal(tick(125000, 112), null);
  assert.equal(tick(200000, 115.7625).level, 3);
  assert.equal(tick(319998, 101), null);
  assert.equal(tick(319999, 115.7625), null);
  assert.equal(state.series.latest.level, 3);
  assert.equal(tick(320000, 121.56), null);
  assert.equal(state.series, undefined);
  const next = tick(321000, 128);
  assert.equal(next.level, 1);
  assert.equal(next.originalReference, 121.56);
  assert.equal(state.series.latest.level, 1);
});

test("price retracements and active trades do not restart a confirmed round", () => {
  const state = { samples: [] };
  const observation = { minutes: 8, upPercent: 4 };
  const tick = (time, price) => recordPriceLevel(state, { time, price }, 3, 30, observation);
  tick(1000, 100);
  const first = tick(2000, 103);
  assert.equal(first.level, 1);
  assert.equal(tick(3000, 103.9), null);
  for (const [time, price, level] of [[4000, 107.12, 2], [96000, 111.4048, 3]]) {
    const upgrade = tick(time, price);
    assert.equal(upgrade.level, level);
    assert.equal(upgrade.threshold, 4);
    assert.equal(upgrade.originalReference, 100);
    assert.equal(upgrade.observationMinutes, 8);
  }
  assert.equal(tick(97000, 101), null);
  assert.equal(tick(98000, 111.4048), null);
  assert.equal(tick(99000, 100), null);
  assert.equal(state.series.firstTime, 2000);
  assert.equal(tick(100000, 90), null);
  assert.equal(tick(101000, 97), null);
  const restored = restorePriceRound({ ...state.series.latest, time: 96000, price: 112,
    status: "alerted", roundId: "TEST:1:2000" }, observation);
  assert.equal(recordPriceLevel(restored, { time: 600000, price: 115.86 }, 3, 30, observation, true), null);
  assert.equal(recordPriceLevel(restored, { time: 601000, price: 115.860992 }, 3, 30, observation, true).level, 4);
  assert.equal(restored.series.firstTime, 2000);
  assert.equal(tick(576000, 90), null);
  const next = tick(577000, 92.7);
  assert.equal(next.threshold, 3);
  assert.equal(next.originalReference, 90);
});

test("observation settings default each invalid field independently", () => {
  assert.deepEqual(DEFAULT_ALERT_OBSERVATION, { minutes: 15, upPercent: 3 });
  assert.deepEqual(parseAlertObservation("15", "3"), DEFAULT_ALERT_OBSERVATION);
  assert.deepEqual(parseAlertObservation(22, 3.25), { minutes: 22, upPercent: 3.25 });
  for (const value of ["", " ", "abc", 0, 1.5, 4_294_967_296, null]) {
    assert.deepEqual(parseAlertObservation(value, 5), { minutes: 15, upPercent: 5 });
  }
  for (const value of ["", "abc", Infinity, -5, 0, 101, undefined]) {
    assert.deepEqual(parseAlertObservation(22, value), { minutes: 22, upPercent: 3 });
  }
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
  assert.equal(alert.originalReference, 40);
});

test("the upward threshold includes an exact trigger at the window boundary", () => {
  for (const [seconds, threshold, baseline, target] of [[10, 2, 0.01, 0.0102], [30, 5, 100, 105], [180, 50, 100, 150]]) {
    const time = 1000 + seconds * 1000;
    const state = { samples: [] };
    recordPriceLevel(state, { time: 1000, price: baseline }, threshold, seconds);
    assert.equal(recordPriceLevel(state, { time, price: target }, threshold, seconds)?.level, 1);

    const expired = { samples: [] };
    recordPriceLevel(expired, { time: 1000, price: baseline }, threshold, seconds);
    assert.equal(recordPriceLevel(expired, { time, price: target * 0.99999 }, threshold, seconds), null);
    assert.equal(recordPriceLevel(expired, { time: time + 1, price: target }, threshold, seconds), null);
  }
});
