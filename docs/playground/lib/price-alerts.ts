export const DEFAULT_ALERT_SECONDS = 30;
export const MIN_ALERT_SECONDS = 10;
export const MAX_ALERT_SECONDS = 300;
export const MIN_ALERT_PERCENT = 2;
export const MAX_ALERT_PERCENT = 100;
export const DEFAULT_ALERT_PERCENT = 5;
export const ALERT_DAY_MS = 24 * 60 * 60 * 1000;
const BEIJING_OFFSET_MS = 8 * 60 * 60 * 1000;
const MAX_U32 = 0xffffffff;
export const DEFAULT_ALERT_OBSERVATION = { minutes: 15, upPercent: 3 };

type Sample = { time: number; price: number };
type LevelSample = Sample & { sampledAt?: number };
export type AlertObservationRule = typeof DEFAULT_ALERT_OBSERVATION;
export type PriceAlertLevel = {
  level: number; previous: number; originalReference: number; target: number;
  threshold: number; sample: LevelSample; change: number; observationMinutes?: number;
};
type PriceAlertSeries = {
  latest: PriceAlertLevel;
  highestBand: number;
  lastAlertTime: number;
  firstTime: number;
};
export type LeveledPriceState = { samples: Sample[]; latest?: Sample; series?: PriceAlertSeries };
export type AlertRatio = { ratio: number; long: number; short: number; time: number };
export type AlertMarketContext = {
  binanceAccounts: AlertRatio | null;
  binancePositions: AlertRatio | null;
};
export type SpikeRecord = {
  roundId?: string;
  symbol: string;
  time: number;
  price: number;
  previous: number;
  originalReference?: number;
  observationMinutes?: number;
  change: number;
  threshold: number;
  seconds: number;
  level: number;
  status: "pending" | "alerted" | "upgraded" | "below-threshold" | "unavailable" | "timed-out" | "skipped" | "interrupted";
};

export type SpikeIdentity = Pick<SpikeRecord, "symbol" | "time" | "threshold">;

export function getSpikeSymbols(contracts: readonly { id: string }[]): Set<string> {
  return new Set(contracts.map(({ id }) => id).filter((id) => id !== "BTCUSDT" && id !== "ETHUSDT"));
}

export function spikeKey({ symbol, time, threshold }: SpikeIdentity) {
  return `${symbol}:${time}:${threshold}`;
}

export function alertDayStart(time: number) {
  return Math.floor((time + BEIJING_OFFSET_MS) / ALERT_DAY_MS) * ALERT_DAY_MS - BEIJING_OFFSET_MS;
}

function readAlertNumber(value: string): number | null {
  const number = Number(value);
  return value.trim() && Number.isFinite(number) ? number : null;
}

export function monitorNumberOrDefault(input: unknown, fallback: number, isValid: (value: number) => boolean): number {
  const value = typeof input === "string" ? readAlertNumber(input) : typeof input === "number" ? input : null;
  return value !== null && Number.isFinite(value) && isValid(value) ? value : fallback;
}

export function isMonitorPeriod(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= MAX_U32;
}

export function parseAlertObservation(minutesInput: unknown, upInput: unknown): AlertObservationRule {
  return {
    minutes: monitorNumberOrDefault(minutesInput, DEFAULT_ALERT_OBSERVATION.minutes, isMonitorPeriod),
    upPercent: monitorNumberOrDefault(upInput, DEFAULT_ALERT_OBSERVATION.upPercent,
      (value) => value > 0 && value <= MAX_ALERT_PERCENT),
  };
}

function clamp(value: number, min: number, max: number) {
  return Math.min(max, Math.max(min, value));
}

function readSignedThreshold(value: string): number | null {
  return readAlertNumber(value.trim().replace(/%$/, ""));
}

export function clampAlertThreshold(value: string): number | null {
  const threshold = readSignedThreshold(value);
  return threshold === null ? null : clamp(threshold, MIN_ALERT_PERCENT, MAX_ALERT_PERCENT);
}

export function restoreAlertThreshold(value: string): number | null {
  const threshold = readSignedThreshold(value);
  return threshold === null || threshold <= 0 ? null : clamp(threshold, MIN_ALERT_PERCENT, MAX_ALERT_PERCENT);
}

export function parseAlertSeconds(value: string): number | null {
  const seconds = Number(value);
  return Number.isInteger(seconds) && seconds >= MIN_ALERT_SECONDS && seconds <= MAX_ALERT_SECONDS ? seconds : null;
}

export function restoreAlertSeconds(value: string): number | null {
  const seconds = Number(value);
  return Number.isInteger(seconds) && seconds >= 1 ? Math.min(MAX_ALERT_SECONDS, Math.max(MIN_ALERT_SECONDS, seconds)) : null;
}

