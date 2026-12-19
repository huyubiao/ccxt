use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch, Semaphore};

use crate::binance::{number, Binance, Contract, Endpoint, UpstreamError};
use crate::candles::{CandleStore, HISTORY_HOURS, HOUR_MS};
use crate::now_ms;
use crate::spike_log::SpikeTrace;
use crate::store::{EntryStage, Result, Store};
use crate::strategy::{
    spike_deadline, Move, Rule, SpikeTrailing, DRAWDOWN_PAUSE_REASON, MARKET_SPIKE_ID, MARKET_SPIKE_NAME,
    SPIKE_DEADLINE_MS,
};
use crate::trading::{
    FirstEntryValidity, OrderIntent, ScoredIncreaseTrigger, Side, SpikeExitPlan, SpikeRound, Trader,
    FIRST_ENTRY_EXPIRED, FIRST_ENTRY_INVALIDATED,
};

const MAX_UPGRADE_SCORE_AGE_MS: i64 = 45_000;
pub(crate) const MARKET_STATE_TIMEOUT_MS: i64 = 5_000;
const MARKET_STATE_MAX_POINTS: u8 = 100;
const SIDEWAYS_DEDUCTION_STEP: f64 = 0.05;
pub(crate) const MIN_INCREASE_SCORE: u8 = 60;

fn scored_increase_target(initial: f64, score: u8) -> Option<f64> {
    (score >= MIN_INCREASE_SCORE).then(|| initial * (1.0 + 0.04 * f64::from(score - MIN_INCREASE_SCORE)))
}

type Metric<T> = std::result::Result<T, MetricIssue>;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct MetricIssue {
    reason: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    details: Value,
}

impl MetricIssue {
    fn new(reason: &str, details: Value) -> Self {
        Self { reason: reason.to_owned(), details }
    }

    fn upstream(error: UpstreamError, details: Value) -> Self {
        Self::new(error.reason(), details)
    }

    fn timeout(phase: &str) -> Self {
        Self::new("timed-out", json!({"phase":phase}))
    }
}

fn metric_snapshot<T: Serialize>(metric: &Metric<T>) -> Value {
    match metric {
        Ok(data) => json!({"status":"ready","data":data}),
        Err(issue) => json!({"status":"unavailable","issue":issue}),
    }
}

async fn capture_metric<T: Serialize>(
    trace: SpikeTrace<'_>, name: &'static str, deadline: tokio::time::Instant,
    job: impl std::future::Future<Output = Metric<T>>,
) -> Metric<T> {
    let stage = trace.stage(name);
    let metric = tokio::time::timeout_at(deadline, job).await
        .unwrap_or_else(|_| Err(MetricIssue::timeout(name)));
    let status = metric.as_ref().err().map_or("completed", |issue| issue.reason.as_str());
    stage.finish_snapshot(status, metric_snapshot(&metric));
    metric
}

pub struct Evaluation {
    pub id: String,
    pub round_id: String,
    pub contract: Contract,
    pub trigger_time: i64,
    pub first_trigger_time: i64,
    pub rule: Rule,
    pub owner: String,
    pub version: i64,
    pub level: u32,
    pub(crate) source: MarketStateSource,
}

pub(crate) type FirstMarketState = watch::Receiver<Option<Metric<MarketState>>>;

