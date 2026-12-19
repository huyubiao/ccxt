use std::time::Duration;

use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::binance::{Binance, Endpoint};
use crate::spike_log::SpikeTrace;
use crate::strategy::{SpikeTrailing, STOP_WINDOW_MS};

use super::exit_orders::{normalized_price, working, LIMIT_EXIT, STOP_LOSS};
use super::{
    add_entry::owns_position, entry_market, mark_price, now_ms, number, trade_position,
    BinanceusdmCore, ExchangeValue, SpikeExitPlan, Trade, TradeResult, Trader, TradingClient,
};

const LEGACY_TAKE_PROFIT_SHARE: f64 = 0.30;
const TAKE_PROFIT_SHARE: f64 = 0.20;
const TREND_SHARE: f64 = 0.40;
const MINUTE_MS: i64 = 60_000;
const MARK_PAGE_SIZE: i64 = 99;
const AGGREGATE_PAGE_SIZE: usize = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SpikeSplit {
    take_profit: f64,
    trend: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SpikeTrend {
    next_minute: i64,
    highest_close: Option<f64>,
    drawdown_percent: f64,
}

impl SpikeTrend {
    pub(super) fn new(opened_at: i64, drawdown_percent: f64) -> Self {
        Self { next_minute: opened_at.div_euclid(MINUTE_MS) * MINUTE_MS, highest_close: None, drawdown_percent }
    }

    fn due_end(self, now: i64) -> Option<i64> {
        let closed_before = (now - 1_000).div_euclid(MINUTE_MS) * MINUTE_MS;
        let end = closed_before.min(self.next_minute + MARK_PAGE_SIZE * MINUTE_MS);
        (end > self.next_minute).then_some(end)
    }

    fn with_page(self, end: i64, rows: &[Vec<Value>]) -> TradeResult<Self> {
        if rows.len() as i64 != (end - self.next_minute) / MINUTE_MS {
            return Err("已收盘标记价分钟线有缺口。".into());
        }
        let mut next = self;
        for row in rows {
            if row.first().and_then(Value::as_i64) != Some(next.next_minute)
                || row.get(6).and_then(Value::as_i64) != Some(next.next_minute + MINUTE_MS - 1)
            {
                return Err("标记价分钟线时间不连续。".into());
            }
            let close = row.get(4).and_then(number).filter(|price| price.is_finite() && *price > 0.0)
                .ok_or("标记价分钟线缺少有效收盘价。")?;
            next.highest_close = Some(next.highest_close.map_or(close, |highest| highest.max(close)));
            next.next_minute += MINUTE_MS;
        }
        Ok(next)
    }

    fn candidate(self) -> Option<f64> {
        let target = self.highest_close? * (1.0 - self.drawdown_percent / 100.0);
        (target.is_finite() && target > 0.0).then_some(target)
    }
}

#[derive(Debug, PartialEq)]
struct WindowPrices {
    low: f64,
    last: f64,
}

impl WindowPrices {
    fn stop_candidate(&self, trigger: f64) -> Option<f64> {
        let tolerance = f64::EPSILON * trigger * 4.0;
        if self.low > trigger + tolerance {
            Some(trigger)
        } else if self.low < trigger - tolerance && self.last >= trigger - tolerance {
            Some(self.low)
        } else {
            None
        }
    }
}

async fn window_prices(binance: &Binance, symbol: &str, end: i64) -> TradeResult<Option<WindowPrices>> {
    let start = end - STOP_WINDOW_MS;
    let mut previous: Option<(i64, i64)> = None;
    let mut prices: Option<WindowPrices> = None;
    for _ in 0..12 {
        let query = match previous {
            Some((id, _)) => json!({"symbol":symbol,"fromId":id + 1,"limit":AGGREGATE_PAGE_SIZE}),
            None => json!({"symbol":symbol,"startTime":start + 1,"endTime":end,"limit":AGGREGATE_PAGE_SIZE}),
        };
        let rows: Vec<Value> = binance.get(Endpoint::AggregateTrades, query).await
            .map_err(|error| error.reason())?;
        for row in &rows {
            let id = row["a"].as_i64().filter(|id| *id >= 0 && *id < i64::MAX)
                .ok_or("成交记录缺少有效编号。")?;
            let time = row["T"].as_i64().filter(|time| *time > start)
                .ok_or("成交记录时间超出查询范围。")?;
            if previous.is_some_and(|(last_id, last_time)| id != last_id + 1 || time < last_time) {
                return Err("成交记录不连续。".into());
            }
            if time > end { return Ok(prices); }
            let price = number(&row["p"]).filter(|price| *price > 0.0).ok_or("成交记录缺少有效价格。")?;
            let low = prices.as_ref().map_or(price, |prices| prices.low.min(price));
            prices = Some(WindowPrices { low, last: price });
            previous = Some((id, time));
        }
        if rows.len() < AGGREGATE_PAGE_SIZE { return Ok(prices); }
    }
    Err("30 秒成交记录超出查询容量。".into())
}

pub(super) async fn supervise(trader: &Trader, mut stop: watch::Receiver<bool>) {
    let mut trend_stop = stop.clone();
    tokio::join!(async {
        while !*stop.borrow() {
            trader.check_spike_windows().await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                _ = stop.changed() => {},
            }
        }
    }, async {
        while !*trend_stop.borrow() {
            trader.check_spike_trends().await;
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                _ = trend_stop.changed() => {},
            }
        }
    });
}

pub(super) fn check_initial_stop(
    core: &BinanceusdmCore,
    symbol: &str,
    plan: SpikeExitPlan,
    mark: f64,
) -> TradeResult<()> {
    if plan.stop <= 0.0 || !plan.stop.is_finite() || !plan.target.is_finite() || plan.target <= 0.0
    {
        return Err("无法计算告警止损或下一级止盈价格。".into());
    }
    let stop = round_stop(core, symbol, plan.stop)?;
    if stop >= mark {
        return Err("标记价已跌到本批初始止损价，跳过下单。".into());
    }
    Ok(())
}

