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
  firstTarget: number;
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

function levelTarget(firstTarget: number, level: number, logStep: number) {
  return firstTarget * Math.exp(logStep * (level - 1));
}

function reachedLevel(firstTarget: number, price: number, logStep: number) {
  return Math.min(MAX_U32, 1 + reachedBand(firstTarget, price, logStep));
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
  const level = reachedLevel(series.firstTarget, sample.price, logStep);
  if (level <= series.latest.level) return null;
  const previous = levelTarget(series.firstTarget, level - 1, logStep);
  const target = levelTarget(series.firstTarget, level, logStep);
  const change = (sample.price - previous) / previous * 100;
  if (!Number.isFinite(change) || !Number.isFinite(target) || target <= 0) return null;
  return { level, previous, originalReference, target, threshold, sample, change, observationMinutes: rule.minutes };
}

export function restorePriceRound(row: SpikeRecord, rule: AlertObservationRule): LeveledPriceState | undefined {
  const reference = row.originalReference;
  const firstTime = Number(row.roundId?.split(":").at(-1));
  if (!reference || !Number.isSafeInteger(firstTime) || firstTime <= 0 || row.status !== "alerted") return;
  const sample = { time: row.time, price: row.price };
  // An upgrade stores the previous theoretical target and the observation step.
  const firstTarget = row.observationMinutes !== undefined && row.level >= 2
    ? row.previous / Math.exp(Math.log1p(row.threshold / 100) * (row.level - 2))
    : reference * (1 + row.threshold / 100);
  if (!Number.isFinite(firstTarget) || firstTarget <= 0 || row.level < 1) return;
  return { samples: [], latest: sample, series: {
    firstTime, lastAlertTime: row.time,
    latest: { ...row, sample, originalReference: reference, target: levelTarget(firstTarget, row.level, Math.log1p(rule.upPercent / 100)) },
    firstTarget,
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
  const firstTarget = reference * (1 + threshold / 100);
  if (!Number.isFinite(firstTarget) || firstTarget <= reference || firstTarget - sample.price > Number.EPSILON * firstTarget * 4) {
    state.samples.push(sample);
    return null;
  }
  const logStep = Math.log1p(observation.upPercent / 100);
  const level = reachedLevel(firstTarget, sample.price, logStep);
  const target = levelTarget(firstTarget, level, logStep);
  const change = (sample.price - reference) / reference * 100;
  if (!Number.isFinite(target) || !Number.isFinite(change)) return null;
  const move: PriceAlertLevel = { level, previous: reference, originalReference: reference, target, threshold, sample, change };
  state.samples.length = 0;
  state.series = {
    latest: move, firstTime: sample.sampledAt ?? sample.time,
    firstTarget,
    lastAlertTime: sample.sampledAt ?? sample.time,
  };
  return move;
}