pub(crate) enum MarketStateSource {
    First { baseline_percent: f64, publish: watch::Sender<Option<Metric<MarketState>>> },
    Upgrade(Option<FirstMarketState>),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Score {
    price_points: u8,
    price_max_points: u8,
    total: u8,
    range_percent: Option<f64>,
    market_state: Option<MarketState>,
}


fn kline_window(start: i64, end: i64) -> Value {
    json!({"endpoint":"klines","interval":"1h","start":start,"endExclusive":end,"expectedRows":(end-start)/HOUR_MS})
}

fn check_kline_count(rows: &[Value], start: i64, end: i64) -> Metric<()> {
    if rows.len() as i64 == (end - start) / HOUR_MS { return Ok(()); }
    let mut details = kline_window(start, end);
    details["receivedRows"] = json!(rows.len());
    Err(MetricIssue::new("incomplete-klines", details))
}

impl Score {
    fn calculate(market_state: Option<MarketState>) -> Self {
        let price_points = market_state.as_ref().map_or(0, |state| state.points);
        let price_max_points = market_state.as_ref().map_or(MARKET_STATE_MAX_POINTS, |state| state.max_points());
        let range_percent = market_state.as_ref().map(|state| state.range_percent);
        Self {
            price_points,
            price_max_points,
            total: price_points,
            range_percent,
            market_state,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum MarketStateKind {
    Sideways,
    Uptrend,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MarketState {
    start: i64,
    end: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    candle_count: Option<u32>,
    baseline_percent: f64,
    range_percent: f64,
    points: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    prices: Option<MarketStatePrices>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    legacy: Option<LegacyMarketState>,
}

impl MarketState {
    fn max_points(&self) -> u8 {
        if self.legacy.is_some() { 35 } else { MARKET_STATE_MAX_POINTS }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyMarketState {
    trend_percent: f64,
    peak_percent: f64,
    sideways_points: u8,
    trend_points: u8,
    kind: MarketStateKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MarketStatePrices {
    high: f64,
    low: f64,
}

fn saved_market_state(first: &Value) -> Result<Option<Metric<MarketState>>> {
    let Some(saved) = first.get("marketState") else { return Ok(None); };
    if saved.is_null() {
        let issue: Option<MetricIssue> = serde_json::from_value(first["marketStateIssue"].clone())?;
        return Ok(Some(Err(issue.unwrap_or_else(||
            MetricIssue::new("previously-unavailable-market-state", Value::Null)))));
    }
    Ok(Some(Ok(serde_json::from_value(saved.clone())?)))
}

pub struct Evaluator {
    pub store: Arc<Store>,
    pub binance: Arc<Binance>,
    pub trader: Arc<Trader>,
    pub candles: Option<Arc<CandleStore>>,
    pub stop: watch::Receiver<bool>,
    pub slots: Semaphore,
}

impl Evaluator {
    pub(crate) async fn open_first(
        &self, id: &str, owner: &str, version: i64, rule: Rule, contract: &Contract, movement: Move, round_id: &str,
        active_round: watch::Receiver<()>,
    ) -> Result<()> {
        let time = movement.sample.time;
        let first_entry = FirstEntryValidity::new(time, active_round);
        let limit = movement.sample.price * 1.01;
        let budget = rule.continuation.initial_notional;
        let mut result = json!({"plannedNotional":budget,"limitPrice":limit});
        let paused_until = AtomicI64::new(0);
        let guard = |stage| {
            first_entry.remaining_ms()?;
            if *self.stop.borrow() || !self.store.allow_spike_order(id, owner, version, rule, now_ms(), stage)
                .map_err(|error| error.to_string())?
            {
                first_entry.remaining_ms()?;
                return Err("告警已中断或策略设置已变更。".into());
            }
            if let Some(until) = self.store.spike_opening_paused_until(&contract.id, now_ms()).map_err(|error| error.to_string())? {
                paused_until.store(until, Ordering::Relaxed);
                return Err(DRAWDOWN_PAUSE_REASON.into());
            }
            Ok(())
        };
        let submit = async {
            guard(EntryStage::Pending)?;
            let prepared = tokio::time::timeout_at(spike_deadline(time),
                self.trader.prepare_spike_entry(contract, Side::Long, time)).await
                .map_err(|_| FIRST_ENTRY_EXPIRED)??;
            let Some(prepared) = prepared else { return Ok(None); };
            let step = rule.observation.up_percent;
            let intent = OrderIntent {
                strategy_id: MARKET_SPIKE_ID.into(), strategy_name: MARKET_SPIKE_NAME.into(),
                symbol: contract.id.clone(), side: Side::Long, leverage: 1,
                entry_budget: Some(budget),
                spike_exit: Some(SpikeExitPlan { level: movement.level, trigger_time: time,
                    stop: movement.original_reference, target: limit * (1.0 + step / 100.0) }),
                ioc_limit: Some(limit),
                stop_loss_percent: (1.0 - movement.original_reference / limit) * 100.0,
                take_profit_percent: step, limit_exit_percent: step,
                max_hold_seconds: None,
                note: "首报告警 IOC 限价开仓".into(),
            };
            let round = SpikeRound {
                max_notional: rule.continuation.max_round_notional,
                trailing: SpikeTrailing::new(movement, rule.observation),
                trend_drawdown_percent: rule.up,
                first_entry: first_entry.clone(),
            };
            self.trader.submit_prepared_spike(intent, prepared, round_id, round, guard).await.map(Some)
        };
        let status = match submit.await {
            Ok(Some(trade)) => {
                result["tradeId"] = trade["id"].clone();
                result["error"] = trade["error"].clone();
                if let Some(limit) = trade["orders"][0]["limitPrice"].as_f64() {
                    result["limitPrice"] = json!(limit);
                }
                match trade["status"].as_str() {
                    Some("opening") => "unknown",
                    Some("failed") => "unfilled",
                    _ => "ordered",
                }
            }
            Ok(None) => "no-account",
            Err(error) if error == DRAWDOWN_PAUSE_REASON || error.strip_prefix("开仓失败：") == Some(DRAWDOWN_PAUSE_REASON) => {
                result["pausedUntil"] = json!(paused_until.load(Ordering::Relaxed));
                result["error"] = json!(DRAWDOWN_PAUSE_REASON);
                "drawdown-paused"
            }
            Err(error) => {
                let status = match error.as_str() {
                    FIRST_ENTRY_EXPIRED => "timed-out",
                    FIRST_ENTRY_INVALIDATED => "interrupted",
                    _ => "failed",
                };
                result["error"] = json!(error);
                status
            }
        };
        result["status"] = json!(status);
        self.store.finish_spike_opening(id, &result)?;
        SpikeTrace::new(&contract.id, time).snapshot("ioc_entry", status, result);
        Ok(())
    }

    async fn score_first(
        &self, job: &Evaluation, baseline_percent: f64, publish: &watch::Sender<Option<Metric<MarketState>>>,
    ) -> Result<Metric<MarketState>> {
        let time = job.trigger_time;
        let trace = SpikeTrace::new(&job.contract.id, time);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(
            (time + MARKET_STATE_TIMEOUT_MS - now_ms()).max(0) as u64,
        );
        let fetch = async {
            let hours = job.rule.continuation.lookback_hours;
            if hours <= HISTORY_HOURS {
                let state = cached_market_state(self.candles.as_deref(), &job.contract, time, hours, baseline_percent).await;
                trace.event("minute_candle_cache", if state.is_ok() { "ready" } else { "unavailable" },
                    json!({"lookbackHours":hours}));
                return state;
            }
            let _slot = trace.measure_result("wait_market_state_slot", self.slots.acquire()).await
                .map_err(|_| MetricIssue::new("market-state-slot-closed", Value::Null))?;
            historical_market_state(&self.binance, &job.contract, time,
                hours, baseline_percent, trace).await
        };
        let state = capture_metric(trace, "first_market_state", deadline, fetch).await;
        self.store.save_round_market_state(&job.round_id, time,
            &json!(state.as_ref().ok()), &json!(state.as_ref().err()))?;
        publish.send_replace(Some(state.clone()));
        Ok(state)
    }    fn finish_evaluation(&self, job: &Evaluation, result: Value) -> Result<()> {
        let saved = self.store.finish_spike_evaluation(&job.id, &result);
        SpikeTrace::new(&job.contract.id, job.trigger_time).snapshot(
            "evaluation", result["status"].as_str().unwrap_or("unknown"), json!({
                "alertId":job.id,"roundId":job.round_id,"level":job.level,"score":result["score"]["total"],
                "targetScore":result["target"],"plannedNotional":result["plannedNotional"],
                "tradeId":result["tradeId"],"result":result,
                "storeError":saved.as_ref().err().map(ToString::to_string),
            }),
        );
        saved
    }

    fn finish_score_timeout(&self, job: &Evaluation, phase: &'static str, mut result: Value) -> Result<()> {
        SpikeTrace::new(&job.contract.id, job.trigger_time)
            .event("score_timeout", "timed-out", json!({"phase":phase,"alertId":job.id}));
        result["status"] = json!("score-timed-out");
        result["issue"] = json!(MetricIssue::timeout(phase));
        result["phase"] = json!(phase);
        self.finish_evaluation(job, result)
    }

    async fn saved_first_score(&self, job: &Evaluation, pending: Option<FirstMarketState>) -> Result<Metric<MarketState>> {
        if let Some(mut first) = pending {
            if let Ok(state) = first.wait_for(Option::is_some).await {
                return Ok(state.as_ref().unwrap().clone());
            }
        }        let first = self.store.round_alert(&job.round_id, None)?;
        let Some(first) = first.filter(|row| row["time"].as_i64() == Some(job.first_trigger_time)) else {
            return Ok(Err(MetricIssue::new("missing-first-alert", json!({"firstTriggerAtMs":job.first_trigger_time}))));
        };
        Ok(saved_market_state(&first)?
            .unwrap_or_else(|| Err(MetricIssue::new("first-market-state-unavailable", Value::Null))))
    }

    pub async fn evaluate(&self, job: Evaluation, opening: Option<oneshot::Receiver<()>>) -> Result<()> {
        let result = self.evaluate_alert(&job, opening).await;
        if let Err(error) = &result {
            let error = error.to_string();
            SpikeTrace::new(&job.contract.id, job.trigger_time).snapshot("evaluation", "failed", json!({
                "alertId":job.id,"roundId":job.round_id,"level":job.level,"error":error,
            }));
            self.store.fail_spike_evaluation(&job.id, &job.owner, &error)?;
        }
        result
    }

    async fn evaluate_alert(&self, job: &Evaluation, opening: Option<oneshot::Receiver<()>>) -> Result<()> {
        let trace = SpikeTrace::new(&job.contract.id, job.trigger_time);
        let first = matches!(job.source, MarketStateSource::First { .. });
        trace.event("evaluation", "started", json!({
            "alertId":job.id,"roundId":job.round_id,"level":job.level,
            "autoTrade":job.rule.continuation.auto_trade,"firstAlert":first,
        }));
        let deadline = job.trigger_time + if first { SPIKE_DEADLINE_MS } else { MAX_UPGRADE_SCORE_AGE_MS };
        let expired = || now_ms() >= deadline;
        let current = || !*self.stop.borrow() && !expired();
        let mut result = json!({"side":Side::Long});
        if first && expired() {
            return self.finish_score_timeout(job, "evaluation_start", result);
        }
        if !current() || self.store.rule()? != job.rule {
            result["status"] = json!("interrupted");
            result["phase"] = json!("before_evidence");
            return self.finish_evaluation(job, result);
        }
        let state = match &job.source {
            MarketStateSource::First { baseline_percent, publish } => {
                self.score_first(job, *baseline_percent, publish).await?
            }
            MarketStateSource::Upgrade(pending) => {
                trace.measure_timeout("upgrade_market_state", spike_deadline(job.trigger_time),
                    self.saved_first_score(job, pending.clone())).await
                    .unwrap_or_else(|_| Ok(Err(MetricIssue::timeout("upgrade_market_state"))))?
            }
        };
        result["metrics"] = json!({"marketState":metric_snapshot(&state)});
        if first && expired() {
            self.store.save_spike_metrics(&job.id, &job.owner, &result["metrics"], None)?;
            return self.finish_score_timeout(job, "after_evidence", result);
        }
        if !current() || self.store.rule()? != job.rule {
            result["status"] = json!("interrupted");
            return self.finish_evaluation(job, result);
        }
        let score = Score::calculate(state.ok());
        result["score"] = json!(score);
        self.store.save_spike_metrics(&job.id, &job.owner, &result["metrics"], Some(&result["score"]))?;
        trace.event("score", "completed", json!({"total":score.total,"pricePoints":score.price_points}));
        result["status"] = json!("evaluated");
        if first && job.rule.continuation.auto_trade {
            self.increase_after_score(job, opening, score.total, &mut result).await?;
        }
        self.finish_evaluation(job, result)
    }

    async fn increase_after_score(
        &self, job: &Evaluation, opening: Option<oneshot::Receiver<()>>, score: u8, result: &mut Value,
    ) -> Result<()> {
        result["target"] = json!(MIN_INCREASE_SCORE);
        let Some(target) = scored_increase_target(job.rule.continuation.initial_notional, score) else {
            result["status"] = json!("below-score");
            return Ok(());
        };
        result["addition"] = json!(true);
        result["status"] = json!("add-skipped");
        if self.store.spike_opening_paused_until(&job.contract.id, now_ms())?.is_some() {
            result["error"] = json!(DRAWDOWN_PAUSE_REASON);
            return Ok(());
        }
        let allowed = |stage| self.store.allow_spike_increase(&job.id, &job.owner, job.version, job.rule, now_ms(), stage);
        if !allowed(EntryStage::Pending)? {
            result["error"] = json!("本轮曾达到 5 级，或自动下单设置已变化。");
            return Ok(());
        }
        if let Some(opening) = opening {
            if !matches!(tokio::time::timeout_at(spike_deadline(job.trigger_time), opening).await, Ok(Ok(()))) {
                result["status"] = json!("timed-out");
                result["error"] = json!("首单未在补仓时限内确认。");
                return Ok(());
            }
        }
        let first = self.store.round_alert(&job.round_id, None)?.unwrap_or(Value::Null);
        let Some(id) = first["openingOrder"]["tradeId"].as_str() else {
            result["error"] = json!("没有已成交且可补仓的首单。");
            return Ok(());
        };
        let guard = |stage| {
            if *self.stop.borrow() || now_ms() >= job.trigger_time + SPIKE_DEADLINE_MS
                || !allowed(stage).map_err(|error| error.to_string())?
            {
                return Err("本轮补仓时限、告警级别或自动下单设置已变化。".into());
            }
            if self.store.spike_opening_paused_until(&job.contract.id, now_ms()).map_err(|error| error.to_string())?.is_some() {
                return Err(DRAWDOWN_PAUSE_REASON.into());
            }
            Ok(())
        };
        let trigger = ScoredIncreaseTrigger {
            alert_time: job.trigger_time, alert_level: job.level, score, minimum_score: MIN_INCREASE_SCORE,
        };
        match self.trader.submit_scored_increase(id, &job.round_id, trigger, target, guard).await {
            Ok(Some((budget, trade))) => {
                let order = trade["orders"].as_array().and_then(|orders| orders.iter().find(|order| order["kind"] == "add-entry"));
                result["plannedNotional"] = json!(budget);
                result["tradeId"] = json!(id);
                result["status"] = json!(match order.and_then(|order| order["status"].as_str()) {
                    Some("filled") => "ordered",
                    Some("canceled") => "add-unfilled",
                    _ => "unknown",
                });
                if let Some(error) = order.and_then(|order| order["error"].as_str()) {
                    result["error"] = json!(error);
                }
            }
            Ok(None) => result["error"] = json!("本轮预算已用完，或首单当前无法补仓。"),
            Err(error) => {
                if error != DRAWDOWN_PAUSE_REASON {
                    result["status"] = json!("failed");
                }
                result["error"] = json!(error);
            }
        }
        Ok(())
    }
}
fn market_state_bounds(contract: &Contract, trigger_time: i64, candle_count: u32) -> Metric<(i64, i64)> {
    let (start, end) = market_state_window(trigger_time, candle_count);
    let listing_hour = contract.onboard_at.div_euclid(HOUR_MS) * HOUR_MS;
    if start < listing_hour || start <= 0 {
        return Err(MetricIssue::new("insufficient-listing-history", json!({
            "start":start,"triggerAt":trigger_time,"candleCount":candle_count,"onboardAt":contract.onboard_at,
        })));
    }
    Ok((start, end))
}

async fn cached_market_state(
    candles: Option<&CandleStore>, contract: &Contract, trigger_time: i64, candle_count: u32, baseline_percent: f64,
) -> Metric<MarketState> {
    let (start, end) = market_state_bounds(contract, trigger_time, candle_count)?;
    let missing = || MetricIssue::new("incomplete-minute-candle-cache", kline_window(start, end));
    let (high, low) = candles.ok_or_else(missing)?.scoring_range(&contract.id, start, end, now_ms())
        .await.ok_or_else(missing)?;
    score_market_range(start, end, candle_count, baseline_percent, high, low)
}

async fn historical_market_state(
    binance: &Binance, contract: &Contract, trigger_time: i64, candle_count: u32, baseline_percent: f64,
    trace: SpikeTrace<'_>,
) -> Metric<MarketState> {
    let (start, end) = market_state_bounds(contract, trigger_time, candle_count)?;
    let mut cursor = start;
    let mut rows = Vec::new();
    while cursor < end {
        let until = end.min(cursor + 499 * HOUR_MS);
        let page: Vec<Value> = binance.get_traced(Endpoint::Klines, json!({
            "symbol":contract.id,"interval":"1h","limit":(until-cursor)/HOUR_MS,
            "startTime":cursor,"endTime":until-1,
        }), Some(trace)).await.map_err(|error| MetricIssue::upstream(error, kline_window(cursor, until)))?;
        check_kline_count(&page, cursor, until)?;
        rows.extend(page);
        cursor = until;
    }
    measure_market_state(&rows, trigger_time, candle_count, baseline_percent)
}

fn market_state_window(trigger_time: i64, candle_count: u32) -> (i64, i64) {
    let end = trigger_time.div_euclid(HOUR_MS) * HOUR_MS;
    (end - i64::from(candle_count) * HOUR_MS, end)
}

fn measure_market_state(rows: &[Value], trigger_time: i64, candle_count: u32, baseline_percent: f64) -> Metric<MarketState> {
    let (start, end) = market_state_window(trigger_time, candle_count);
    check_kline_count(rows, start, end)?;
    if rows.is_empty() {
        return Err(MetricIssue::new("insufficient-market-state-klines", kline_window(start, end)));
    }
    let mut high: f64 = 0.0;
    let mut low = f64::INFINITY;
    for (index, row) in rows.iter().enumerate() {
        let time = start + index as i64 * HOUR_MS;
        let invalid = |field: &str| MetricIssue::new("invalid-market-state-kline", json!({"openTime":time,"field":field}));
        if row[0].as_i64() != Some(time) || row[6].as_i64() != Some(time + HOUR_MS - 1) {
            return Err(invalid("openTime/closeTime"));
        }
        let candle_low = number(&row[3]).filter(|price| *price > 0.0).ok_or_else(|| invalid("low"))?;
        let candle_high = number(&row[2]).filter(|price| *price >= candle_low).ok_or_else(|| invalid("high"))?;
        high = high.max(candle_high);
        low = low.min(candle_low);
    }
    score_market_range(start, end, candle_count, baseline_percent, high, low)
}

fn score_market_range(
    start: i64, end: i64, candle_count: u32, baseline_percent: f64, high: f64, low: f64,
) -> Metric<MarketState> {
    if !baseline_percent.is_finite() || baseline_percent <= 0.0 {
        return Err(MetricIssue::new("invalid-market-state-baseline", json!({"baselinePercent":baseline_percent})));
    }
    let prices = MarketStatePrices { high, low };
    let range_percent = (high - low) / low * 100.0;
    if !range_percent.is_finite() {
        return Err(MetricIssue::new("invalid-market-state-percentages", json!(prices)));
    }
    let deductions = (range_percent / baseline_percent - 1.0).max(0.0) / SIDEWAYS_DEDUCTION_STEP;
    // Ignore floating-point noise at exact integer deduction boundaries.
    let points = MARKET_STATE_MAX_POINTS.saturating_sub((deductions - 1e-10).ceil() as u8);
    Ok(MarketState {
        start, end, candle_count: Some(candle_count), baseline_percent, range_percent, points,
        prices: Some(prices),
        legacy: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scored_increase_starts_at_sixty_and_adds_four_percent_per_point() {
        assert_eq!(scored_increase_target(10.0, 59), None);
        assert_eq!(scored_increase_target(10.0, 60), Some(10.0));
        assert_eq!(scored_increase_target(10.0, 75), Some(16.0));
        assert_eq!(scored_increase_target(10.0, 100), Some(26.0));
    }
    use std::sync::Arc;

    fn hourly_bar(time: i64, high: f64, low: f64) -> Value {
        json!([time, low, high, low, low, 0, time + HOUR_MS - 1])
    }

    fn example_market_state(range: f64, baseline: f64) -> Metric<MarketState> {
        let rows = [hourly_bar(HOUR_MS, 100.0 + range, 100.0)];
        measure_market_state(&rows, 2 * HOUR_MS + 42_000, 1, baseline)
    }

    #[test]
    fn sideways_score_rounds_deductions_up_and_clamps_to_zero() {
        for (range, points) in [
            (3.0, 100), (4.0, 100), (4.001, 99), (4.2, 99), (4.201, 98),
            (5.0, 95), (5.001, 94), (9.0, 75), (23.8, 1), (24.0, 0), (25.0, 0),
        ] {
            assert_eq!(example_market_state(range, 4.0).unwrap().points, points, "range {range}%");
        }
        assert_eq!(example_market_state(8.0, 8.0).unwrap().points, 100);
        assert_eq!(example_market_state(8.0, 2.0).unwrap().points, 40);
        assert!(example_market_state(4.0, 0.0).is_err());
    }

    #[test]
    fn market_state_uses_highs_and_lows_of_the_completed_hours() {
        let mut rows = [hourly_bar(HOUR_MS, 105.0, 102.0), hourly_bar(2 * HOUR_MS, 103.0, 100.0)];
        let trigger = 3 * HOUR_MS;
        let state = measure_market_state(&rows, trigger + 42_000, 2, 4.0).unwrap();
        assert_eq!((state.start, state.end, state.candle_count), (HOUR_MS, trigger, Some(2)));
        assert_eq!(state.range_percent, 5.0);
        assert_eq!(state.points, 95);
        let prices = state.prices.unwrap();
        assert_eq!((prices.high, prices.low), (105.0, 100.0));
        assert_eq!(measure_market_state(&rows, trigger, 2, 4.0).unwrap().points, 95);
        assert_eq!(measure_market_state(&rows[..1], trigger, 2, 4.0).unwrap_err().reason, "incomplete-klines");
        rows[1][0] = json!(trigger);
        assert!(measure_market_state(&rows, trigger, 2, 5.0).is_err());
        rows[1][0] = json!(2 * HOUR_MS);
        rows[0][3] = json!(0.0);
        assert!(measure_market_state(&rows, trigger, 2, 5.0).is_err());
    }

    #[tokio::test]
    async fn hourly_market_state_fetches_exactly_the_requested_candles_before_the_trigger_hour() {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;

        let trigger = 501 * HOUR_MS + 42_000;
        let app = Router::new().route("/klines", get(move |Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(query["symbol"], "BTCUSDT");
            assert_eq!(query["interval"], "1h");
            let start: i64 = query["startTime"].parse().unwrap();
            let end: i64 = query["endTime"].parse().unwrap();
            let limit: usize = query["limit"].parse().unwrap();
            assert!(matches!((start / HOUR_MS, limit), (1, 499) | (500, 1)));
            assert_eq!(end, if limit == 1 { 501 * HOUR_MS - 1 } else { 500 * HOUR_MS - 1 });
            Json((start..=end).step_by(HOUR_MS as usize).map(|time|
                hourly_bar(time, if limit == 1 { 105.0 } else { 101.0 }, 100.0)
            ).collect::<Vec<_>>())
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let binance = Binance::with_test_rest_endpoint(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let contract = Contract { id: "BTCUSDT".into(), base: "BTC".into(), quote: "USDT".into(),
            kind: "swap".into(), onboard_at: HOUR_MS };
        let trace = SpikeTrace::new(&contract.id, trigger);
        let state = historical_market_state(&binance, &contract, trigger, 500, 4.0, trace).await.unwrap();
        assert_eq!((state.start, state.end, state.candle_count), (HOUR_MS, 501 * HOUR_MS, Some(500)));
        assert_eq!(state.points, 95);
        server.abort();
    }

    #[test]
    fn total_is_the_market_state_score() {
        let score = Score::calculate(example_market_state(4.0, 4.0).ok());
        assert_eq!(score.total, 100);
        assert_eq!(score.price_points, 100);
        assert_eq!(score.price_max_points, 100);
        let score = Score::calculate(None);
        assert_eq!(score.total, 0);
        assert_eq!(json!(score)["marketState"], Value::Null);
    }

    #[tokio::test]
    async fn upgrades_reuse_the_first_score_and_skip_missing_first_metrics() {
        let store = Arc::new(Store::open_memory().unwrap());
        let binance = Arc::new(Binance::new());
        let (_stop, stopped) = watch::channel(false);
        let evaluator = Evaluator {
            store: store.clone(), binance: binance.clone(),
            trader: Arc::new(Trader::new(crate::trading::Settings::from_lookup(|_| None), store.clone(), binance)),
            stop: stopped, slots: Semaphore::new(0), candles: None,
        };
        let rule = Rule { enabled: true, up: 10.0, ..Rule::default() };
        store.save_rule(rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat("owner", "connected", now).unwrap());
        assert!(store.confirm("first", &json!({"symbol":"BTCUSDT","roundId":"round","time":now,
            "price":104.0,"threshold":4.0}), rule, "owner", 0, now).unwrap());
        let mut job = Evaluation {
            id: "upgrade".into(), round_id: "round".into(),
            contract: Contract { id: "BTCUSDT".into(), base: "BTC".into(), quote: "USDT".into(),
                kind: "swap".into(), onboard_at: 0 },
            trigger_time: now + 1_000, first_trigger_time: now,
            rule, owner: "owner".into(), version: 0, level: 2, source: MarketStateSource::Upgrade(None),
        };
        let read_state = || evaluator.saved_first_score(&job, None);
        let issue = read_state().await.unwrap().unwrap_err();
        assert_eq!(issue.reason, "first-market-state-unavailable");
        assert!(store.round_alert("round", None).unwrap().unwrap().get("marketState").is_none());

        let state = example_market_state(5.0, 4.0).unwrap();
        store.save_round_market_state("round", now, &json!(state), &Value::Null).unwrap();
        let saved = read_state().await.unwrap().unwrap();
        assert_eq!((saved.points, saved.max_points(), saved.baseline_percent), (95, 100, 4.0));
        assert_eq!(json!(saved), json!(state));

        assert!(store.confirm(&job.id, &json!({"symbol":"BTCUSDT","roundId":"round","time":job.trigger_time,
            "continuation":{"status":"pending"}}), rule, "owner", 0, now).unwrap());
        let (publish, pending) = watch::channel(None);
        job.source = MarketStateSource::Upgrade(Some(pending));
        let publish_first = async {
            tokio::task::yield_now().await;
            publish.send_replace(Some(Ok(state)));
        };
        let (result, ()) = tokio::join!(evaluator.evaluate(job, None), publish_first);
        result.unwrap();
        let upgrade = store.round_alert("round", Some(now + 2_000)).unwrap().unwrap();
        assert_eq!(upgrade["continuation"]["status"], "evaluated");
        assert_eq!(upgrade["continuation"]["score"]["total"], 95);
    }

    #[test]
    fn saved_legacy_market_state_retains_its_original_breakdown() {
        let original = json!({
            "start":1,"end":1000,"baselinePercent":5,"rangePercent":6.5,"trendPercent":1.25,
            "peakPercent":1.25,"sidewaysPoints":20,"trendPoints":35,"points":35,"kind":"uptrend",
        });
        let state = saved_market_state(&json!({"marketState":original})).unwrap().unwrap().unwrap();
        assert_eq!(state.max_points(), 35);
        let score = json!(Score::calculate(Some(state)));
        assert_eq!(score["priceMaxPoints"], 35);
        assert_eq!(score["marketState"]["kind"], "uptrend");
        assert_eq!(score["marketState"]["trendPoints"], 35);
    }

    #[tokio::test]
    async fn confirmed_first_alert_scores_cached_hours_and_records_incomplete_data() {
        use crate::candles::{Candle, CandleSource, Interval};
        let now = now_ms();
        let last_hour = now.div_euclid(HOUR_MS) * HOUR_MS - HOUR_MS;
        let binance = Arc::new(Binance::with_test_rest_endpoint("http://127.0.0.1:1"));
        let candles = Arc::new(CandleStore::open(std::path::Path::new(":memory:")).unwrap());
        candles.save(&[(Interval::Hour, "BTCUSDT".into(), Candle {
            open_time: last_hour, open: 102.0, high: 104.0, low: 100.0, close: 101.0,
        })], now, CandleSource::Rest).unwrap();
        let store = Arc::new(Store::open_memory().unwrap());
        let (_stop, stopped) = watch::channel(false);
        let evaluator = Evaluator {
            store: store.clone(),
            binance: binance.clone(),
            trader: Arc::new(Trader::new(crate::trading::Settings::from_lookup(|_| None), store.clone(), binance)),
            stop: stopped,
            slots: Semaphore::new(1),
            candles: Some(candles),
        };
        let mut rule = Rule { enabled: true, ..Rule::default() };
        rule.continuation.lookback_hours = 1;
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", now).unwrap());
        for (id, symbol, onboard_at, total, reason) in [
            ("complete", "BTCUSDT", 0, 100, None),
            ("missing-history", "BTCUSDT", now, 0, Some("insufficient-listing-history")),
            ("incomplete-cache", "ETHUSDT", 0, 0, Some("incomplete-minute-candle-cache")),
        ] {
            assert!(store.confirm(id, &json!({"symbol":"BTCUSDT","roundId":id,"time":now,
                "continuation":{"status":"pending"}}), rule, "owner", 0, now).unwrap());
            let (publish, state) = watch::channel(None);
            evaluator.evaluate(Evaluation {
                id: id.into(), round_id: id.into(),
                contract: Contract { id: symbol.into(), base: symbol.trim_end_matches("USDT").into(), quote: "USDT".into(),
                    kind: "swap".into(), onboard_at },
                trigger_time: now, first_trigger_time: now, rule, owner: "owner".into(), version: 0, level: 1,
                source: MarketStateSource::First { baseline_percent: 4.0, publish },
            }, None).await.unwrap();
            assert!(state.borrow().is_some());
            let saved = store.round_alert(id, None).unwrap().unwrap();
            let result = &saved["continuation"];
            assert_eq!(result["status"], "evaluated");
            assert_eq!(result["score"]["total"], total);
            assert_eq!(result["score"]["priceMaxPoints"], 100);
            assert_eq!(result["metrics"].as_object().unwrap().len(), 1);
            match reason {
                None => assert_eq!(saved["marketState"]["points"], 100),
                Some(reason) => assert_eq!(saved["marketStateIssue"]["reason"], reason),
            }
        }
    }
}