pub(super) fn round_stop(core: &BinanceusdmCore, symbol: &str, price: f64) -> TradeResult<f64> {
    align_price(core, symbol, price, false)
}

fn align_price(core: &BinanceusdmCore, symbol: &str, price: f64, round_up: bool) -> TradeResult<f64> {
    let market = ccxt_pro::get_value(&core.markets, &ExchangeValue::from(symbol)).to_json();
    let tick = number(&market["precision"]["price"])
        .filter(|tick| *tick > 0.0)
        .ok_or("无法读取合约价格步长。")?;
    let price = if round_up { -floor_to_step(-price, tick) } else { floor_to_step(price, tick) };
    normalized_price(core, symbol, price)
}

pub(super) fn floor_to_step(value: f64, step: f64) -> f64 {
    let units = value / step;
    let rounded = (units + f64::EPSILON * units.abs().max(1.0) * 4.0).floor() * step;
    let decimals = step
        .to_string()
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len());
    format!("{rounded:.decimals$}").parse().unwrap_or(rounded)
}

fn split_take_profit(market: &Value, filled: f64, target: f64, price: f64, share: f64) -> Option<f64> {
    let filters = market["info"]["filters"].as_array()?;
    let lot = filters
        .iter()
        .find(|rule| rule["filterType"] == "LOT_SIZE")?;
    let market_lot = filters
        .iter()
        .find(|rule| rule["filterType"] == "MARKET_LOT_SIZE")?;
    let lot_step = number(&lot["stepSize"]).filter(|step| *step > 0.0)?;
    let market_step = number(&market_lot["stepSize"])?;
    let precision = number(&market["precision"]["amount"]).filter(|step| *step > 0.0)?;
    let amount = floor_to_step(
        filled * share,
        lot_step.max(market_step).max(precision),
    );
    let rest = filled - amount;
    let min_cost = number(&market["limits"]["cost"]["min"])?;
    (amount > 0.0
        && amount >= number(&lot["minQty"])?
        && amount <= number(&lot["maxQty"])?
        && amount * target >= min_cost
        && rest >= number(&market_lot["minQty"])?
        && rest * price >= min_cost)
        .then_some(amount)
}

fn split_spike_batch(market: &Value, filled: f64, target: f64, mark: f64) -> SpikeSplit {
    fn trend_quantity(market: &Value, filled: f64, take_profit: f64, mark: f64) -> Option<f64> {
        let market_lot = market["info"]["filters"].as_array()?.iter()
            .find(|rule| rule["filterType"] == "MARKET_LOT_SIZE")?;
        let step = number(&market_lot["stepSize"])?.max(number(&market["precision"]["amount"])?);
        if step <= 0.0 {
            return None;
        }
        let trend = floor_to_step(filled * TREND_SHARE, step);
        let ladder = filled - take_profit - trend;
        let min = number(&market_lot["minQty"])?;
        let max = number(&market_lot["maxQty"])?;
        let min_cost = number(&market["limits"]["cost"]["min"])?;
        let valid = |amount: f64| amount + step * 1e-6 >= min && amount <= max
            && amount > 0.0 && amount * mark >= min_cost;
        (valid(trend) && valid(ladder) && valid(filled - trend)).then_some(trend)
    }
    let take_profit = split_take_profit(market, filled, target, mark, TAKE_PROFIT_SHARE).unwrap_or(0.0);
    let trend = trend_quantity(market, filled, take_profit, mark).unwrap_or(0.0);
    SpikeSplit { take_profit, trend }
}

fn raised_stop(current: f64, candidate: f64, mark: f64) -> f64 {
    if candidate > current && candidate < mark {
        candidate
    } else {
        current
    }
}

impl Trader {
    async fn check_spike_trends(&self) {
        let Ok(active) = self.store.active_trades() else { return; };
        let now = now_ms();
        let due = active.into_iter().filter(|row| row["status"] == "open" && row["spikeTrend"].is_object())
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter_map(|trade| {
                let trend = trade.spike_trend?;
                let end = trend.due_end(now)?;
                let active = trade.orders.iter().enumerate()
                    .any(|(i, _)| trade.spike_remaining(i, true) > 1e-10);
                active.then_some((trade, trend, end))
            });
        stream::iter(due).for_each_concurrent(4, |(trade, trend, end)| async move {
            let request = self.market_data.get::<Vec<Vec<Value>>>(Endpoint::MarkKlines, json!({
                "symbol":trade.symbol, "interval":"1m", "startTime":trend.next_minute,
                "endTime":end - 1, "limit":(end - trend.next_minute) / MINUTE_MS,
            }));
            let trace = SpikeTrace::new(&trade.symbol, end);
            let result = async {
                let rows = tokio::time::timeout(Duration::from_secs(5), request).await
                    .map_err(|_| "标记价分钟线查询超时。".to_owned())?.map_err(|error| error.reason())?;
                let next = trend.with_page(end, &rows)?;
                self.apply_spike_trend(&trade, trend, next).await
            }.await;
            if let Err(error) = result {
                trace.event("spike_trend_window", "failed", json!({"error":error}));
            }
        }).await;
    }

