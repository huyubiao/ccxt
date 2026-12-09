use std::time::Duration;

use futures::{stream, StreamExt};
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

const TAKE_PROFIT_SHARE: f64 = 0.30;
const AGGREGATE_PAGE_SIZE: usize = 1_000;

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
    while !*stop.borrow() {
        trader.check_spike_windows().await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            _ = stop.changed() => {},
        }
    }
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

fn raised_stop(current: f64, candidate: f64, mark: f64) -> f64 {
    if candidate > current && candidate < mark {
        candidate
    } else {
        current
    }
}

impl Trader {
    async fn check_spike_windows(&self) {
        let Ok(active) = self.store.active_trades() else { return; };
        let now = now_ms();
        let due = active.into_iter().filter(|row| row["status"] == "open" && row["strategy"]["id"] == super::MARKET_SPIKE_ID)
            .filter_map(|row| serde_json::from_value::<Trade>(row).ok())
            .filter_map(|trade| {
                let trailing = self.spike_window_state(&trade)?;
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
        let _operation = self.operations.lock().await;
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
        let position_side = trade.side.position_side();
        let side = trade.side.exit();
        if trade.orders.iter().enumerate().any(|(index, order)| {
            order.spike_exit.is_some()
                && order.execution.as_ref().is_some_and(|execution| {
                    trade.spike_exited(index) - execution.filled >= step / 2.0
                })
        }) {
            return Err("有一批实际平仓数量超过原成交数量，需核对剩余仓位。".into());
        }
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
            let matches_batch = |order: &super::TradeOrder| order.entry_index == Some(entry_index);
            let stops: Vec<_> = trade
                .orders
                .iter()
                .enumerate()
                .filter(|(_, order)| matches_batch(order) && working(order, Some(STOP_LOSS)))
                .map(|(index, _)| index)
                .collect();
            for &index in &stops {
                if trade.orders[index].exchange_id.is_none() {
                    self.sync_exit(core, trade, index, false).await?;
                }
            }
            let stops: Vec<_> = stops
                .into_iter()
                .filter(|&index| working(&trade.orders[index], None))
                .collect();
            let stopped = trade.orders.iter().any(|order| {
                matches_batch(order) && order.kind == STOP_LOSS && order.spike_stop_triggered()
            });
            let at_stop = stops.iter().any(|&index| {
                trade.orders[index]
                    .trigger_price
                    .is_some_and(|price| (mark - price) * trade.side.sign() <= 0.0)
            });
            let remaining_quantity = |trade: &Trade| {
                floor_to_step((execution.filled - trade.spike_exited(entry_index)).max(0.0), step)
            };
            if stopped || at_stop || remaining_quantity(trade) == 0.0 {
                self.cancel_spike_profit(core, trade, entry_index).await?;
            }
            // Once the exchange is executing the stop, let its child finish before replacing it.
            if at_stop || stops.iter().any(|&index| trade.orders[index].spike_stop_triggered()) {
                continue;
            }
            let remaining = remaining_quantity(trade);
            if remaining == 0.0 {
                for index in stops {
                    self.sync_exit(core, trade, index, true).await?;
                }
                continue;
            }
            let initial = round_stop(&core.core, &trade.unified_symbol, plan.stop)?;
            let current = trade
                .orders
                .iter()
                .rev()
                .find(|order| {
                    matches_batch(order) && order.kind == STOP_LOSS && order.exchange_id.is_some()
                })
                .and_then(|order| order.trigger_price)
                .unwrap_or(initial);
            let price = lift.map_or(current, |candidate| raised_stop(current, candidate, mark));
            let existing = stops.iter().copied().find(|&index| {
                let order = &trade.orders[index];
                order.exchange_id.is_some()
                    && order.trigger_price == Some(price)
                    && (order.amount - remaining).abs() < step / 2.0
                    && order.execution.is_none()
            });
            if existing.is_none() {
                for &index in &stops {
                    if trade.orders[index].amount > remaining + step / 2.0 {
                        self.sync_exit(core, trade, index, true).await?;
                        if trade.orders[index].spike_stop_triggered() {
                            self.cancel_spike_profit(core, trade, entry_index).await?;
                            return Err("更新止损数量时原止损已触发，需重新核对仓位。".into());
                        }
                    }
                }
                if price >= mark {
                    return Err("剩余仓位已到止损价，需执行市价保护。".into());
                }
                let params = json!({"stopLossPrice":price,"positionSide":position_side,"workingType":"MARK_PRICE","closePosition":false});
                if let Err(error) = self
                    .submit_exit(
                        core,
                        trade,
                        STOP_LOSS,
                        side,
                        remaining,
                        price,
                        params,
                        Some(entry_index),
                    )
                    .await
                {
                    let protected = stops.iter().any(|&index| {
                        let order = &trade.orders[index];
                        working(order, None)
                            && order.exchange_id.is_some()
                            && (order.amount - remaining).abs() < step / 2.0
                    });
                    if protected && price > current {
                        trade.error = Some(format!("上移止损失败，继续使用原止损：{error}"));
                        self.save(trade)?;
                        continue;
                    }
                    return Err(error);
                }
                trade.stop_loss = Some(price);
            }
            for index in stops.into_iter().filter(|index| Some(*index) != existing) {
                if working(&trade.orders[index], None) {
                    self.sync_exit(core, trade, index, true).await?;
                }
            }
            let target = if fill_based_target {
                align_price(&core.core, &trade.unified_symbol, profit_price, true)?
            } else {
                normalized_price(&core.core, &trade.unified_symbol, profit_price)?
            };
            let last_limit = trade
                .orders
                .iter()
                .rev()
                .find(|order| matches_batch(order) && order.kind == LIMIT_EXIT);
            let should_place = last_limit
                .is_none_or(|order| order.status == "failed" && now_ms() - order.time >= 10_000);
            if !stopped && target > execution.average() && should_place {
                if let Some(amount) = split_take_profit(&market, execution.filled, target, mark, TAKE_PROFIT_SHARE)
                    .filter(|amount| *amount <= remaining)
                {
                    let params = json!({"positionSide":position_side,"timeInForce":"GTC"});
                    match self
                        .submit_exit(
                            core,
                            trade,
                            LIMIT_EXIT,
                            side,
                            amount,
                            target,
                            params,
                            Some(entry_index),
                        )
                        .await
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
}

impl Trade {
    fn finish_spike_lift(&mut self, target: f64, step: f64) {
        let mut active = 0;
        let mut protected = 0;
        let mut pending = false;
        for (index, order) in self.orders.iter().enumerate() {
            let Some(execution) = order.execution.as_ref().filter(|_| order.spike_exit.is_some()) else { continue; };
            let remaining = floor_to_step((execution.filled - self.spike_exited(index)).max(0.0), step);
            if remaining == 0.0 { continue; }
            active += 1;
            for stop in self.orders.iter().filter(|stop| {
                stop.entry_index == Some(index) && working(stop, Some(STOP_LOSS))
                    && stop.trigger_price == Some(target) && (stop.amount - remaining).abs() < step / 2.0
                    && !stop.spike_stop_triggered()
            }) {
                if stop.exchange_id.is_some() {
                    protected += 1;
                    break;
                }
                pending = true;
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

    fn spike_exited(&self, entry_index: usize) -> f64 {
        self.orders
            .iter()
            .filter(|order| order.entry_index == Some(entry_index))
            .map(super::TradeOrder::filled_amount)
            .sum()
    }

    pub(super) fn spike_stops_cover_remaining(&self) -> bool {
        self.orders
            .iter()
            .enumerate()
            .filter(|(_, order)| order.spike_exit.is_some() && order.execution.is_some())
            .all(|(index, _)| self.spike_stop_covers_batch(index))
    }

    pub(super) fn spike_stop_covers_batch(&self, index: usize) -> bool {
        let Some(execution) = self.orders.get(index).and_then(|order| order.execution.as_ref()) else {
            return false;
        };
        let remaining = execution.filled - self.spike_exited(index);
        let mut stops = self.orders.iter().filter(|order| {
            order.entry_index == Some(index)
                && working(order, Some(STOP_LOSS))
                && order.exchange_id.is_some()
                && order.execution.is_none()
        });
        if remaining.abs() <= execution.filled * 1e-8 {
            stops.next().is_none()
        } else {
            stops.next().is_some_and(|stop| (stop.amount - remaining).abs() <= execution.filled * 1e-8)
                && stops.next().is_none()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(trade.spike_exited(0), 2.0);
        assert_eq!(trade.spike_exited(2), 0.0);
        assert!(!trade.spike_stops_cover_remaining());
        trade.orders[1].amount = 8.0;
        assert!(trade.spike_stops_cover_remaining());
        trade.orders[4].reported_filled = Some(3.0);
        assert_eq!(trade.spike_exited(0), 3.0);
        assert_eq!(trade.spike_exited(2), 0.0);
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
        trade.finish_spike_lift(105.0, 0.1);
        assert_eq!(trade.spike_trailing.unwrap().level, 2);
        assert_eq!(trade.stop_loss, Some(105.0));
    }
}
