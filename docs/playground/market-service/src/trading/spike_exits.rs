use serde_json::{json, Value};

use super::add_entry::owns_position;
use super::exit_orders::{normalized_price, working, LIMIT_EXIT, STOP_LOSS};
use super::{
    entry_market, mark_price, now_ms, number, trade_position, BinanceusdmCore, ExchangeValue,
    SpikeExitPlan, Trade, TradeResult, Trader,
};

const TAKE_PROFIT_SHARE: f64 = 0.30;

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

fn round_stop(core: &BinanceusdmCore, symbol: &str, price: f64) -> TradeResult<f64> {
    let market = ccxt_pro::get_value(&core.markets, &ExchangeValue::from(symbol)).to_json();
    let tick = number(&market["precision"]["price"])
        .filter(|tick| *tick > 0.0)
        .ok_or("无法读取合约价格步长。")?;
    normalized_price(core, symbol, floor_to_step(price, tick))
}

fn floor_to_step(value: f64, step: f64) -> f64 {
    let units = value / step;
    let rounded = (units + f64::EPSILON * units.abs().max(1.0) * 4.0).floor() * step;
    let decimals = step
        .to_string()
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len());
    format!("{rounded:.decimals$}").parse().unwrap_or(rounded)
}

fn split_take_profit(market: &Value, filled: f64, target: f64, price: f64) -> Option<f64> {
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
        filled * TAKE_PROFIT_SHARE,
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
    pub(crate) async fn spike_trade_id(&self, round_id: &str) -> TradeResult<Option<String>> {
        let account = self.account.read().await;
        let rows = self
            .store
            .active_trades()
            .map_err(|_| "无法读取进行中的交易。")?;
        Ok(rows.into_iter().find_map(|row| {
            (row["roundId"] == round_id
                && row["mode"] == json!(account.settings.mode)
                && row["status"] == "open"
                && row["lastSpikeLevel"].is_number()
                && account.matches_key(row["accountFingerprint"].as_str()))
            .then(|| row["id"].as_str().map(str::to_owned))
            .flatten()
        }))
    }

    pub(crate) async fn raise_spike_stops(
        &self,
        round_id: &str,
        plan: SpikeExitPlan,
    ) -> TradeResult<()> {
        let _operation = self.operations.lock().await;
        let Some(id) = self.spike_trade_id(round_id).await? else {
            return Ok(());
        };
        let account = self.account.read().await;
        let Some(exchange) = &account.exchange else {
            return Ok(());
        };
        let _lease = self.begin_trade_operation(&id)?;
        let mut trade = self.load(&id)?;
        if trade
            .last_spike_level
            .is_none_or(|level| level > plan.level)
            || now_ms() >= trade.deadline
        {
            return Ok(());
        }
        trade.last_spike_level = Some(plan.level);
        trade.latest_spike_protection = Some(plan);
        self.save(&trade)?;
        if trade.pending_increase().is_some() {
            return Ok(());
        }
        let mut core = exchange.lock().await;
        self.refresh_pending_exits(&mut core, &mut trade).await;
        if owns_position(&trade, trade_position(&mut core, &trade).await?) {
            self.sync_spike_exits(&mut core, &mut trade, Some(plan), None)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn cancel_spike_profit(
        &self,
        core: &mut BinanceusdmCore,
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
        core: &mut BinanceusdmCore,
        trade: &mut Trade,
        lift: Option<SpikeExitPlan>,
        only_entry: Option<usize>,
    ) -> TradeResult<()> {
        if now_ms() >= trade.deadline {
            self.close_locked(core, trade, "持仓到期，市价平仓").await;
            return Ok(());
        }
        let market = entry_market(core, &trade.unified_symbol).await?;
        let mark = mark_price(core, &trade.symbol).await?;
        let step = number(&market["precision"]["amount"])
            .filter(|step| *step > 0.0)
            .ok_or("无法读取合约数量步长。")?;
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
            let initial = round_stop(core, &trade.unified_symbol, plan.stop)?;
            let current = trade
                .orders
                .iter()
                .rev()
                .find(|order| {
                    matches_batch(order) && order.kind == STOP_LOSS && order.exchange_id.is_some()
                })
                .and_then(|order| order.trigger_price)
                .unwrap_or(initial);
            let price = match lift.filter(|signal| signal.level > plan.level) {
                Some(signal) => raised_stop(
                    current,
                    round_stop(core, &trade.unified_symbol, signal.stop)?,
                    mark,
                ),
                None => current,
            };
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
            let target = normalized_price(core, &trade.unified_symbol, plan.target)?;
            let last_limit = trade
                .orders
                .iter()
                .rev()
                .find(|order| matches_batch(order) && order.kind == LIMIT_EXIT);
            let should_place = last_limit
                .is_none_or(|order| order.status == "failed" && now_ms() - order.time >= 10_000);
            if !stopped && target > execution.average() && should_place {
                if let Some(amount) = split_take_profit(&market, execution.filled, target, mark)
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
        if lift.is_some() {
            trade.latest_spike_protection = None;
        }
        trade.pending_limit_exit_percent = None;
        self.save(trade)
    }
}

impl Trade {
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
            .filter_map(|(index, order)| {
                order
                    .spike_exit
                    .and(order.execution.as_ref())
                    .map(|execution| (index, execution.filled))
            })
            .all(|(index, amount)| {
                let remaining = amount - self.spike_exited(index);
                let mut stops = self.orders.iter().filter(|order| {
                    order.entry_index == Some(index)
                        && working(order, Some(STOP_LOSS))
                        && order.exchange_id.is_some()
                        && order.execution.is_none()
                });
                if remaining.abs() <= amount * 1e-8 {
                    stops.next().is_none()
                } else {
                    stops
                        .next()
                        .is_some_and(|stop| (stop.amount - remaining).abs() <= amount * 1e-8)
                        && stops.next().is_none()
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(split_take_profit(&market, 0.25, 105.0, 100.0), Some(0.07));
        assert_eq!(split_take_profit(&market, 0.10, 105.0, 100.0), None);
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
    }
}
