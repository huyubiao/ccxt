use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, watch, Semaphore};

use crate::binance::{number, Binance, Contract, Endpoint, TradeWindow};
use crate::monitor::LatestQuotes;
use crate::now_ms;
use crate::recent_trades::RecentTrades;
use crate::store::{Result, Store};
use crate::strategy::{spike_deadline, Move, Rule, Sample, Volume, MARKET_SPIKE_ID, MARKET_SPIKE_NAME, MIN_FIRST_ORDER_SCORE, SPIKE_DEADLINE_MS};
use crate::trading::{EntryBudget, OrderIntent, PreparedEntry, PreparedIncrease, RoundIncrease, RoundOrder, Side, SpikeExitPlan, Trader, ENTRY_DEADLINE_ERROR};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const MAX_UPGRADE_SCORE_AGE_MS: i64 = 45_000;
const MAX_ENTRY_QUOTE_AGE_MS: i64 = 5_000;
const ENTRY_DEPTH_DELAY_MS: i64 = 3_500;
const FLOW_MAX_POINTS: u8 = 30;
const BREAKOUT_WINDOW_MS: i64 = 5_000;
// Points, sideways range multiplier, trend multiplier, and peak-to-trend multiplier.
const MARKET_STATE_LEVELS: [(u8, f64, f64, f64); 7] = [
    (35, 1.0, 0.25, 1.005),
    (30, 1.1, 0.35, 1.01),
    (25, 1.2, 0.5, 1.01),
    (20, 1.35, 0.7, 1.015),
    (15, 1.6, 1.0, 1.035),
    (10, 2.0, 1.4, 1.06),
    (5, 3.0, 2.0, 1.1),
];

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum BreakoutPosition {
    Held,
    Recovered,
    Retained,
    Half,
    Endangered,
    Lost,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub(crate) enum BreakoutObservation {
    Pending,
    QueueSkipped,
    NoTrades,
    Unavailable,
    Ready {
        window_seconds: i64,
        buy_usdt: f64,
        sell_usdt: f64,
        net_percent: f64,
        position: BreakoutPosition,
        target_price: f64,
        reference_price: f64,
        worst_price: f64,
        last_price: f64,
        last_trade_time: i64,
    },
}

pub(crate) async fn observe_breakout(
    binance: &Binance,
    recent: &RecentTrades,
    symbol: &str,
    movement: Move,
    upward: bool,
) -> BreakoutObservation {
    let start = movement.sample.time + 1;
    let end = start + BREAKOUT_WINDOW_MS;
    let trades = binance.timely_trade_window(recent, symbol, start, end, movement.sample.time + SPIKE_DEADLINE_MS).await;
    match trades {
        Ok(trades) => measure_breakout(trades, movement.sample.price, movement.previous, upward),
        _ => BreakoutObservation::Unavailable,
    }
}

fn measure_breakout(trades: TradeWindow, target_price: f64, reference_price: f64, upward: bool) -> BreakoutObservation {
    let Some(last) = trades.last else {
        return BreakoutObservation::NoTrades;
    };
    let on_breakout_side = |price: f64, boundary: f64| {
        (price - boundary).abs() <= f64::EPSILON * price.max(boundary) * 4.0
            || if upward {
                price > boundary
            } else {
                price < boundary
            }
    };
    let worst_price = if upward { trades.low } else { trades.high };
    let retained_price = reference_price + (target_price - reference_price) * 3.0 / 4.0;
    let half_price = reference_price + (target_price - reference_price) / 2.0;
    let position = if on_breakout_side(last.price, target_price) {
        if on_breakout_side(worst_price, target_price) {
            BreakoutPosition::Held
        } else {
            BreakoutPosition::Recovered
        }
    } else if on_breakout_side(last.price, retained_price) {
        BreakoutPosition::Retained
    } else if on_breakout_side(last.price, half_price) {
        BreakoutPosition::Half
    } else if (upward && last.price > reference_price) || (!upward && last.price < reference_price) {
        BreakoutPosition::Endangered
    } else {
        BreakoutPosition::Lost
    };
    let sell_usdt = trades.total - trades.taker_buy;
    BreakoutObservation::Ready {
        window_seconds: BREAKOUT_WINDOW_MS / 1_000,
        buy_usdt: trades.taker_buy,
        sell_usdt,
        net_percent: (trades.taker_buy - sell_usdt) / trades.total * 100.0,
        position,
        target_price,
        reference_price,
        worst_price,
        last_price: last.price,
        last_trade_time: last.time,
    }
}

pub struct Evaluation {
    pub id: String,
    pub round_id: String,
    pub contract: Contract,
    pub trigger_time: i64,
    pub first_trigger_time: i64,
    pub interval_start: i64,
    pub entry_candidate: bool,
    pub side: Side,
    pub volume: Volume,
    pub(crate) observation: Option<oneshot::Receiver<BreakoutObservation>>,
    pub rule: Rule,
    pub owner: String,
    pub reference_price: f64,
    pub level: u32,
    pub next_alert_price: f64,
    pub(crate) latest_quotes: Arc<LatestQuotes>,
    pub(crate) recent_trades: Arc<RecentTrades>,
}

pub(crate) struct FirstEvidence {
    depth: Option<DepthEvidence>,
    state: Option<MarketState>,
    flow: Option<(f64, f64)>,
    observation: BreakoutObservation,
    order: std::result::Result<Option<PreparedEntry>, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Score {
    breakout_points: u8,
    flow_points: u8,
    price_points: u8,
    turnover_points: u8,
    total: u8,
    range_percent: Option<f64>,
    market_state: Option<MarketState>,
    turnover_bonus: TurnoverBonus,
    flow: FlowScore,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DepthEvidence {
    time: i64,
    bid_usdt: f64,
    ask_usdt: f64,
    bid_levels: usize,
    ask_levels: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FlowScore {
    start: i64,
    end: i64,
    buy_usdt: f64,
    sell_usdt: f64,
    aligned_percent: f64,
    active_points: u8,
    depth: Option<DepthEvidence>,
    depth_percent: Option<f64>,
    depth_points: u8,
    depth_max_points: u8,
    points: u8,
    max_points: u8,
}

impl FlowScore {
    fn new(start: i64, end: i64, buy: f64, total: f64, side: Side, depth: Option<DepthEvidence>) -> Self {
        let aligned = if side == Side::Long { buy } else { total - buy };
        let aligned_percent = (aligned / total * 10_000.0).round() / 100.0;
        let active_points = match aligned_percent {
            share if share >= 75.0 => FLOW_MAX_POINTS,
            share if share >= 70.0 => 25,
            share if share >= 65.0 => 20,
            share if share >= 60.0 => 15,
            share if share >= 55.0 => 10,
            share if share >= 51.0 => 5,
            _ => 0,
        };
        let depth_percent = depth.as_ref().map(|book| {
            let aligned = if side == Side::Long { book.bid_usdt } else { book.ask_usdt };
            (aligned / (book.bid_usdt + book.ask_usdt) * 10_000.0).round() / 100.0
        });
        let depth_points = match depth_percent {
            Some(share) if share >= 80.0 => 25,
            Some(share) if share >= 75.0 => 20,
            Some(share) if share >= 70.0 => 15,
            Some(share) if share >= 65.0 => 10,
            Some(share) if share >= 60.0 => 5,
            _ => 0,
        };
        Self { start, end, buy_usdt: buy, sell_usdt: total - buy, aligned_percent, active_points,
            depth, depth_percent, depth_points, depth_max_points: 25,
            points: (active_points + depth_points).min(FLOW_MAX_POINTS), max_points: FLOW_MAX_POINTS }
    }
}

fn measure_depth(book: Value, now: i64) -> Option<DepthEvidence> {
    let time = book["E"].as_i64().or_else(|| book["T"].as_i64())?;
    if !(now - 15_000..=now + 2_000).contains(&time) { return None; }
    let levels = |key: &str| -> Option<(f64, usize, f64)> {
        let rows = book[key].as_array()?;
        if rows.is_empty() || rows.len() > 1000 { return None; }
        let mut sum = 0.0;
        for row in rows {
            let price = number(&row[0])?;
            let quantity = number(&row[1])?;
            if price <= 0.0 || quantity < 0.0 { return None; }
            sum += price * quantity;
        }
        let best = number(&rows[0][0])?;
        (sum.is_finite() && sum > 0.0).then_some((sum, rows.len(), best))
    };
    let (bid_usdt, bid_levels, bid) = levels("bids")?;
    let (ask_usdt, ask_levels, ask) = levels("asks")?;
    (bid < ask && (bid_usdt + ask_usdt).is_finite()).then_some(DepthEvidence {
        time, bid_usdt, ask_usdt, bid_levels, ask_levels,
    })
}

async fn interval_flow(
    binance: &Binance, recent: &RecentTrades, symbol: &str, start: i64, end: i64,
) -> Option<(f64, f64)> {
    if start >= end { return None; }
    let first_minute = (start + MINUTE_MS - 1).div_euclid(MINUTE_MS) * MINUTE_MS;
    let last_minute = end.div_euclid(MINUTE_MS) * MINUTE_MS;
    if first_minute > last_minute {
        let trades = binance.trade_window(symbol, start, end, Some(recent)).await.ok()?;
        return (trades.total > 0.0).then_some((trades.taker_buy, trades.total));
    }
    let (head, tail) = tokio::join!(
        binance.trade_window(symbol, start, first_minute, Some(recent)),
        binance.trade_window(symbol, last_minute, end, Some(recent)),
    );
    let (head, tail) = (head.ok()?, tail.ok()?);
    let mut buy = head.taker_buy + tail.taker_buy;
    let mut total = head.total + tail.total;
    let mut cursor = first_minute;
    while cursor < last_minute {
        let until = last_minute.min(cursor + 499 * MINUTE_MS);
        let rows: Vec<Value> = binance.get(Endpoint::Klines, json!({
            "symbol":symbol,"interval":"1m","startTime":cursor,"endTime":until-1,
            "limit":(until-cursor)/MINUTE_MS,
        })).await.ok()?;
        let (minute_buy, minute_total) = minute_flow(&rows, cursor, until)?;
        buy += minute_buy;
        total += minute_total;
        cursor = until;
    }
    (total.is_finite() && buy.is_finite() && total > 0.0 && buy <= total).then_some((buy, total))
}

fn minute_flow(rows: &[Value], start: i64, end: i64) -> Option<(f64, f64)> {
    if rows.len() as i64 != (end - start) / MINUTE_MS { return None; }
    let mut cursor = start;
    let mut buy = 0.0;
    let mut total = 0.0;
    for row in rows {
        let amount = number(&row[7])?;
        let taker_buy = number(&row[10])?;
        if row[0].as_i64()? != cursor || row[6].as_i64()? != cursor + MINUTE_MS - 1
            || amount < 0.0 || taker_buy < 0.0 || taker_buy > amount { return None; }
        buy += taker_buy;
        total += amount;
        cursor += MINUTE_MS;
    }
    (buy.is_finite() && total.is_finite()).then_some((buy, total))
}

impl Score {
    fn calculate(
        market_state: Option<MarketState>,
        turnover_bonus: TurnoverBonus,
        position: BreakoutPosition,
        flow: FlowScore,
    ) -> Self {
        let breakout_points = match position {
            BreakoutPosition::Held => 35,
            BreakoutPosition::Recovered => 30,
            BreakoutPosition::Retained => 20,
            BreakoutPosition::Half => 15,
            BreakoutPosition::Endangered => 5,
            BreakoutPosition::Lost => 0,
        };
        let flow_points = flow.points;
        let price_points = market_state.as_ref().map_or(0, |state| state.points);
        let range_percent = market_state.as_ref().map(|state| state.range_percent);
        let turnover_points = turnover_bonus.points;
        Self {
            breakout_points,
            flow_points,
            price_points,
            turnover_points,
            total: breakout_points + flow_points + price_points + turnover_points,
            range_percent,
            market_state,
            turnover_bonus,
            flow,
        }
    }

    fn allows_entry(&self, position: BreakoutPosition) -> bool {
        position != BreakoutPosition::Lost && self.total >= MIN_FIRST_ORDER_SCORE
    }

    fn increase_notional(&self, level: u32, initial: f64) -> Option<f64> {
        let state = self.market_state.as_ref()?;
        let (minimum_breakout, base): (u8, u8) = match state.kind {
            MarketStateKind::Sideways => (15, 35),
            MarketStateKind::Uptrend => (20, 40),
        };
        if !(2..=4).contains(&level) || state.points < 20 || self.breakout_points < minimum_breakout {
            return None;
        }
        let points = self.breakout_points + state.points + self.turnover_points;
        let amount = initial * f64::from(points.saturating_sub(base)) / f64::from(30 + 10 * level);
        (amount.is_finite() && amount > 0.0).then_some(amount)
    }

    fn order_note(&self) -> String {
        let market_state = self.market_state.as_ref().map_or("异动前行情状态（数据不可用）", |state| {
            match state.kind {
                MarketStateKind::Sideways => "异动前横盘",
                MarketStateKind::Uptrend => "异动前上升趋势",
            }
        });
        format!(
            "异动延续评分 {} 分（告警后走势评估 {} / 同向主动成交 + 订单簿深度 {} / 成交额加分 {} / {} {} 分）",
            self.total, self.breakout_points, self.flow_points, self.turnover_points, market_state, self.price_points
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum MarketStateKind {
    Sideways,
    Uptrend,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MarketState {
    start: i64,
    end: i64,
    baseline_percent: f64,
    range_percent: f64,
    trend_percent: f64,
    peak_percent: f64,
    sideways_points: u8,
    trend_points: u8,
    points: u8,
    kind: MarketStateKind,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TurnoverBonus {
    first: bool,
    multiple: Option<f64>,
    points: u8,
    current_turnover: Option<f64>,
    previous_turnover: Option<f64>,
}

impl TurnoverBonus {
    fn new(first: bool, multiple: Option<f64>) -> Self {
        let thresholds = if first { [100.0, 200.0, 400.0, 700.0, 1000.0] }
            else { [5.0, 10.0, 20.0, 50.0, 100.0] };
        let points = multiple.filter(|n| n.is_finite() && *n >= 0.0).map_or(0, |multiple| {
            thresholds.into_iter().zip([3, 5, 10, 15, 20])
                .filter(|(threshold, _)| multiple > *threshold)
                .map(|(_, points)| points).last().unwrap_or(0)
        });
        Self { first, multiple: multiple.filter(|n| n.is_finite() && *n >= 0.0), points,
            current_turnover: None, previous_turnover: None }
    }
}

pub struct Evaluator {
    pub store: Arc<Store>,
    pub binance: Arc<Binance>,
    pub trader: Arc<Trader>,
    pub stop: watch::Receiver<bool>,
    pub slots: Semaphore,
    pub market_state_lock: tokio::sync::Mutex<()>,
}

impl Evaluator {
    pub(crate) async fn protect_upgrade(
        &self, id: &str, owner: &str, rule: Rule, round_id: &str, plan: SpikeExitPlan,
    ) -> Result<()> {
        if *self.stop.borrow() || self.store.rule()? != rule { return Ok(()); }
        if let Err(error) = self.trader.raise_spike_stops(round_id, plan).await {
            self.store.save_spike_protection_error(id, owner, &error)?;
        }
        Ok(())
    }

    pub(crate) async fn prepare_first(
        &self, contract: &Contract, movement: Move, rule: Rule, recent: &RecentTrades, observations: &Binance,
    ) -> FirstEvidence {
        let time = movement.sample.time;
        let start = time + 1;
        let end = start + BREAKOUT_WINDOW_MS;
        let score_deadline = tokio::time::Instant::now() + Duration::from_millis(
            (time + BREAKOUT_WINDOW_MS - now_ms()).max(0) as u64,
        );
        let depth = async {
            let delay = (time + ENTRY_DEPTH_DELAY_MS - now_ms()).max(0) as u64;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let book = tokio::time::timeout_at(score_deadline, self.binance.get::<Value>(
                Endpoint::Depth, json!({"symbol":contract.id,"limit":1000}),
            )).await.ok()?.ok()?;
            measure_depth(book, now_ms())
        };
        let state = async {
            let state = async {
                let _slot = self.slots.acquire().await.ok()?;
                historical_market_state(&self.binance, contract, time, i64::from(rule.seconds),
                    u64::from(rule.continuation.lookback_hours), rule.continuation.max_range_percent).await
            };
            tokio::time::timeout_at(score_deadline, state).await.ok().flatten()
        };
        let observation = async {
            match observations.timely_trade_window(recent, &contract.id, start, end, time + SPIKE_DEADLINE_MS).await {
                Ok(trades) => measure_breakout(trades, movement.sample.price, movement.previous, true),
                Err(_) => BreakoutObservation::Unavailable,
            }
        };
        let order = async {
            if rule.continuation.auto_trade {
                self.trader.prepare_spike_entry(contract, Side::Long, time).await
            } else {
                Ok(None)
            }
        };
        let (depth, state, flow, observation, order) = tokio::join!(
            depth, state, interval_flow(&self.binance, recent, &contract.id, movement.interval_start, start),
            observation, order,
        );
        FirstEvidence { depth, state, flow, observation, order }
    }

    fn finish_entry_timeout(&self, job: &Evaluation) -> Result<()> {
        self.store.finish_breakout_observation(&job.id, &job.owner, &json!(BreakoutObservation::Unavailable))?;
        self.store.finish_spike_evaluation(&job.id, &json!({
            "status":"timed-out","error":ENTRY_DEADLINE_ERROR,"side":job.side,"target":MIN_FIRST_ORDER_SCORE,
        }))
    }

    async fn market_state(&self, job: &Evaluation) -> Result<Option<MarketState>> {
        let _lock = self.market_state_lock.lock().await;
        let Some(first) = self.store.round_alert(&job.round_id, None)? else { return Ok(None); };
        if first["time"].as_i64() != Some(job.first_trigger_time) {
            return Ok(None);
        }
        if let Some(saved) = first.get("marketState") {
            return Ok(serde_json::from_value(saved.clone())?);
        }
        let seconds = first["seconds"].as_i64().ok_or("Missing alert window")?;
        let hours = first["marketStateLookbackHours"].as_u64().unwrap_or(u64::from(job.rule.continuation.lookback_hours));
        let baseline = first["marketStateBaselinePercent"].as_f64().unwrap_or(job.rule.continuation.max_range_percent);
        let state = tokio::time::timeout(Duration::from_secs(12), historical_market_state(
            &self.binance, &job.contract, job.first_trigger_time, seconds, hours, baseline,
        )).await.ok().flatten();
        self.store.save_round_market_state(&job.round_id, job.first_trigger_time, &json!(state))?;
        Ok(state)
    }

    async fn turnover_bonus(&self, job: &Evaluation, total: f64) -> Result<TurnoverBonus> {
        if job.entry_candidate {
            let mut bonus = TurnoverBonus::new(true, job.volume.multiple);
            bonus.current_turnover = job.volume.turnover;
            bonus.previous_turnover = job.volume.baseline;
            return Ok(bonus);
        }
        let Some(previous) = self.store.round_alert(&job.round_id, Some(job.trigger_time))? else {
            return Ok(TurnoverBonus::new(false, None));
        };
        let previous_total = if previous.get("observationMinutes").is_none() {
            previous["volume"]["turnover"].as_f64()
        } else if let Some(saved) = previous["intervalTurnover"].as_f64() {
            Some(saved)
        } else if let (Some(start), Some(time)) = (previous["intervalStart"].as_i64(), previous["time"].as_i64()) {
            let flow = tokio::time::timeout(Duration::from_secs(12),
                interval_flow(&self.binance, &job.recent_trades, &job.contract.id, start, time + 1))
                .await.ok().flatten();
            if let Some((_, amount)) = flow {
                self.store.save_interval_turnover(&job.round_id, time, amount)?;
            }
            flow.map(|(_, amount)| amount)
        } else { None };
        let mut bonus = TurnoverBonus::new(false,
            previous_total.filter(|amount| *amount > 0.0).map(|amount| total / amount));
        bonus.current_turnover = Some(total);
        bonus.previous_turnover = previous_total;
        Ok(bonus)
    }

    pub async fn evaluate(
        &self, mut job: Evaluation, prepared: Option<oneshot::Receiver<Option<FirstEvidence>>>,
    ) -> Result<()> {
        let deadline = job.trigger_time + if job.entry_candidate { SPIKE_DEADLINE_MS } else { MAX_UPGRADE_SCORE_AGE_MS };
        let expired = || now_ms() >= deadline;
        let current = || !*self.stop.borrow() && !expired();
        if job.entry_candidate && expired() {
            return self.finish_entry_timeout(&job);
        }
        if !current() || self.store.rule()? != job.rule {
            return self
                .store
                .finish_spike_evaluation(&job.id, &json!({"status":"interrupted"}));
        }
        let (market_state, observation, flow, depth, order, increase) = if let Some(prepared) = prepared {
            let Ok(Ok(Some(prepared))) = tokio::time::timeout_at(spike_deadline(job.trigger_time), prepared).await else {
                return self.finish_entry_timeout(&job);
            };
            self.store.finish_breakout_observation(&job.id, &job.owner, &json!(prepared.observation))?;
            self.store.save_round_market_state(&job.round_id, job.first_trigger_time, &json!(prepared.state))?;
            let state = self.store.round_alert(&job.round_id, None)?
                .and_then(|first| first.get("marketState").cloned())
                .map(serde_json::from_value).transpose()?.flatten();
            (state, prepared.observation, prepared.flow, prepared.depth, prepared.order, None)
        } else {
            let Some(observation) = job.observation.take() else {
                return self.store.finish_spike_evaluation(&job.id, &json!({"status":"observation-unavailable","side":job.side,"target":MIN_FIRST_ORDER_SCORE}));
            };
            let evidence = async {
                let _permit = self.slots.acquire().await?;
                if !current() || self.store.rule()? != job.rule {
                    return Result::Ok(None);
                }
                Ok(Some(tokio::join!(
                    tokio::time::timeout_at(spike_deadline(job.trigger_time), self.market_state(&job)),
                    observation,
                    tokio::time::timeout_at(spike_deadline(job.trigger_time), interval_flow(
                        &self.binance, &job.recent_trades, &job.contract.id, job.interval_start, job.trigger_time + 1,
                    )),
                )))
            };
            let depth = async {
                let book = tokio::time::timeout_at(spike_deadline(job.trigger_time - 1_000),
                    self.binance.get::<Value>(Endpoint::Depth, json!({"symbol":job.contract.id,"limit":1000})))
                    .await.ok()?.ok()?;
                measure_depth(book, now_ms())
            };
            let prepare_increase = async {
                if !(2..=4).contains(&job.level) || !job.rule.continuation.auto_trade { return None; }
                tokio::time::timeout_at(spike_deadline(job.trigger_time - 1_000),
                    self.trader.prepare_spike_increase(&job.round_id, job.trigger_time))
                    .await.ok()?.ok()?
            };
            let (depth, evidence, increase) = tokio::join!(depth, evidence, prepare_increase);
            let Some((state, observation, flow)) = evidence? else {
                return self.store.finish_spike_evaluation(&job.id, &json!({"status":"interrupted"}));
            };
            (state.ok().transpose()?.flatten(), observation.unwrap_or(BreakoutObservation::Unavailable),
                flow.ok().flatten(), depth, Ok(None), increase)
        };
        if job.entry_candidate && expired() {
            return self.finish_entry_timeout(&job);
        }
        let BreakoutObservation::Ready { position, last_trade_time, worst_price, .. } = observation else {
            let status = if current() { "observation-unavailable" } else { "interrupted" };
            return self.store.finish_spike_evaluation(&job.id, &json!({"status":status,"side":job.side,"target":MIN_FIRST_ORDER_SCORE}));
        };
        let plan = SpikeExitPlan::from_low(job.level, job.trigger_time, worst_price, job.next_alert_price);
        let Some((buy, total)) = flow else {
            return self.store.finish_spike_evaluation(&job.id, &json!({
                "status":"flow-unavailable","side":job.side,"target":MIN_FIRST_ORDER_SCORE
            }));
        };
        let depth = depth.filter(|book| now_ms() - book.time <= 15_000);
        let flow = FlowScore::new(job.interval_start, job.trigger_time, buy, total, job.side, depth);
        self.store.save_interval_turnover(&job.round_id, job.trigger_time, total)?;
        let bonus = tokio::time::timeout_at(spike_deadline(job.trigger_time), self.turnover_bonus(&job, total))
            .await.ok().transpose()?.unwrap_or_else(|| TurnoverBonus::new(job.entry_candidate, None));
        let score = Score::calculate(
            market_state, bonus, position, flow,
        );
        let mut result = json!({"score":score,"side":job.side});
        if !job.entry_candidate {
            if current() && self.store.rule()? == job.rule {
                self.evaluate_increase(&job, &score, plan, last_trade_time, increase, &mut result).await?;
            } else {
                result["status"] = json!("interrupted");
            }
            return self.store.finish_spike_evaluation(&job.id, &result);
        }
        result["target"] = json!(MIN_FIRST_ORDER_SCORE);
        let status = match (
            score.allows_entry(position),
            job.rule.continuation.auto_trade,
            order,
        ) {
            _ if job.entry_candidate && expired() => "timed-out",
            _ if !current() => "interrupted",
            _ if score.market_state.is_none() => "unavailable",
            _ if position == BreakoutPosition::Lost => "breakout-lost",
            (false, ..) => "below-score",
            (_, false, _) => "disabled",
            (_, _, Ok(None)) => "no-account",
            (_, _, Err(error)) => {
                result["error"] = json!(error);
                "failed"
            }
            (_, _, Ok(Some(order))) => {
                let rule = job.rule.continuation;
                let target_notional = rule.initial_order_notional(score.total);
                result["plannedNotional"] = json!(target_notional);
                let mut submitting = result.clone();
                submitting["status"] = json!("submitting");
                let guard = |claim: bool| {
                    if expired() {
                        return Err(ENTRY_DEADLINE_ERROR.into());
                    }
                    let quote = job.latest_quotes.read().unwrap().get(&job.contract.id).copied();
                    if !fresh_entry_quote(quote, last_trade_time, job.reference_price, now_ms()) {
                        return Err("最新行情已失效或价格已回落到参考价，跳过开仓。".to_owned());
                    }
                    if current()
                        && self
                            .store
                            .allow_spike_order(
                                &job.id,
                                &job.owner,
                                job.rule,
                                now_ms(),
                                claim.then_some(&submitting),
                            )
                            .map_err(|error| format!("无法核对异动下单状态：{error}"))?
                    {
                        Ok(())
                    } else {
                        Err("告警已过期或策略设置已变更。".to_owned())
                    }
                };
                let quote_result = wait_for_entry_quote(&job, last_trade_time).await;
                let intent = OrderIntent {
                    strategy_id: MARKET_SPIKE_ID.into(),
                    strategy_name: MARKET_SPIKE_NAME.into(),
                    symbol: job.contract.id.clone(),
                    side: job.side,
                    leverage: 1,
                    entry_budget: Some(EntryBudget { target_notional, max_round_notional: rule.max_round_notional }),
                    spike_exit: Some(plan),
                    stop_loss_percent: rule.stop_loss_percent,
                    take_profit_percent: rule.take_profit_percent,
                    limit_exit_percent: rule.limit_exit_percent(),
                    max_hold_seconds: 300,
                    note: score.order_note(),
                };
                let submitted = match quote_result {
                    Ok(()) => self.trader.submit_prepared_spike(intent, order, RoundOrder {
                        round_id: &job.round_id, signal_id: &job.id, increase: None,
                    }, guard).await,
                    Err(error) => Err(error),
                };
                match submitted {
                    Ok(trade) => {
                        result["tradeId"] = trade["id"].clone();
                        if trade["status"] == "opening" {
                            result["error"] = trade["error"].clone();
                            "unknown"
                        } else {
                            "ordered"
                        }
                    }
                    Err(error) => {
                        result["error"] = json!(error);
                        if error == ENTRY_DEADLINE_ERROR { "timed-out" } else { "failed" }
                    }
                }
            }
        };
        result["status"] = json!(status);
        self.store.finish_spike_evaluation(&job.id, &result)
    }

    async fn evaluate_increase(
        &self, job: &Evaluation, score: &Score, plan: SpikeExitPlan, last_trade_time: i64,
        prepared: Option<PreparedIncrease>, result: &mut Value,
    ) -> Result<()> {
        result["status"] = json!("evaluated");
        if !job.rule.continuation.auto_trade { return Ok(()); }
        let Some(amount) = score.increase_notional(job.level, job.rule.continuation.initial_notional) else { return Ok(()); };
        let Some(revision) = self.trader.auto_account_revision().await else { return Ok(()); };
        let Some(id) = self.trader.spike_trade_id(&job.round_id).await.ok().flatten() else { return Ok(()); };
        let Some(trade) = self.store.trade(&id)? else { return Ok(()); };
        let rule = job.rule.continuation;
        let cap = trade["maxRoundNotional"].as_f64().unwrap_or(rule.max_round_notional);
        let target_notional = amount.min(cap - trade["notional"].as_f64().unwrap_or(cap));
        if target_notional <= 0.0 { return Ok(()); }
        result["tradeId"] = json!(id);
        result["plannedNotional"] = json!(target_notional);
        result["addition"] = json!(true);
        let mut submitting = result.clone();
        submitting["status"] = json!("submitting");
        let guard = |claim: bool| {
            if now_ms() >= job.trigger_time + SPIKE_DEADLINE_MS { return Err(ENTRY_DEADLINE_ERROR.into()); }
            let quote = job.latest_quotes.read().unwrap().get(&job.contract.id).copied();
            if !fresh_entry_quote(quote, last_trade_time, job.reference_price, now_ms()) {
                return Err("最新行情已失效或价格已回落到参考价，跳过补仓。".into());
            }
            if *self.stop.borrow() || !self.store.allow_spike_order(&job.id, &job.owner, job.rule, now_ms(),
                claim.then_some(&submitting)).map_err(|error| error.to_string())? {
                return Err("告警已过期或策略设置已变更。".into());
            }
            Ok(())
        };
        let intent = OrderIntent {
            strategy_id: MARKET_SPIKE_ID.into(), strategy_name: MARKET_SPIKE_NAME.into(),
            symbol: job.contract.id.clone(), side: job.side, leverage: 1,
            entry_budget: Some(EntryBudget { target_notional, max_round_notional: cap }), spike_exit: Some(plan),
            stop_loss_percent: rule.stop_loss_percent, take_profit_percent: rule.take_profit_percent,
            limit_exit_percent: rule.limit_exit_percent(), max_hold_seconds: 300, note: score.order_note(),
        };
        let submitted = match wait_for_entry_quote(job, last_trade_time).await {
            Ok(()) => self.trader.submit_spike_increase(intent, revision, RoundOrder {
                round_id: &job.round_id, signal_id: &job.id,
                increase: Some(RoundIncrease { trade_id: &id, max_position_notional: cap }),
            }, prepared, guard).await,
            Err(error) => Err(error),
        };
        match submitted {
            Ok(trade) => {
                let latest = trade["orders"].as_array().and_then(|orders| orders.iter().find(|order| {
                    order["kind"] == "add-entry" && order["spikeExit"]["level"] == job.level
                }));
                result["status"] = json!(if latest.is_some_and(|order| order["status"] == "filled") { "ordered" } else { "unknown" });
            }
            Err(error) => {
                result["status"] = json!(if error == ENTRY_DEADLINE_ERROR { "timed-out" } else { "failed" });
                result["error"] = json!(error);
            }
        }
        Ok(())
    }
}

async fn wait_for_entry_quote(job: &Evaluation, observed_at: i64) -> std::result::Result<(), String> {
    tokio::time::timeout_at(spike_deadline(job.trigger_time), async {
        loop {
            let quote = job.latest_quotes.read().unwrap().get(&job.contract.id).copied();
            if quote.is_some_and(|quote| quote.time >= observed_at) {
                return if fresh_entry_quote(quote, observed_at, job.reference_price, now_ms()) {
                    Ok(())
                } else {
                    Err("最新行情已失效或价格已回落到参考价，跳过下单。".into())
                };
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.unwrap_or_else(|_| Err(ENTRY_DEADLINE_ERROR.into()))
}

fn fresh_entry_quote(quote: Option<Sample>, observed_at: i64, reference: f64, now: i64) -> bool {
    quote.is_some_and(|quote| quote.time >= observed_at
        && (now - MAX_ENTRY_QUOTE_AGE_MS..=now + 5_000).contains(&quote.time)
        && quote.price > reference)
}

async fn historical_market_state(
    binance: &Binance, contract: &Contract, trigger: i64, seconds: i64, hours: u64, baseline_percent: f64,
) -> Option<MarketState> {
    let end = (trigger - seconds * 1000).div_euclid(MINUTE_MS) * MINUTE_MS;
    let duration = i64::try_from(hours).ok()?.checked_mul(HOUR_MS)?;
    let start = end.checked_sub(duration)?;
    if start < contract.onboard_at || start <= 0 { return None; }
    let mut cursor = start;
    let mut rows = Vec::new();
    while cursor < end {
        let until = end.min(cursor + 499 * MINUTE_MS);
        let page: Vec<Value> = binance.get(Endpoint::Klines, json!({
            "symbol":contract.id,"interval":"1m","limit":(until-cursor)/MINUTE_MS,
            "startTime":cursor,"endTime":until-1,
        })).await.ok()?;
        if page.len() as i64 != (until - cursor) / MINUTE_MS { return None; }
        rows.extend(page);
        cursor = until;
    }
    measure_market_state(&rows, start, end, baseline_percent)
}

fn measure_market_state(rows: &[Value], start: i64, end: i64, baseline_percent: f64) -> Option<MarketState> {
    if rows.len() < 2 || end - start != rows.len() as i64 * MINUTE_MS { return None; }
    let first_price = number(&rows.first()?[1])?;
    let last_price = number(&rows.last()?[4])?;
    let mut high = 0.0_f64;
    let mut low = f64::INFINITY;
    for (index, row) in rows.iter().enumerate() {
        let time = start + index as i64 * MINUTE_MS;
        if row[0].as_i64()? != time || row[6].as_i64()? != time + MINUTE_MS - 1 { return None; }
        let open = number(&row[1])?;
        let bar_high = number(&row[2])?;
        let bar_low = number(&row[3])?;
        let close = number(&row[4])?;
        if open <= 0.0 || bar_low <= 0.0 || bar_low > open.min(close) || bar_high < open.max(close) { return None; }
        high = high.max(bar_high);
        low = low.min(bar_low);
    }
    let range_percent = (high - low) / low * 100.0;
    let trend_percent = (last_price - first_price) / first_price * 100.0;
    let peak_percent = (high - first_price) / first_price * 100.0;
    if ![range_percent, trend_percent, peak_percent].into_iter().all(f64::is_finite) { return None; }
    // Absorb floating-point rounding at inclusive thresholds, including exact zero.
    let at_most = |value: f64, limit: f64| value <= limit || (limit > 0.0 && value - limit <= 1e-9);
    let sideways_points = MARKET_STATE_LEVELS.into_iter().find_map(|(points, range, _, _)|
        at_most(range_percent, baseline_percent * range).then_some(points)
    ).unwrap_or(0);
    let trend_points = MARKET_STATE_LEVELS.into_iter().find_map(|(points, _, trend, peak)|
        (trend_percent >= 0.0 && at_most(trend_percent, baseline_percent * trend)
            && at_most(peak_percent, trend_percent * peak)).then_some(points)
    ).unwrap_or(0);
    let kind = if trend_points > sideways_points { MarketStateKind::Uptrend } else { MarketStateKind::Sideways };
    Some(MarketState {
        start, end, baseline_percent, range_percent, trend_percent, peak_percent,
        sideways_points, trend_points, points: sideways_points.max(trend_points), kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_requires_a_recent_quote_at_or_after_the_breakout_observation() {
        let quote = |time, price| Some(Sample { time, price });
        assert!(fresh_entry_quote(quote(19_000, 101.0), 18_000, 100.0, 20_000));
        assert!(!fresh_entry_quote(quote(17_000, 101.0), 18_000, 100.0, 20_000));
        assert!(!fresh_entry_quote(quote(14_000, 101.0), 10_000, 100.0, 20_000));
        assert!(!fresh_entry_quote(quote(19_000, 100.0), 18_000, 100.0, 20_000));
        assert!(!fresh_entry_quote(None, 18_000, 100.0, 20_000));
    }
    use crate::strategy::Sample;

    #[test]
    fn breakout_observation_reports_taker_flow_and_both_directions_of_price_holding() {
        use BreakoutPosition::{Endangered, Half, Held, Lost, Recovered, Retained};
        for upward in [true, false] {
          let direction = if upward { 1.0 } else { -1.0 };
          let reference: f64 = 100.0;
          let target = reference + direction * 10.0;
          for (worst_progress, last_progress, position) in [
            (1.0, 1.1, Held), (1.0, 1.0, Held),
            (0.9, 1.0, Recovered), (-0.1, 1.1, Recovered),
            (0.7, 0.75, Retained), (0.7, 0.9999, Retained),
            (0.4, 0.5, Half), (0.4, 0.7499, Half),
            (0.0, 0.4999, Endangered), (-0.1, 0.0001, Endangered),
            (0.0, 0.0, Lost), (-0.1, -0.1, Lost),
          ] {
            let worst = reference + direction * 10.0 * worst_progress;
            let last = reference + direction * 10.0 * last_progress;
            let trades = TradeWindow {
                total: 500.0,
                taker_buy: 350.0,
                low: worst.min(last).min(target),
                high: worst.max(last).max(target),
                last: Some(Sample { time: 6_000, price: last }),
            };
            assert_eq!(measure_breakout(trades, target, reference, upward), BreakoutObservation::Ready {
                window_seconds: 5,
                buy_usdt: 350.0,
                sell_usdt: 150.0,
                net_percent: 40.0,
                position,
                target_price: target,
                reference_price: reference,
                worst_price: worst,
                last_price: last,
                last_trade_time: 6_000,
            });
          }
        }
        assert_eq!(measure_breakout(TradeWindow::default(), 110.0, 100.0, true), BreakoutObservation::NoTrades);
    }

    #[test]
    fn turnover_bonus_uses_strict_thresholds_and_ignores_unavailable_or_zero_baselines() {
        for (first, thresholds) in [(true, [100.0, 200.0, 400.0, 700.0, 1000.0]),
            (false, [5.0, 10.0, 20.0, 50.0, 100.0])] {
            let mut previous = 0;
            for (threshold, points) in thresholds.into_iter().zip([3, 5, 10, 15, 20]) {
                assert_eq!(TurnoverBonus::new(first, Some(threshold)).points, previous);
                assert_eq!(TurnoverBonus::new(first, Some(threshold + 0.001)).points, points);
                previous = points;
            }
            for multiple in [None, Some(0.0), Some(f64::INFINITY), Some(f64::NAN), Some(-1.0)] {
                assert_eq!(TurnoverBonus::new(first, multiple).points, 0);
            }
        }
    }

    fn market_state_bars(trend: f64, peak: f64, low: f64) -> [Value; 2] {
        let close = 100.0 + trend;
        [
            json!([0, 100, 100.0 + peak, low, 100, 0, 59_999]),
            json!([60_000, 100, close.max(100.0), close.min(100.0), close, 0, 119_999]),
        ]
    }

    #[test]
    fn sideways_score_uses_inclusive_range_thresholds_and_the_configured_baseline() {
        for (range, points) in [(5.0, 35), (5.5, 30), (6.0, 25), (6.75, 20), (8.0, 15), (10.0, 10), (15.0, 5)] {
            let rows = market_state_bars(0.0, range, 100.0);
            let state = measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0).unwrap();
            assert_eq!(state.sideways_points, points);
            assert_eq!(state.trend_points, 0);
            assert_eq!(state.points, points);
            assert_eq!(state.kind, MarketStateKind::Sideways);
            let above = market_state_bars(0.0, range + 0.001, 100.0);
            assert_eq!(measure_market_state(&above, 0, 2 * MINUTE_MS, 5.0).unwrap().points, points - 5);
        }
        let rows = market_state_bars(0.0, 8.0, 100.0);
        assert_eq!(measure_market_state(&rows, 0, 2 * MINUTE_MS, 8.0).unwrap().points, 35);
        assert_eq!(measure_market_state(&rows, 0, 2 * MINUTE_MS, 0.0).unwrap().points, 0);
    }

    #[test]
    fn trend_score_checks_the_close_and_peak_limits_for_each_level() {
        for (trend, peak_factor, points, above_peak_points) in [
            (1.25, 1.005, 35, 30), (1.75, 1.01, 30, 20), (2.5, 1.01, 25, 20),
            (3.5, 1.015, 20, 15), (5.0, 1.035, 15, 10), (7.0, 1.06, 10, 5), (10.0, 1.1, 5, 0),
        ] {
            let measure = |trend, peak| {
                measure_market_state(&market_state_bars(trend, peak, 80.0), 0, 2 * MINUTE_MS, 5.0).unwrap()
            };
            let state = measure(trend, trend * peak_factor);
            assert_eq!(state.trend_points, points);
            assert_eq!(state.sideways_points, 0);
            assert_eq!(state.points, points);
            assert_eq!(state.kind, MarketStateKind::Uptrend);
            let above_trend = trend + 0.001;
            assert_eq!(measure(above_trend, above_trend * peak_factor).trend_points, points - 5);
            assert_eq!(measure(trend, trend * peak_factor + 0.001).trend_points, above_peak_points);
        }
        let falling = market_state_bars(-1.0, 0.0, 80.0);
        assert_eq!(measure_market_state(&falling, 0, 2 * MINUTE_MS, 5.0).unwrap().trend_points, 0);
        let zero = market_state_bars(0.0, 0.0, 80.0);
        assert_eq!(measure_market_state(&zero, 0, 2 * MINUTE_MS, 5.0).unwrap().trend_points, 35);
    }

    #[test]
    fn market_state_requires_complete_candles_and_prefers_sideways_on_a_tie() {
        let mut rows = market_state_bars(1.25, 1.25, 100.0);
        let state = measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0).unwrap();
        assert_eq!((state.sideways_points, state.trend_points), (35, 35));
        assert_eq!(state.kind, MarketStateKind::Sideways);
        assert!(measure_market_state(&rows[..1], 0, 2 * MINUTE_MS, 5.0).is_none());
        rows[1][0] = json!(60_001);
        assert!(measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0).is_none());
        rows[1][0] = json!(60_000);
        rows[1][4] = json!(102.0);
        assert!(measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0).is_none());
    }

    #[test]
    fn combined_score_and_order_note_use_the_selected_market_state() {
        for (rows, label) in [
            (market_state_bars(0.0, 4.0, 100.0), "异动前横盘 35 分"),
            (market_state_bars(1.25, 1.25, 95.0), "异动前上升趋势 35 分"),
        ] {
            let state = measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0);
            let score = Score::calculate(state, TurnoverBonus::new(true, Some(1001.0)),
                BreakoutPosition::Held, FlowScore::new(1, 2, 75.0, 100.0, Side::Long, None));
            assert_eq!(score.total, 120);
            assert_eq!(score.price_points, 35);
            assert_eq!(score.turnover_points, 20);
            assert!(score.allows_entry(BreakoutPosition::Held));
            assert!(score.order_note().contains(label));
        }
        let score = Score::calculate(None, TurnoverBonus::new(true, None),
            BreakoutPosition::Held, FlowScore::new(1, 2, 75.0, 100.0, Side::Long, None));
        assert_eq!(score.total, 65);
        assert_eq!(json!(score)["marketState"], Value::Null);
    }

    #[test]
    fn first_entry_requires_seventy_five_points_and_an_intact_breakout() {
        let mut score = Score::calculate(None, TurnoverBonus::new(true, None),
            BreakoutPosition::Held, FlowScore::new(1, 2, 75.0, 100.0, Side::Long, None));
        score.total = 74;
        assert!(!score.allows_entry(BreakoutPosition::Held));
        score.total = 75;
        assert!(score.allows_entry(BreakoutPosition::Held));
        assert!(!score.allows_entry(BreakoutPosition::Lost));
    }

    #[test]
    fn upgrade_sizing_uses_only_the_three_requested_scores_and_levels() {
        let rows = market_state_bars(0.0, 4.0, 100.0);
        let state = measure_market_state(&rows, 0, 2 * MINUTE_MS, 5.0);
        let mut score = Score::calculate(state, TurnoverBonus::new(false, Some(11.0)),
            BreakoutPosition::Half, FlowScore::new(1, 2, 0.0, 100.0, Side::Long, None));
        assert_eq!(score.increase_notional(2, 10.0), Some(4.0));
        assert!((score.increase_notional(4, 10.0).unwrap() - 200.0 / 70.0).abs() < 1e-12);
        assert_eq!(score.increase_notional(1, 10.0), None);
        assert_eq!(score.increase_notional(5, 10.0), None);
        score.market_state.as_mut().unwrap().kind = MarketStateKind::Uptrend;
        assert_eq!(score.increase_notional(2, 10.0), None);
        score.breakout_points = 20;
        assert_eq!(score.increase_notional(2, 10.0), Some(4.0));
        score.market_state.as_mut().unwrap().points = 20;
        score.turnover_points = 0;
        assert_eq!(score.increase_notional(2, 10.0), None);
    }

    #[test]
    fn active_flow_and_depth_use_independent_thresholds_and_cap_at_30() {
        for side in [Side::Long, Side::Short] {
            for (share, points) in [(50.99, 0), (51.0, 5), (54.99, 5), (55.0, 10), (59.99, 10),
                (60.0, 15), (64.99, 15), (65.0, 20), (69.99, 20), (70.0, 25), (74.99, 25),
                (75.0, 30), (100.0, 30)] {
                let buy = if side == Side::Long { share } else { 100.0 - share };
                let flow = FlowScore::new(1, 2, buy, 100.0, side, None);
                assert_eq!(flow.active_points, points);
                assert_eq!(flow.points, points);
                assert_eq!(flow.depth_points, 0);
            }
            for (share, points) in [(59.99, 0), (60.0, 5), (64.99, 5), (65.0, 10),
                (69.99, 10), (70.0, 15), (74.99, 15), (75.0, 20), (79.99, 20),
                (80.0, 25), (100.0, 25)] {
                let bid = if side == Side::Long { share } else { 100.0 - share };
                let depth = DepthEvidence { time: 2, bid_usdt: bid, ask_usdt: 100.0 - bid, bid_levels: 1, ask_levels: 1 };
                let buy = if side == Side::Long { 55.0 } else { 45.0 };
                let flow = FlowScore::new(1, 2, buy, 100.0, side, Some(depth));
                assert_eq!(flow.depth_points, points);
                assert_eq!(flow.depth_max_points, 25);
                assert_eq!(flow.points, (10 + points).min(30));
                assert_eq!(json!(flow)["maxPoints"], 30);
            }
        }
    }

    #[test]
    fn depth_uses_notional_and_rejects_stale_or_invalid_snapshots() {
        let book = json!({"E":1000,"bids":[["2","10"]],"asks":[["3","10"]]});
        let depth = measure_depth(book.clone(), 1000).unwrap();
        assert_eq!((depth.bid_usdt, depth.ask_usdt), (20.0, 30.0));
        assert!(measure_depth(book, 17000).is_none());
        for book in [
            json!({"E":1000,"bids":[],"asks":[["3","10"]]}),
            json!({"E":1000,"bids":[["4","10"]],"asks":[["3","10"]]}),
            json!({"E":1000,"bids":[["2","-1"]],"asks":[["3","10"]]}),
        ] {
            assert!(measure_depth(book, 1000).is_none());
        }
    }

    #[test]
    fn full_minutes_sum_taker_quote_and_reject_missing_duplicate_or_invalid_candles() {
        let bar = |time, total, buy| json!([time,0,0,0,0,0,time+59999,total,0,0,buy]);
        let rows = vec![bar(60000, 100.0, 60.0), bar(120000, 200.0, 80.0)];
        assert_eq!(minute_flow(&rows, 60000, 180000), Some((140.0, 300.0)));
        assert_eq!(minute_flow(&[], 60000, 60000), Some((0.0, 0.0)));
        assert!(minute_flow(&rows[..1], 60000, 180000).is_none());
        assert!(minute_flow(&[rows[0].clone(), rows[0].clone()], 60000, 180000).is_none());
        assert!(minute_flow(&[bar(60000, 100.0, 101.0)], 60000, 120000).is_none());
        assert!(minute_flow(&[bar(60000, 100.0, -1.0)], 60000, 120000).is_none());
    }
}