    async fn apply_spike_trend(&self, snapshot: &Trade, previous: SpikeTrend, next: SpikeTrend) -> TradeResult<()> {
        let _symbol = self.symbol_lock(&snapshot.symbol).lock_owned().await;
        let _operation = self.begin_trade_operation(&snapshot.id)?;
        let mut trade = self.load(&snapshot.id)?;
        if trade.status != "open" || trade.spike_trend != Some(previous) {
            return Ok(());
        }
        let account = self.account.read().await;
        if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) {
            return Ok(());
        }
        let Some(exchange) = &account.exchange else { return Ok(()); };
        trade.spike_trend = Some(next);
        self.save(&trade)?;
        if next.highest_close == previous.highest_close {
            return Ok(());
        }
        let mut core = exchange.lock().await;
        self.reconcile_round_increase(&mut core, &mut trade).await?;
        if trade.status == "open" {
            self.refresh_pending_exits(&mut core, &mut trade).await;
            if owns_position(&trade, trade_position(&mut core, &trade).await?) {
                self.setup_spike_exits(&mut core, &mut trade, None).await?;
            }
        }
        Ok(())
    }

    async fn check_spike_windows(&self) {
        let Ok(active) = self.store.active_trades() else { return; };
        let now = now_ms();
        let due = active.into_iter().filter(|row| row["status"] == "open" && row["strategy"]["id"] == super::MARKET_SPIKE_ID)
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter_map(|trade| {
                let trailing = self.spike_window_state(&trade)?;
                if trade.spike_trend.is_some() && !trade.orders.iter().enumerate()
                    .any(|(i, _)| trade.spike_remaining(i, false) > 1e-10) {
                    return None;
                }
                Some((trade, trailing, trailing.due_window(now)?))
            });
        stream::iter(due).for_each_concurrent(4, |(trade, trailing, end)| async move {
            let trace = SpikeTrace::new(&trade.symbol, end);
            let prices = tokio::time::timeout(Duration::from_secs(5), window_prices(&self.market_data, &trade.symbol, end)).await;
            let trigger = trailing.trigger().expect("due windows have a valid trigger");
            let candidate = match prices {
                Ok(Ok(prices)) => prices.and_then(|prices| prices.stop_candidate(trigger)),
                Ok(Err(error)) => {
                    trace.event("spike_stop_window", "unavailable", json!({"error":error}));
                    None
                }
                Err(_) => {
                    trace.event("spike_stop_window", "timed-out", Value::Null);
                    None
                }
            };
            if let Err(error) = self.apply_spike_window(&trade.id, trailing, end, candidate).await {
                trace.event("spike_stop_window", "failed", json!({"error":error}));
            }
        }).await;
    }

    fn spike_window_state(&self, trade: &Trade) -> Option<SpikeTrailing> {
        if let Some(trailing) = trade.spike_trailing { return Some(trailing); }
        // Existing IOC trades recorded the observation percent and the first alert separately.
        let entry = trade.orders.first()?;
        entry.spike_exit?;
        entry.limit_price?;
        let alert = self.store.round_alert(trade.round_id.as_deref()?, None).ok()??;
        SpikeTrailing::from_first_alert(&alert, trade.take_profit_percent)
    }

    async fn apply_spike_window(
        &self, id: &str, trailing: SpikeTrailing, end: i64, candidate: Option<f64>,
    ) -> TradeResult<()> {
        let _symbol = self.symbol_lock(&self.load(id)?.symbol).lock_owned().await;
        let _trade_operation = self.begin_trade_operation(id)?;
        let mut trade = self.load(id)?;
        if trade.status != "open" || self.spike_window_state(&trade) != Some(trailing)
            || trailing.due_window(now_ms()) != Some(end)
        { return Ok(()); }
        let account = self.account.read().await;
        if trade.mode != account.settings.mode || !account.matches_key(trade.account_fingerprint.as_deref()) { return Ok(()); }
        let Some(exchange) = &account.exchange else { return Ok(()); };

        let mut next = trailing;
        next.last_window_end = end;
        trade.spike_trailing = Some(next);
        self.save(&trade)?;
        let Some(candidate) = candidate.filter(|&price| trade.stop_loss.is_some_and(|current| price > current)) else {
            return Ok(());
        };
        let mut core = exchange.lock().await;
        self.reconcile_round_increase(&mut core, &mut trade).await?;
        if trade.status != "open" { return Ok(()); }
        self.refresh_pending_exits(&mut core, &mut trade).await;
        if !owns_position(&trade, trade_position(&mut core, &trade).await?) {
            return Ok(());
        }
        entry_market(&mut core, &trade.unified_symbol).await?;
        let candidate = round_stop(&core.core, &trade.unified_symbol, candidate)?;
        if trade.stop_loss.is_some_and(|current| candidate > current) {
            next.pending_stop = Some(candidate);
            trade.spike_trailing = Some(next);
            self.save(&trade)?;
            self.setup_spike_exits(&mut core, &mut trade, None).await?;
        }
        Ok(())
    }

    pub(super) async fn cancel_spike_profit(
        &self,
        core: &mut TradingClient,
        trade: &mut Trade,
        entry_index: usize,
    ) -> TradeResult<()> {
        for index in 0..trade.orders.len() {
            let order = &trade.orders[index];
            if order.entry_index == Some(entry_index) && working(order, Some(LIMIT_EXIT)) {
                self.sync_exit(core, trade, index, true).await?;
            }
        }
        Ok(())
    }

    /// A trigger wins the race with a replacement. Only its own batch and
    /// stop group share the quantity being sold.
    pub(super) async fn on_spike_stop_trigger(
        &self, core: &mut TradingClient, trade: &mut Trade, index: usize,
    ) -> TradeResult<()> {
        let Some(batch) = trade.orders[index].entry_index else { return Ok(()); };
        let trend = trade.orders[index].spike_trend_stop;
        let mut result = Ok(());
        for other in 0..trade.orders.len() {
            let order = &trade.orders[other];
            if other != index && order.entry_index == Some(batch) && order.spike_trend_stop == trend
                && working(order, Some(STOP_LOSS)) && !order.spike_stop_triggered()
            {
                result = result.and(self.sync_exit(core, trade, other, true).await);
            }
        }
        if !trend {
            result = result.and(self.cancel_spike_profit(core, trade, batch).await);
        }
        result
    }

    async fn retire_spike_stop(
        &self, core: &mut TradingClient, trade: &mut Trade, index: usize,
    ) -> TradeResult<bool> {
        let canceled = self.sync_exit(core, trade, index, true).await;
        if trade.orders[index].spike_stop_triggered() {
            self.on_spike_stop_trigger(core, trade, index).await?;
            return Ok(false);
        }
        canceled.map_err(|error| format!("同一分仓可能有重复止损，待重试撤销旧单：{error}"))?;
        Ok(true)
    }

    pub(super) async fn sync_spike_exits(
        &self,
        core: &mut TradingClient,
        trade: &mut Trade,
        only_entry: Option<usize>,
    ) -> TradeResult<()> {
        let market = entry_market(core, &trade.unified_symbol).await?;
        let mark = mark_price(core, &trade.symbol).await?;
        let step = number(&market["precision"]["amount"])
            .filter(|step| *step > 0.0)
            .ok_or("无法读取合约数量步长。")?;
        let lift = trade.spike_trailing.and_then(|trailing| trailing.pending_stop)
            .filter(|_| only_entry.is_none());
        let trend_lift = trade.spike_trend.and_then(SpikeTrend::candidate)
            .map(|price| round_stop(&core.core, &trade.unified_symbol, price)).transpose()?;
        let entries = only_entry.map_or(0..trade.orders.len(), |index| index..index + 1);
        for entry_index in entries {
            let entry = &trade.orders[entry_index];
            let (Some(plan), Some(execution)) = (entry.spike_exit, entry.execution.clone()) else {
                continue;
            };
            let fill_based_target = trade.spike_trailing.is_some() || (entry.kind == "entry" && entry.limit_price.is_some());
            let profit_price = if fill_based_target {
                execution.average() * (1.0 + trade.take_profit_percent / 100.0)
            } else {
                plan.target
            };
            let target = if fill_based_target {
                align_price(&core.core, &trade.unified_symbol, profit_price, true)?
            } else {
                normalized_price(&core.core, &trade.unified_symbol, profit_price)?
            };
            if trade.spike_trend.is_some() && entry.spike_split.is_none() {
                let split = split_spike_batch(&market, execution.filled, target, mark);
                trade.orders[entry_index].spike_split = Some(split);
                self.save(trade)?;
            }
            let split = trade.orders[entry_index].spike_split;
            if [false, true].into_iter().any(|trend| trade.spike_remaining(entry_index, trend) < -step / 2.0) {
                return Err("分仓实际平仓数量超过分配数量，需重新核对仓位。".into());
            }

            let (ladder_stop, may_take_profit) = self.sync_spike_stop_group(
                core, trade, entry_index, false, plan.stop, lift, mark, step,
            ).await?;
            if let Some(price) = ladder_stop {
                trade.stop_loss = Some(trade.stop_loss.map_or(price, |stop| stop.max(price)));
            }
            if split.is_some_and(|split| split.trend > 0.0) {
                let trend_initial = trade.orders[0].spike_exit.map_or(plan.stop, |first| first.stop);
                self.sync_spike_stop_group(
                    core, trade, entry_index, true, trend_initial, trend_lift, mark, step,
                ).await?;
            }

            let last_limit = trade.orders.iter().rev()
                .find(|order| order.entry_index == Some(entry_index) && order.kind == LIMIT_EXIT);
            let should_place = last_limit
                .is_none_or(|order| order.status == "failed" && now_ms() - order.time >= 10_000);
            if may_take_profit && target > execution.average() && should_place {
                let amount = match split {
                    Some(split) => Some(split.take_profit).filter(|amount| *amount > 0.0),
                    None => split_take_profit(&market, execution.filled, target, mark, LEGACY_TAKE_PROFIT_SHARE),
                };
                if let Some(amount) = amount.filter(|amount| *amount <= trade.spike_remaining(entry_index, false)) {
                    let params = json!({"positionSide":trade.side.position_side(),"timeInForce":"GTC"});
                    match self.submit_exit(core, trade, LIMIT_EXIT, trade.side.exit(), amount,
                        target, params, Some(entry_index), false).await
                    {
                        Ok(()) => trade.take_profit = Some(target),
                        Err(error) => trade.error = Some(format!("分批止盈挂单待核对：{error}")),
                    }
                }
            }
        }
        if let Some(target) = lift {
            trade.finish_spike_lift(target, step);
        }
        trade.pending_limit_exit_percent = None;
        self.save(trade)
    }

    async fn sync_spike_stop_group(
        &self, core: &mut TradingClient, trade: &mut Trade, entry_index: usize, trend: bool,
        initial: f64, lift: Option<f64>, mark: f64, step: f64,
    ) -> TradeResult<(Option<f64>, bool)> {
        let matches_group = |order: &super::TradeOrder| {
            order.entry_index == Some(entry_index) && order.spike_trend_stop == trend && order.kind == STOP_LOSS
        };
        let stops: Vec<_> = trade.orders.iter().enumerate()
            .filter(|(_, order)| matches_group(order) && working(order, None))
            .map(|(index, _)| index).collect();
        for &index in &stops {
            if trade.orders[index].exchange_id.is_none() {
                self.sync_exit(core, trade, index, false).await?;
            }
        }
        let mut stops: Vec<_> = stops.into_iter().filter(|&index| working(&trade.orders[index], None)).collect();
        if let Some(&index) = stops.iter().find(|&&i| trade.orders[i].spike_stop_triggered()) {
            self.on_spike_stop_trigger(core, trade, index).await?;
            return Ok((None, false));
        }
        if stops.iter().any(|&i| trade.orders[i].exchange_id.is_none()) {
            return Err("止损回执待核对，保留原单。".into());
        }
        // A previous attempt may have stopped between POST and DELETE. Keep
        // the newest confirmed cover and retry cleanup before any further POST.
        let required = trade.spike_remaining(entry_index, trend);
        if stops.len() > 1 && required >= step / 2.0 {
            let keep = stops.iter().rev().copied()
                .find(|&i| trade.orders[i].amount + step / 2.0 >= required)
                .ok_or("重复止损均未覆盖剩余数量。")?;
            for &index in &stops {
                if index != keep && !self.retire_spike_stop(core, trade, index).await? {
                    return Ok((None, false));
                }
            }
            stops.retain(|&index| index == keep);
        }
        let stopped = trade.orders.iter().any(|order| matches_group(order) && order.spike_stop_triggered());
        let at_stop = stops.iter().any(|&index| trade.orders[index].trigger_price.is_some_and(|price| mark <= price));
        if !trend && (stopped || at_stop || trade.spike_remaining(entry_index, false) < step / 2.0) {
            self.cancel_spike_profit(core, trade, entry_index).await?;
        }
        let remaining = floor_to_step(trade.spike_remaining(entry_index, trend).max(0.0), step);
        if at_stop {
            // The exchange is executing a stop. Reconcile the child before replacing anything.
            return Ok((None, false));
        }
        if remaining == 0.0 {
            for index in stops {
                self.sync_exit(core, trade, index, true).await?;
            }
            return Ok((None, false));
        }
        let initial = round_stop(&core.core, &trade.unified_symbol, initial)?;
        let current = stops.last().map(|&i| &trade.orders[i]).or_else(|| {
            trade.orders.iter().rev().find(|order| matches_group(order) && order.exchange_id.is_some())
        })
            .and_then(|order| order.trigger_price)
            .unwrap_or(initial).max(initial);
        let price = lift.map_or(current, |candidate| raised_stop(current, candidate, mark));
        let existing = stops.iter().copied().find(|&index| {
            let order = &trade.orders[index];
            order.exchange_id.is_some() && order.trigger_price == Some(price)
                && (order.amount - remaining).abs() < step / 2.0 && order.execution.is_none()
        });
        if price >= mark {
            return Err("该仓位已到止损价，需执行市价保护。".into());
        }
        if existing.is_none() {
            let replacement = trade.orders.len();
            self.place_spike_stop(core, trade, entry_index, trend, remaining, price).await?;
            let order = &trade.orders[replacement];
            if order.spike_stop_triggered() {
                self.on_spike_stop_trigger(core, trade, replacement).await?;
                return Ok((None, false));
            }
            if !working(order, Some(STOP_LOSS)) || order.exchange_id.is_none() {
                return Err("新止损单尚未确认，保留原单。".into());
            }
            for index in stops {
                if !self.retire_spike_stop(core, trade, index).await? {
                    return Ok((None, false));
                }
            }
        }
        Ok((Some(price), !stopped))
    }

    async fn place_spike_stop(
        &self, core: &mut TradingClient, trade: &mut Trade, entry_index: usize, trend: bool,
        quantity: f64, price: f64,
    ) -> TradeResult<()> {
        let params = json!({"stopLossPrice":price,"positionSide":trade.side.position_side(),
            "workingType":"MARK_PRICE","closePosition":false});
        self.submit_exit(core, trade, STOP_LOSS, trade.side.exit(), quantity, price,
            params, Some(entry_index), trend).await
    }
}

