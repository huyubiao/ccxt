use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const MIN_WINDOW_SECONDS: u32 = 10;
pub const MAX_WINDOW_SECONDS: u32 = 300;
pub const MARKET_SPIKE_ID: &str = "market-spike";
pub const MARKET_SPIKE_NAME: &str = "异动上涨监控策略";
pub(crate) const SPIKE_DEADLINE_MS: i64 = 8_000;
const MIN_INITIAL_NOTIONAL: f64 = 5.0;
const MIN_PERCENT: f64 = 2.0;
const MAX_PERCENT: f64 = 100.0;
pub(crate) const STOP_WINDOW_MS: i64 = 30_000;

pub(crate) fn spike_deadline(trigger: i64) -> tokio::time::Instant {
    let remaining = (trigger + SPIKE_DEADLINE_MS - crate::now_ms()).max(0) as u64;
    tokio::time::Instant::now() + Duration::from_millis(remaining)
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ObservationRule {
    pub minutes: u32,
    pub up_percent: f64,
}

impl Default for ObservationRule {
    fn default() -> Self {
        Self {
            minutes: 15,
            up_percent: 3.0,
        }
    }
}

impl ObservationRule {
    fn is_valid(self) -> bool {
        self.minutes > 0 && self.up_percent > 0.0 && self.up_percent <= MAX_PERCENT
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub enabled: bool,
    pub notify: bool,
    pub up: f64,
    pub seconds: u32,
    #[serde(default)]
    pub observation: ObservationRule,
    #[serde(default)]
    pub continuation: ContinuationRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContinuationRule {
    pub auto_trade: bool,
    pub lookback_hours: u32,
    pub stop_loss_percent: f64,
    pub take_profit_percent: f64,
    pub initial_notional: f64,
    pub max_round_notional: f64,
}

impl Default for ContinuationRule {
    fn default() -> Self {
        Self {
            auto_trade: false, lookback_hours: 12,
            stop_loss_percent: 1.0, take_profit_percent: 1.0,
            initial_notional: MIN_INITIAL_NOTIONAL,
            max_round_notional: MIN_INITIAL_NOTIONAL,
        }
    }
}

impl Rule {
    pub fn from_settings(mut value: Value) -> serde_json::Result<Self> {
        if let Some(settings) = value.as_object_mut() {
            let defaults = Self::default();
            let valid_period = |value: &Value| value.as_u64().is_some_and(|period| (1..=u64::from(u32::MAX)).contains(&period));
            if let Some(observation) = settings.get_mut("observation").and_then(Value::as_object_mut) {
                default_setting(observation, "minutes", json!(defaults.observation.minutes), valid_period);
                default_setting(observation, "upPercent", json!(defaults.observation.up_percent), |value| {
                    value.as_f64().is_some_and(|percent| percent > 0.0 && percent <= MAX_PERCENT)
                });
            }
            if let Some(continuation) = settings.get_mut("continuation").and_then(Value::as_object_mut) {
                default_setting(continuation, "lookbackHours", json!(defaults.continuation.lookback_hours), valid_period);
                let initial = continuation.get("initialNotional").cloned().unwrap_or(json!(MIN_INITIAL_NOTIONAL));
                continuation.entry("maxRoundNotional").or_insert(initial);
            }
        }
        serde_json::from_value(value)
    }

    pub fn is_valid(self) -> bool {
        (MIN_PERCENT..=MAX_PERCENT).contains(&self.up)
            && (MIN_WINDOW_SECONDS..=MAX_WINDOW_SECONDS).contains(&self.seconds)
            && self.observation.is_valid()
            && self.continuation.lookback_hours >= 1
            && (0.1..=20.0).contains(&self.continuation.stop_loss_percent)
            && (0.1..=50.0).contains(&self.continuation.take_profit_percent)
            && self.continuation.initial_notional.is_finite()
            && self.continuation.initial_notional >= MIN_INITIAL_NOTIONAL
            && self.continuation.max_round_notional.is_finite()
            && self.continuation.max_round_notional >= self.continuation.initial_notional
    }

    pub fn restore_saved(mut self) -> Self {
        self.up = self.up.clamp(MIN_PERCENT, MAX_PERCENT);
        self.seconds = self.seconds.max(MIN_WINDOW_SECONDS);
        self.continuation.max_round_notional = self.continuation.max_round_notional.max(self.continuation.initial_notional);
        self
    }
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            enabled: false,
            notify: false,
            up: 5.0,
            seconds: 30,
            observation: ObservationRule::default(),
            continuation: ContinuationRule::default(),
        }
    }
}

fn default_setting(settings: &mut Map<String, Value>, key: &str, fallback: Value, is_valid: impl FnOnce(&Value) -> bool) {
    let value = settings.entry(key).or_insert(Value::Null);
    if !is_valid(value) {
        *value = fallback;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub time: i64,
    pub price: f64,
}

pub(crate) const DRAWDOWN_PAUSE_MS: i64 = 3_600_000;
pub(crate) const DRAWDOWN_PAUSE_REASON: &str = "近期跌幅触发保护，已暂停该币自动开仓。";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Move {
    pub level: u32,
    pub previous: f64,
    pub original_reference: f64,
    pub first_trigger_time: i64,
    pub target: f64,
    pub threshold: f64,
    pub sample: Sample,
    pub change: f64,
    pub observation_minutes: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpikeLevels {
    first_target: f64,
    observation_step: f64,
}

impl SpikeLevels {
    fn new(reference: f64, up: f64, observation: ObservationRule) -> Self {
        Self {
            first_target: reference * (1.0 + up / 100.0),
            observation_step: (observation.up_percent / 100.0).ln_1p(),
        }
    }

    fn reached(self, price: f64) -> u32 {
        reached_band(self.first_target, price, self.observation_step).saturating_add(1)
    }

    fn target(self, level: u32) -> f64 {
        self.first_target * (self.observation_step * f64::from(level - 1)).exp()
    }
}

// Keep the original schedule for trades saved before first-target compounding.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum StopLevels {
    Current { levels: SpikeLevels },
    Legacy {
        reference: f64,
        first_level: u32,
        first_step: f64,
        observation_step: f64,
        first_observation_band: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpikeTrailing {
    started_at: i64,
    #[serde(flatten)]
    schedule: StopLevels,
    pub level: u32,
    pub last_window_end: i64,
    pub pending_stop: Option<f64>,
}

impl SpikeTrailing {
    pub fn new(first: Move, observation: ObservationRule) -> Self {
        Self {
            started_at: first.sample.time,
            schedule: StopLevels::Current {
                levels: SpikeLevels::new(first.original_reference, first.threshold, observation),
            },
            level: 1,
            last_window_end: first.sample.time,
            pending_stop: None,
        }
    }

    pub fn from_first_alert(alert: &Value, observation_percent: f64) -> Option<Self> {
        if !(observation_percent > 0.0 && observation_percent <= MAX_PERCENT) { return None; }
        let sample = Sample { time: alert["time"].as_i64()?, price: alert["price"].as_f64()? };
        let reference = alert["originalReference"].as_f64()?;
        let threshold = alert["threshold"].as_f64()?;
        if reference <= 0.0 || !(MIN_PERCENT..=MAX_PERCENT).contains(&threshold) { return None; }
        // Only older IOC trades without persisted trailing state use this fallback.
        let first_step = (threshold / 100.0).ln_1p();
        let first_level = reached_band(reference, sample.price, first_step);
        if first_level == 0 || alert["level"].as_u64()? != u64::from(first_level) { return None; }
        let observation_step = (observation_percent / 100.0).ln_1p();
        Some(Self {
            started_at: sample.time,
            schedule: StopLevels::Legacy {
                reference, first_level, first_step, observation_step,
                first_observation_band: reached_band(reference, sample.price, observation_step),
            },
            level: 1,
            last_window_end: sample.time,
            pending_stop: None,
        })
    }

    pub fn trigger(self) -> Option<f64> {
        if self.level == 0 { return None; }
        let trigger = match self.schedule {
            StopLevels::Current { levels } => levels.target(self.level),
            StopLevels::Legacy { reference, first_level, first_step, observation_step, first_observation_band } => {
                let exponent = if self.level <= first_level {
                    first_step * f64::from(self.level)
                } else {
                    let band = first_observation_band.checked_add(self.level - first_level)?;
                    observation_step * f64::from(band)
                };
                reference * exponent.exp()
            }
        };
        (trigger.is_finite() && trigger > 0.0).then_some(trigger)
    }

    pub fn due_window(self, now: i64) -> Option<i64> {
        // Allow recent aggregates to be published before requesting the completed window.
        let elapsed = now - self.started_at - 1_000;
        let end = self.started_at + elapsed / STOP_WINDOW_MS * STOP_WINDOW_MS;
        (end > self.last_window_end && self.pending_stop.is_none() && self.trigger().is_some()).then_some(end)
    }
}

#[derive(Debug)]
struct Series {
    latest: Move,
    levels: SpikeLevels,
    last_alert_time: i64,
}

impl Series {
    fn new(first: Move, rule: ObservationRule) -> Self {
        Self {
            latest: first,
            levels: SpikeLevels::new(first.original_reference, first.threshold, rule),
            last_alert_time: first.sample.time,
        }
    }

    fn upgrade(&mut self, sample: Sample, rule: ObservationRule) -> Option<Move> {
        let level = self.levels.reached(sample.price);
        if level <= self.latest.level { return None; }
        let threshold = rule.up_percent;
        let previous = self.levels.target(level - 1);
        let target = self.levels.target(level);
        let change = (sample.price - previous) / previous * 100.0;
        if !change.is_finite() || !target.is_finite() || target <= 0.0 { return None; }
        self.last_alert_time = sample.time;
        self.latest = Move {
            level,
            previous,
            target,
            threshold,
            sample,
            change,
            observation_minutes: Some(rule.minutes),
            ..self.latest
        };
        Some(self.latest)
    }
}

fn reached_band(reference: f64, price: f64, log_step: f64) -> u32 {
    if !log_step.is_finite() || log_step == 0.0 {
        return 0;
    }
    let bands = (price / reference).ln() / log_step;
    // Absorb rounding at an exact threshold before converting it to a band.
    let tolerance = (f64::EPSILON * 8.0 * (bands.abs() + 1.0 / log_step.abs())).min(0.000_001);
    (bands + tolerance).floor() as u32
}

#[derive(Default)]
pub struct PriceWindow {
    samples: VecDeque<Sample>,
    latest: Option<Sample>,
    series: Option<Series>,
}

impl PriceWindow {
    pub fn restore(event: &Value, confirmed_at: i64, rule: ObservationRule) -> Option<Self> {
        let first_trigger_time = event["roundId"].as_str()?.rsplit(':').next()?.parse().ok()?;
        let original_reference = event["originalReference"].as_f64()?;
        let sample = Sample { time: event["time"].as_i64()?, price: event["price"].as_f64()? };
        if original_reference <= 0.0 || sample.price <= 0.0 { return None; }
        let latest = Move {
            first_trigger_time, original_reference, sample,
            level: event["level"].as_u64()?.try_into().ok()?,
            previous: event["previous"].as_f64()?, target: sample.price,
            threshold: event["threshold"].as_f64()?, change: event["change"].as_f64()?,
            observation_minutes: event["observationMinutes"].as_u64().map(|value| value as u32),
        };
        if latest.level == 0 { return None; }
        let mut series = Series::new(latest, rule);
        // Upgrade events carry the observation step, not the initial rise.
        if latest.observation_minutes.is_some() && latest.level >= 2 {
            let step = (latest.threshold / 100.0).ln_1p();
            series.levels.first_target = latest.previous / (step * f64::from(latest.level - 2)).exp();
        }
        if !series.levels.first_target.is_finite() || series.levels.first_target <= 0.0 { return None; }
        series.latest.target = series.levels.target(latest.level);
        series.last_alert_time = confirmed_at;
        Some(Self { latest: Some(sample), series: Some(series), ..Self::default() })
    }

    #[cfg(test)]
    pub fn observe(&mut self, sample: Sample, rule: Rule) -> Option<Move> {
        self.observe_position(sample, rule, false)
    }

    pub fn observe_position(&mut self, sample: Sample, rule: Rule, held: bool) -> Option<Move> {
        if !sample.price.is_finite()
            || sample.price <= 0.0
            || sample.time <= self.latest().map_or(0, |last| last.time)
        {
            return None;
        }
        self.latest = Some(sample);
        if let Some(series) = &mut self.series {
            let elapsed = sample.time - series.last_alert_time;
            if held || elapsed < i64::from(rule.observation.minutes) * 60_000 {
                return series.upgrade(sample, rule.observation);
            }
            self.series = None;
            self.samples.push_back(sample);
            return None;
        }

        if held {
            // No recoverable reference for this position. Never generate a fresh entry.
            self.samples.clear();
            return None;
        }
        let cutoff = sample.time - i64::from(rule.seconds) * 1_000;
        while self
            .samples
            .front()
            .is_some_and(|earliest| earliest.time < cutoff)
        {
            self.samples.pop_front();
        }
        let reference = self.samples.iter().fold(sample.price, |lowest, prior| lowest.min(prior.price));
        let Some(first) = first_move(reference, sample, rule.up, rule.observation) else {
            self.samples.push_back(sample);
            return None;
        };
        self.samples.clear();
        Some(first)
    }

    pub fn finish_first(&mut self, first: Move, rule: ObservationRule, confirmed_at: Option<i64>) {
        if let Some(confirmed_at) = confirmed_at {
            let mut series = Series::new(first, rule);
            series.last_alert_time = confirmed_at;
            self.series = Some(series);
        } else {
            self.samples.extend(self.latest);
        }
    }

    pub fn has_confirmed_series(&self) -> bool {
        self.series.is_some()
    }

    pub fn latest(&self) -> Option<Sample> {
        self.latest
    }
}

fn first_move(original_reference: f64, sample: Sample, threshold: f64, observation: ObservationRule) -> Option<Move> {
    let levels = SpikeLevels::new(original_reference, threshold, observation);
    let first = levels.first_target;
    if !first.is_finite() || first <= original_reference || first - sample.price > f64::EPSILON * first * 4.0 {
        return None;
    }
    let level = levels.reached(sample.price);
    let target = levels.target(level);
    let change = (sample.price - original_reference) / original_reference * 100.0;
    (target.is_finite() && change.is_finite()).then_some(Move {
        level,
        previous: original_reference,
        original_reference,
        first_trigger_time: sample.time,
        target,
        threshold,
        sample,
        change,
        observation_minutes: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn investment_settings_validate_the_minimum_first_order_amount() {
        let mut rule = Rule::default();
        rule.continuation.initial_notional = 4.99;
        assert!(!rule.is_valid());
        rule.continuation.initial_notional = 5.0;
        assert!(rule.is_valid());
        rule.continuation.max_round_notional = 4.99;
        assert!(!rule.is_valid());
        let legacy = Rule::from_settings(json!({"enabled":true,"notify":false,"up":5,"seconds":30,
            "continuation":{"initialNotional":10}})).unwrap();
        assert_eq!(legacy.continuation.max_round_notional, 10.0);
        assert!(legacy.is_valid());
    }

    #[test]
    fn rule_validates_percentage_limits_inclusively() {
        let rule = Rule {
            up: 100.0,
            ..Rule::default()
        };
        assert!(rule.is_valid());
        for invalid in [
            Rule { up: 100.01, ..rule },
            Rule { up: -5.0, ..rule },
            Rule { observation: ObservationRule { minutes: 0, ..rule.observation }, ..rule },
            Rule { observation: ObservationRule { up_percent: 0.0, ..rule.observation }, ..rule },
            Rule { observation: ObservationRule { up_percent: 101.0, ..rule.observation }, ..rule },
        ] {
            assert!(!invalid.is_valid());
        }
    }

    fn sample(time: i64, price: f64) -> Sample {
        Sample { time, price }
    }

    #[test]
    fn stop_windows_start_at_first_alert_and_reuse_the_existing_alert_thresholds() {
        let observation = ObservationRule { up_percent: 5.0, minutes: 15 };
        let first = first_move(100.0, sample(1_000, 105.0), 5.0, observation).unwrap();
        let mut trailing = SpikeTrailing::new(first, observation);
        assert_eq!(trailing.trigger(), Some(105.0));
        assert_eq!(trailing.due_window(31_999), None);
        assert_eq!(trailing.due_window(32_000), Some(31_000));
        trailing.last_window_end = 31_000;
        trailing.pending_stop = Some(105.0);
        assert_eq!(trailing.due_window(62_000), None);
        trailing.pending_stop = None;
        trailing.level = 2;
        assert_eq!(trailing.due_window(62_000), Some(61_000));
        let upgrade = Series::new(first, observation).upgrade(sample(34_000, 111.0), observation).unwrap();
        assert_eq!(upgrade.level, 2);
        assert_eq!(trailing.trigger(), Some(upgrade.target));
    }

    #[test]
    fn first_jump_and_upgrades_share_the_stop_schedule_without_skipping_stop_windows() {
        let rule = Rule::default();
        let first = first_move(100.0, sample(1_000, 116.0), rule.up, rule.observation).unwrap();
        assert_eq!((first.level, first.previous, first.change, first.threshold), (4, 100.0, 16.0, 5.0));
        let staged = first_move(100.0, sample(1_000, 106.0), rule.up, rule.observation).unwrap();
        let mut series = Series::new(staged, rule.observation);
        let mut trailing = SpikeTrailing::new(first, rule.observation);
        assert_eq!(trailing.trigger(), Some(105.0));
        assert!(series.upgrade(sample(2_000, 107.0), rule.observation).is_none());
        let fourth = series.upgrade(sample(3_000, 116.0), rule.observation).unwrap();
        assert_eq!((fourth.level, fourth.target), (4, first.target));
        assert!((fourth.previous - 111.3945).abs() < 1e-10);
        assert!(series.upgrade(sample(4_000, 108.0), rule.observation).is_none());
        assert!(series.upgrade(sample(5_000, 118.1784), rule.observation).is_none());
        let fifth = series.upgrade(sample(6_000, 118.17842505), rule.observation).unwrap();
        assert_eq!((fifth.level, fifth.previous), (5, fourth.target));
        for (level, expected) in [(2, 108.15), (3, 111.3945), (4, fourth.target), (5, fifth.target)] {
            trailing.level = level;
            let saved = serde_json::to_string(&trailing).unwrap();
            let restored: SpikeTrailing = serde_json::from_str(&saved).unwrap();
            assert!((restored.trigger().unwrap() - expected).abs() < 1e-10);
        }
    }

    #[test]
    fn old_stop_progress_and_pending_replacements_survive_reload() {
        let saved = json!({
            "startedAt":1000, "reference":100.0, "firstLevel":1, "firstStep":0.05_f64.ln_1p(),
            "observationStep":0.03_f64.ln_1p(), "firstObservationBand":1, "level":2,
            "lastWindowEnd":31000, "pendingStop":106.09
        });
        let trailing: SpikeTrailing = serde_json::from_value(saved.clone()).unwrap();
        assert!((trailing.trigger().unwrap() - 106.09).abs() < 1e-10);
        assert_eq!(trailing.due_window(62_000), None);
        assert_eq!(serde_json::to_value(trailing).unwrap(), saved);
        let alert = json!({"time":1000,"price":105,"originalReference":100,"threshold":5,"level":1});
        let mut recovered = SpikeTrailing::from_first_alert(&alert, 3.0).unwrap();
        recovered.level = 2;
        assert_eq!(recovered.trigger(), trailing.trigger());
    }

    #[test]
    fn original_reference_is_shared_across_skipped_bands() {
        let mut window = PriceWindow::default();
        let rule = Rule::default();
        assert!(window.observe(sample(1000, 120.0), rule).is_none());
        assert!(window.observe(sample(1500, 100.0), rule).is_none());
        assert!(window.observe(sample(2000, 100.0), rule).is_none());
        let Some(first) = window.observe(sample(3000, 106.0), rule) else {
            panic!("expected first alert");
        };
        assert_eq!(first.original_reference, 100.0);
        window.finish_first(first, rule.observation, Some(4000));
        let Some(next) = window.observe(sample(5000, 115.0), rule) else {
            panic!("expected upgrade");
        };
        assert_eq!(next.original_reference, 100.0);
        assert!(next.level > first.level + 1);
    }

    #[test]
    fn confirmed_round_can_detect_successive_upgrades_without_waiting_for_evaluation() {
        let mut window = PriceWindow::default();
        let rule = Rule::default();
        window.observe(sample(1_000, 100.0), rule);
        let Some(first) = window.observe(sample(2_000, 106.0), rule) else {
            panic!("expected a first alert");
        };
        window.finish_first(first, rule.observation, Some(3_000));
        let Some(upgrade) = window.observe(sample(3_200, 108.15), rule) else {
            panic!("expected an upgrade while first evidence is still being collected");
        };
        assert_eq!(upgrade.level, 2);
        let Some(next) = window.observe(sample(3_400, 111.3945), rule) else {
            panic!("expected a new upgrade while level two is being evaluated");
        };
        assert_eq!(next.level, 3);
    }

    #[test]
    fn compounded_bands_survive_retracements_and_open_positions() {
        let rule = Rule {
            up: 3.0,
            observation: ObservationRule { minutes: 8, up_percent: 4.0 },
            ..Rule::default()
        };
        let mut window = PriceWindow::default();
        window.observe(sample(1_000, 100.0), rule);
        let Some(first) = window.observe(sample(2_000, 103.0), rule) else {
            panic!("expected initial check");
        };
        assert_eq!(first.level, 1);
        window.finish_first(first, rule.observation, Some(first.sample.time));
        assert!(window.observe(sample(3_000, 103.9), rule).is_none());
        for (time, price, level) in [(4_000, 107.12, 2), (96_000, 111.4048, 3)] {
            let Some(upgrade) = window.observe(sample(time, price), rule) else {
                panic!("expected upgrade in the same series");
            };
            assert_eq!((upgrade.level, upgrade.threshold), (level, 4.0));
            assert_eq!(upgrade.original_reference, 100.0);
            assert_eq!(upgrade.first_trigger_time, first.sample.time);
        }
        assert!(window.observe(sample(97_000, 101.0), rule).is_none());
        assert!(window.observe(sample(98_000, 111.4048), rule).is_none());
        assert!(window.observe(sample(99_000, 100.0), rule).is_none());
        assert!(window.series.is_some());
        assert!(window.observe(sample(100_000, 90.0), rule).is_none());
        assert!(window.observe(sample(101_000, 98.0), rule).is_none());
        assert!(window.observe_position(sample(600_000, 100.0), rule, true).is_none());
        let saved = json!({"roundId":"TEST:1:2000","time":96000,"price":112.0,"level":3,
            "originalReference":100.0,"previous":107.12,"threshold":4.0,"change":4.56,"observationMinutes":8});
        let mut window = PriceWindow::restore(&saved, 96_000, rule.observation).unwrap();
        assert!(window.observe_position(sample(600_000, 115.86), rule, true).is_none());
        let upgrade = window.observe_position(sample(601_000, 115.860992), rule, true).unwrap();
        assert_eq!((upgrade.level, upgrade.first_trigger_time), (4, 2_000));
        assert!(window.observe(sample(602_000, 90.0), rule).is_none());
        assert!(window.observe(sample(1_081_000, 90.0), rule).is_none());
        let Some(next) = window.observe(sample(1_082_000, 92.7), rule) else {
            panic!("expected a new upward alert from the recent low");
        };
        assert_eq!((next.level, next.threshold, next.original_reference), (1, 3.0, 90.0));
    }

    #[test]
    fn failed_persistence_allows_a_fresh_short_window_trigger() {
        let mut window = PriceWindow::default();
        let rule = Rule::default();
        window.observe(sample(1_000, 100.0), rule);
        let first = window.observe(sample(2_000, 105.0), rule).unwrap();
        window.finish_first(first, rule.observation, None);
        assert!(!window.has_confirmed_series());
        let next = window.observe(sample(3_000, 111.0), rule).unwrap();
        assert_eq!((next.level, next.original_reference), (1, 105.0));
    }

    #[test]
    fn reconnect_retains_only_confirmed_series() {
        let mut window = PriceWindow::default();
        let rule = Rule::default();
        window.observe(sample(1_000, 100.0), rule);
        assert!(!window.has_confirmed_series());
        let first = window.observe(sample(2_000, 105.0), rule).unwrap();
        assert!(!window.has_confirmed_series());
        window.finish_first(first, rule.observation, Some(3_000));
        assert!(window.has_confirmed_series());
    }

    #[test]
    fn each_upgrade_resets_the_configured_deadline() {
        let mut window = PriceWindow::default();
        let rule = Rule {
            observation: ObservationRule { minutes: 2, up_percent: 5.0 },
            ..Rule::default()
        };
        let tick = |window: &mut PriceWindow, time, price| window.observe(sample(time, price), rule);
        tick(&mut window, 1_000, 100.0);
        let first = tick(&mut window, 2_000, 105.0).unwrap();
        window.finish_first(first, rule.observation, Some(5_000));
        assert!(matches!(tick(&mut window, 124_999, 111.0), Some(Move { level: 2, .. })));
        assert!(tick(&mut window, 125_000, 112.0).is_none());
        assert!(matches!(tick(&mut window, 200_000, 115.7625), Some(Move { level: 3, .. })));
        assert!(tick(&mut window, 319_998, 101.0).is_none());
        assert!(tick(&mut window, 319_999, 115.7625).is_none());
        assert!(window.series.is_some());
        assert!(tick(&mut window, 320_000, 121.56).is_none());
        assert!(window.series.is_none());
        let Some(new) = tick(&mut window, 321_000, 128.0) else {
            panic!("expected a new series after the observation deadline");
        };
        assert_eq!((new.level, new.original_reference), (1, 121.56));
    }

}