function isNewSample(sample: Sample, previous?: Sample) {
  return Number.isFinite(sample.price) && sample.price > 0 && Number.isFinite(sample.time) &&
    sample.time > (previous?.time ?? 0);
}

function pruneSamples(samples: Sample[], cutoff: number) {
  while (samples[0] && samples[0].time < cutoff) samples.shift();
}

function firstMove(originalReference: number, sample: LevelSample, threshold: number): PriceAlertLevel | null {
  const factor = 1 + threshold / 100;
  let level = 0;
  let target = originalReference;
  let previous = originalReference;
  for (;;) {
    const next = target * factor;
    if (!Number.isFinite(next) || next <= 0 || next === target) break;
    const atTarget = Math.abs(sample.price - next) <= Number.EPSILON * Math.max(sample.price, next) * 4;
    if (!atTarget && sample.price < next) break;
    previous = target;
    target = next;
    level++;
  }
  return level === 0 ? null
    : { level, previous, originalReference, target, threshold, sample, change: (sample.price - previous) / previous * 100 };
}

function reachedBand(reference: number, price: number, logStep: number) {
  if (!Number.isFinite(logStep) || logStep === 0) return 0;
  const bands = Math.log(price / reference) / logStep;
  // Absorb rounding when the price is exactly on a compounded threshold.
  const tolerance = Math.min(0.000_001, Number.EPSILON * 8 * (Math.abs(bands) + 1 / Math.abs(logStep)));
  return clamp(Math.floor(bands + tolerance), 0, MAX_U32);
}

function observationUpgrade(series: PriceAlertSeries, sample: LevelSample, rule: AlertObservationRule): PriceAlertLevel | null {
  const { originalReference } = series.latest;
  const threshold = rule.upPercent;
  const logStep = Math.log1p(threshold / 100);
  const band = reachedBand(originalReference, sample.price, logStep);
  if (band <= series.highestBand) return null;
  const level = Math.min(MAX_U32, series.latest.level + band - series.highestBand);
  const previous = originalReference * Math.exp(logStep * (band - 1));
  const target = originalReference * Math.exp(logStep * band);
  const change = (sample.price - previous) / previous * 100;
  if (level === series.latest.level || !Number.isFinite(change) || !Number.isFinite(target) || target <= 0) return null;
  series.highestBand = band;
  return { level, previous, originalReference, target, threshold, sample, change, observationMinutes: rule.minutes };
}

export function restorePriceRound(row: SpikeRecord, rule: AlertObservationRule): LeveledPriceState | undefined {
  const reference = row.originalReference;
  const firstTime = Number(row.roundId?.split(":").at(-1));
  if (!reference || !Number.isSafeInteger(firstTime) || firstTime <= 0 || row.status !== "alerted") return;
  const sample = { time: row.time, price: row.price };
  return { samples: [], latest: sample, series: {
    firstTime, lastAlertTime: row.time,
    latest: { ...row, sample, originalReference: reference, target: row.price },
    highestBand: reachedBand(reference, row.price, Math.log1p(rule.upPercent / 100)),
  } };
}

export function recordPriceLevel(state: LeveledPriceState, sample: LevelSample, threshold: number, seconds: number,
  observation: AlertObservationRule = DEFAULT_ALERT_OBSERVATION, held = false) {
  if (!isNewSample(sample, state.latest)) return null;
  state.latest = sample;
  const series = state.series;
  if (series) {
    const elapsed = (sample.sampledAt ?? sample.time) - series.lastAlertTime;
    if (held || elapsed < observation.minutes * 60_000) {
      if (elapsed < 0) return null;
      const move = observationUpgrade(series, sample, observation);
      if (!move) return null;
      series.latest = move;
      series.lastAlertTime = sample.sampledAt ?? sample.time;
      return move;
    }
    state.series = undefined;
    state.samples.push(sample);
    return null;
  }

  if (held) {
    state.samples.length = 0;
    return null;
  }
  pruneSamples(state.samples, sample.time - seconds * 1000);
  let reference = sample.price;
  for (const prior of state.samples) {
    reference = Math.min(reference, prior.price);
  }
  const move = firstMove(reference, sample, threshold);
  if (!move) {
    state.samples.push(sample);
    return null;
  }
  const logStep = Math.log1p(observation.upPercent / 100);
  state.samples.length = 0;
  state.series = {
    latest: move, firstTime: sample.sampledAt ?? sample.time,
    highestBand: reachedBand(reference, sample.price, logStep),
    lastAlertTime: sample.sampledAt ?? sample.time,
  };
  return move;
}