impl Trade {
    fn finish_spike_lift(&mut self, target: f64, step: f64) {
        let mut active = 0;
        let mut protected = 0;
        let mut pending = false;
        for index in 0..self.orders.len() {
            let remaining = floor_to_step(self.spike_remaining(index, false).max(0.0), step);
            if remaining == 0.0 { continue; }
            active += 1;
            let mut stops = self.orders.iter().filter(|stop| {
                stop.entry_index == Some(index) && !stop.spike_trend_stop && working(stop, Some(STOP_LOSS))
            });
            let Some(stop) = stops.next() else { continue; };
            if stops.next().is_some() || stop.exchange_id.is_none() {
                pending = true;
            } else if stop.trigger_price == Some(target) && (stop.amount - remaining).abs() < step / 2.0
                && !stop.spike_stop_triggered()
            {
                protected += 1;
            }
        }
        let Some(trailing) = self.spike_trailing.as_mut() else { return; };
        if active > 0 && active == protected {
            trailing.level = trailing.level.saturating_add(1);
            trailing.pending_stop = None;
            self.stop_loss = Some(target);
        } else if protected == 0 && !pending {
            trailing.pending_stop = None;
        }
    }

    fn spike_remaining(&self, entry_index: usize, trend: bool) -> f64 {
        let entry = &self.orders[entry_index];
        let Some(execution) = entry.execution.as_ref().filter(|_| entry.spike_exit.is_some()) else {
            return 0.0;
        };
        let trend_quantity = entry.spike_split.map_or(0.0, |split| split.trend);
        let assigned = if trend { trend_quantity } else { execution.filled - trend_quantity };
        let exited: f64 = self.orders
            .iter()
            .filter(|order| order.entry_index == Some(entry_index) && order.spike_trend_stop == trend)
            .map(super::TradeOrder::filled_amount)
            .sum();
        assigned - exited
    }

    pub(super) fn spike_stops_cover_remaining(&self) -> bool {
        self.orders
            .iter()
            .enumerate()
            .filter(|(_, order)| order.spike_exit.is_some() && order.execution.is_some())
            .all(|(index, _)| self.spike_stop_covers_batch(index, false))
    }

    // Only emergency-close decisions can rely on an oversized old stop or
    // overlapping stops. Never allow an increase on this weaker condition.
    pub(super) fn spike_has_fallback(&self, only_entry: Option<usize>) -> bool {
        if let Some(index) = only_entry {
            return self.spike_stop_covers_batch(index, true);
        }
        self.orders.iter().enumerate()
            .filter(|(_, order)| order.spike_exit.is_some() && order.execution.is_some())
            .all(|(index, _)| self.spike_stop_covers_batch(index, true))
    }

    fn spike_stop_covers_batch(&self, index: usize, fallback: bool) -> bool {
        let Some(execution) = self.orders.get(index).and_then(|order| order.execution.as_ref()) else {
            return false;
        };
        let tolerance = execution.filled * 1e-8;
        [false, true].into_iter().all(|trend| {
            let remaining = self.spike_remaining(index, trend);
            let mut stops = self.orders.iter().filter(|order| {
                order.entry_index == Some(index) && order.spike_trend_stop == trend
                    && working(order, Some(STOP_LOSS))
            });
            if fallback && remaining > tolerance {
                return stops.any(|stop| stop.exchange_id.is_some() && !stop.spike_stop_triggered()
                    && stop.amount + tolerance >= remaining);
            }
            match (stops.next(), stops.next()) {
                (None, None) => remaining.abs() <= tolerance,
                (Some(stop), None) => remaining > tolerance && (stop.amount - remaining).abs() <= tolerance
                    && stop.exchange_id.is_some() && !stop.spike_stop_triggered(),
                _ => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_window_does_not_raise_the_stop_on_a_pullback_below_the_new_threshold() {
        use crate::strategy::{PriceWindow, Rule, Sample};
        let mut window = PriceWindow::default();
        let rule = Rule::default();
        window.observe(Sample { time: 1_000, price: 100.0 }, rule);
        let first = window.observe(Sample { time: 2_000, price: 105.0 }, rule).unwrap();
        let mut trailing = SpikeTrailing::new(first, rule.observation);
        trailing.level = 2;
        let trigger = trailing.trigger().unwrap();
        assert!((trigger - 108.15).abs() < 1e-10);
        assert_eq!(WindowPrices { low: 106.5, last: 107.0 }.stop_candidate(trigger), None);
        assert_eq!(WindowPrices { low: 105.8, last: 107.0 }.stop_candidate(trigger), None);
        assert_eq!(WindowPrices { low: 105.8, last: 108.15 }.stop_candidate(trigger), Some(105.8));
        let candidate = WindowPrices { low: 108.2, last: 109.0 }.stop_candidate(trigger).unwrap();
        assert_eq!(raised_stop(105.0, candidate, 108.0), 105.0);
        assert_eq!(raised_stop(105.0, candidate, 109.0), trigger);
    }

    #[test]
    fn a_stop_candidate_distinguishes_holding_above_recovery_and_failure() {
        for (low, last, threshold, expected) in [
            (105.1, 105.3, 105.0, Some(105.0)),
            (104.6, 105.1, 105.0, Some(104.6)),
            (104.6, 105.0, 105.0, Some(104.6)),
            (105.0, 105.3, 105.0, None),
            (105.1, 105.3, 110.0, None),
            (109.1, 109.1, 110.0, None),
            (110.2, 111.1, 110.0, Some(110.0)),
        ] {
            assert_eq!(WindowPrices { low, last }.stop_candidate(threshold), expected);
        }
    }

    #[tokio::test]
    async fn stop_windows_page_by_trade_id_and_ignore_trades_after_the_end() {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;

        let app = Router::new().route("/aggTrades", get(|Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(query["limit"], "1000");
            if let Some(from) = query.get("fromId") {
                assert_eq!(from, "1001");
                Json(vec![json!({"a":1001,"T":30000,"p":"104.6"}),
                    json!({"a":1002,"T":31000,"p":"105.1"}),json!({"a":1003,"T":31001,"p":"50"})])
            } else {
                assert_eq!(query["startTime"], "1001");
                assert_eq!(query["endTime"], "31000");
                Json((1..=1000).map(|id| json!({"a":id,"T":2000,"p":"105.5"})).collect())
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let binance = Binance::with_test_rest_endpoint(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(window_prices(&binance, "BTCUSDT", 31_000).await.unwrap(), Some(WindowPrices { low: 104.6, last: 105.1 }));
        server.abort();
    }

    #[test]
    fn upgrade_uses_the_new_initial_stop_if_it_is_higher_and_below_mark() {
        assert_eq!(raised_stop(98.0, 101.92, 104.0), 101.92);
        assert_eq!(raised_stop(101.92, 102.90, 105.0), 102.90);
        assert_eq!(raised_stop(101.92, 100.0, 103.0), 101.92);
        assert_eq!(raised_stop(101.92, 105.84, 105.84), 101.92);
    }

    #[test]
    fn take_profit_splits_only_when_both_parts_meet_contract_minimums() {
        let market = json!({"precision":{"amount":0.01},"limits":{"cost":{"min":5}},"info":{"filters":[
            {"filterType":"LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"100"},
            {"filterType":"MARKET_LOT_SIZE","stepSize":"0.01","minQty":"0.01"}
        ]}});
        assert_eq!(split_take_profit(&market, 0.25, 105.0, 100.0, 0.3), Some(0.07));
        assert_eq!(split_take_profit(&market, 0.10, 105.0, 100.0, 0.3), None);
        assert_eq!(split_take_profit(&market, 0.25, 105.0, 100.0, 0.5), Some(0.12));
    }

    #[test]
    fn mark_trailing_uses_closed_prices_and_recovers_after_a_gap() {
        let candle = |start: i64, high, close| {
            json!([start,"100",high,"95",close,"0",start+59_999]).as_array().unwrap().clone()
        };
        let initial = SpikeTrend::new(61_345, 5.0);
        assert_eq!(initial.due_end(120_999), None);
        assert_eq!(initial.due_end(121_000), Some(120_000));
        let rising = initial.with_page(180_000, &[
            candle(60_000, "125", "105"), candle(120_000, "115", "110"),
        ]).unwrap();
        assert_eq!(rising.highest_close, Some(110.0));
        assert_eq!(rising.candidate(), Some(104.5));
        assert!(rising.with_page(300_000, &[candle(240_000, "125", "115")]).is_err());
        let restored: SpikeTrend = serde_json::from_value(serde_json::to_value(rising).unwrap()).unwrap();
        let lower = restored.with_page(240_000, &[candle(180_000, "121", "107")]).unwrap();
        assert_eq!(lower.candidate(), Some(104.5));
        let higher = lower.with_page(300_000, &[candle(240_000, "125", "120")]).unwrap();
        assert_eq!(higher.candidate(), Some(114.0));
    }

    #[test]
    fn split_handles_quantity_steps_and_minimum_notional() {
        let market = json!({"precision":{"amount":0.01},"limits":{"cost":{"min":5}},"info":{"filters":[
            {"filterType":"LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"100"},
            {"filterType":"MARKET_LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"100"}
        ]}});
        assert_eq!(split_spike_batch(&market, 1.03, 105.0, 100.0), SpikeSplit { take_profit: 0.20, trend: 0.41 });
        assert_eq!(split_spike_batch(&market, 0.20, 105.0, 100.0), SpikeSplit { take_profit: 0.0, trend: 0.08 });
        assert_eq!(split_spike_batch(&market, 0.10, 105.0, 100.0), SpikeSplit::default());
    }

    #[tokio::test]
    async fn split_exit_orders_keep_the_trend_stop_independent_of_profit_fills() {
        use crate::store::Store;
        use axum::{extract::Request, http::Method, Json, Router};
        use ccxt_pro::exchange_generated::ExchangeBase;
        use std::sync::{Arc, Mutex};
        use super::super::{order_record, AccountConfig, Execution, Settings};

        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let app = Router::new().fallback(move |request: Request| {
            let log = Arc::clone(&log);
            async move {
                let method = request.method().clone();
                let uri = request.uri().clone();
                let body = axum::body::to_bytes(request.into_body(), 8192).await.unwrap();
                let body = std::str::from_utf8(&body).unwrap();
                let response = match (method, uri.path()) {
                    (Method::GET, "/time") => json!({"serverTime":crate::clock::system_time_ms()}),
                    (Method::GET, "/premiumIndex") => json!({"markPrice":"120"}),
                    (Method::POST, "/algoOrder") => {
                        let field = |key: &str| body.split('&').filter_map(|part| part.split_once('='))
                            .find(|&(name, _)| name == key).unwrap().1.to_owned();
                        let (qty, price) = (field("quantity"), field("triggerPrice"));
                        assert_eq!(field("workingType"), "MARK_PRICE");
                        let mut log = log.lock().unwrap();
                        log.push(format!("stop {qty} @ {price}"));
                        json!({"algoId":100 + log.len(),"algoStatus":"NEW","symbol":"BTCUSDT","side":"SELL",
                            "positionSide":"LONG","orderType":"STOP_MARKET","quantity":qty,"triggerPrice":price})
                    }
                    (Method::DELETE, "/algoOrder") => {
                        let params = uri.query().filter(|query| query.contains("algoId=")).unwrap_or(body);
                        let id = params.split('&').find_map(|part| part.strip_prefix("algoId=")).unwrap();
                        log.lock().unwrap().push(format!("cancel {id}"));
                        json!({"code":"200"})
                    }
                    (Method::POST, "/order") => {
                        assert!(body.split('&').any(|field| field == "quantity=2"));
                        assert!(body.split('&').any(|field| field == "price=104"));
                        log.lock().unwrap().push("profit 2 @ 104".into());
                        json!({"orderId":601,"status":"NEW","origQty":"2","executedQty":"0","symbol":"BTCUSDT",
                            "side":"SELL","positionSide":"LONG","type":"LIMIT","price":"104"})
                    }
                    (method, path) => panic!("unexpected exchange request: {method} {path}"),
                };
                Json(response)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: AccountConfig =
            serde_json::from_value(json!({"mode":"demo","apiKey":"test","secret":"test"})).unwrap();
        let trader = Trader::new(
            Settings::from_account(&config), Arc::new(Store::open_memory().unwrap()), Arc::new(Binance::new()),
        );
        let account = trader.account.read().await;
        let mut core = account.exchange.as_ref().unwrap().lock().await;
        core.core.urls = ExchangeValue::from_json(&json!({"api":{"fapiPrivate":url,"fapiPublic":url}}));
        ExchangeBase::set_markets(&mut core.core, ExchangeValue::from_json(&json!([{
            "id":"BTCUSDT","symbol":"BTC/USDT:USDT","base":"BTC","quote":"USDT","settle":"USDT",
            "type":"swap","swap":true,"linear":true,"contract":true,
            "precision":{"price":0.01,"amount":0.1},"limits":{"cost":{"min":5}},
            "info":{"orderTypes":["LIMIT","STOP_MARKET"],"filters":[
                {"filterType":"LOT_SIZE","stepSize":"0.1","minQty":"0.1","maxQty":"100"},
                {"filterType":"MARKET_LOT_SIZE","stepSize":"0.1","minQty":"0.1","maxQty":"100"}
            ]}
        }])), &[]);
        let mut trade: Trade = serde_json::from_value(json!({
            "id":"split","strategy":{"id":"market-spike","name":"Market Spike"},"mode":"demo",
            "symbol":"BTCUSDT","unifiedSymbol":"BTC/USDT:USDT","side":"long","hedged":true,
            "amount":10,"notional":1000,"entryPrice":100,"leverage":1,"stopLossPercent":2,
            "takeProfitPercent":4,"status":"open","openedAt":1000,"note":"","orders":[]
        })).unwrap();
        trade.spike_trend = Some(SpikeTrend::new(1000, 5.0));
        let mut entry = order_record("entry", "buy", 10.0, None, &Value::Null, "filled");
        entry.spike_exit = Some(SpikeExitPlan { level: 1, trigger_time: 1000, stop: 98.0, target: 104.0 });
        entry.execution = Some(Execution { filled: 10.0, quote: 1000.0 });
        trade.orders.push(entry);
        trader.sync_spike_exits(&mut core, &mut trade, None).await.unwrap();
        assert!(trade.spike_stops_cover_remaining());
        assert_eq!(trade.orders[0].spike_split, Some(SpikeSplit { take_profit: 2.0, trend: 4.0 }));
        trade.orders[3].reported_filled = Some(1.0);
        trader.sync_spike_exits(&mut core, &mut trade, Some(0)).await.unwrap();
        assert_eq!(trade.spike_remaining(0, false), 5.0);
        assert_eq!(trade.spike_remaining(0, true), 4.0);
        assert!(trade.spike_stops_cover_remaining());

        trade.spike_trend.as_mut().unwrap().highest_close = Some(120.0);
        trader.sync_spike_exits(&mut core, &mut trade, None).await.unwrap();
        assert_eq!(trade.stop_loss, Some(98.0));
        assert_eq!(trade.orders[5].trigger_price, Some(114.0));
        assert!(trade.orders[5].spike_trend_stop);
        trade.orders[5].status = "triggered".into();
        trade.orders[5].execution = Some(Execution { filled: 4.0, quote: 456.0 });
        trader.sync_spike_exits(&mut core, &mut trade, None).await.unwrap();
        assert!(trade.spike_stops_cover_remaining());
        assert_eq!(trade.orders[3].status, "placed");
        assert_eq!(*requests.lock().unwrap(), [
            "stop 6 @ 98", "stop 4 @ 98", "profit 2 @ 104", "stop 5 @ 98", "cancel 101",
            "stop 4 @ 114", "cancel 102",
        ]);
        server.abort();
    }

    #[test]
    fn partial_take_profit_reduces_only_the_corresponding_stop_quantity() {
        let mut trade: Trade = serde_json::from_value(json!({
            "id":"test","strategy":{"id":"market-spike","name":"Market Spike"},"mode":"demo",
            "symbol":"BTCUSDT","unifiedSymbol":"BTC/USDT:USDT","side":"long","hedged":true,
            "amount":20,"notional":2040,"entryPrice":102,"leverage":1,"stopLossPercent":1,
            "takeProfitPercent":1,"deadline":10000,"status":"open","openedAt":1000,"note":"","orders":[]
        })).unwrap();
        for (index, level) in [1, 2].into_iter().enumerate() {
            let mut entry =
                super::super::order_record("entry", "buy", 10.0, None, &Value::Null, "filled");
            entry.spike_exit = Some(SpikeExitPlan {
                level,
                trigger_time: 1000,
                stop: 98.0,
                target: 106.0,
            });
            entry.execution = Some(super::super::Execution {
                filled: 10.0,
                quote: 1000.0,
            });
            trade.orders.push(entry);
            let mut stop = super::super::order_record(
                STOP_LOSS,
                "sell",
                10.0,
                Some(98.0),
                &Value::Null,
                "placed",
            );
            stop.entry_index = Some(index * 2);
            stop.exchange_id = Some(level.to_string());
            trade.orders.push(stop);
        }
        assert!(trade.spike_stops_cover_remaining());
        let mut limit =
            super::super::order_record(LIMIT_EXIT, "sell", 3.0, None, &Value::Null, "placed");
        limit.entry_index = Some(0);
        limit.reported_filled = Some(2.0);
        limit.execution = Some(super::super::Execution {
            filled: 1.0,
            quote: 106.0,
        });
        trade.orders.push(limit);
        assert_eq!(trade.spike_remaining(0, false), 8.0);
        assert_eq!(trade.spike_remaining(2, false), 10.0);
        assert!(!trade.spike_stops_cover_remaining());
        trade.orders[1].amount = 8.0;
        assert!(trade.spike_stops_cover_remaining());
        trade.orders[4].reported_filled = Some(3.0);
        assert_eq!(trade.spike_remaining(0, false), 7.0);
        assert_eq!(trade.spike_remaining(2, false), 10.0);
        assert!(!trade.spike_stops_cover_remaining());
        trade.orders[1].amount = 7.0;
        assert!(trade.spike_stops_cover_remaining());

        let alert = json!({"time":1000,"price":105,"originalReference":100,"threshold":5,"level":1});
        let mut trailing = SpikeTrailing::from_first_alert(&alert, 5.0).unwrap();
        trailing.pending_stop = Some(105.0);
        trade.spike_trailing = Some(trailing);
        trade.finish_spike_lift(105.0, 0.1);
        assert_eq!(trade.spike_trailing.unwrap().level, 1);
        trade.spike_trailing = Some(trailing);
        trade.orders[1].trigger_price = Some(105.0);
        trade.finish_spike_lift(105.0, 0.1);
        assert_eq!(trade.spike_trailing.unwrap().pending_stop, Some(105.0));
        trade.orders[3].trigger_price = Some(105.0);
        let mut old = trade.orders[1].clone();
        old.trigger_price = Some(98.0);
        old.exchange_id = Some("old".into());
        trade.orders.push(old);
        trade.finish_spike_lift(105.0, 0.1);
        assert_eq!(trade.spike_trailing.unwrap().level, 1);
        assert_eq!(trade.spike_trailing.unwrap().pending_stop, Some(105.0));
        trade.orders.last_mut().unwrap().status = "canceled".into();
        trade.finish_spike_lift(105.0, 0.1);
        assert_eq!(trade.spike_trailing.unwrap().level, 2);
        assert_eq!(trade.stop_loss, Some(105.0));
    }
}
