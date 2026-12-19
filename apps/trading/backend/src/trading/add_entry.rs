use ccxt_pro::{precise, Value as ExchangeValue};
use serde_json::{json, Value};

use super::{
    binance_execution, ioc_unfilled, order_id, readable, signed, Execution, Trade, TradeResult, Trader,
    TradingClient, ENTRY_RECOVERY_GRACE_MS, LIMIT_EXIT,
};
use crate::now_ms;

// Existing trades can still have an unresolved second IOC from the previous strategy.
const ADD_ENTRY: &str = "add-entry";

impl Trade {
    pub(super) fn strategy_remaining(&self) -> f64 {
        let remaining = expected_position(self);
        // Subtracting several fractional fills can leave a sub-step residue.
        if remaining <= self.amount * f64::EPSILON * 8.0 {
            0.0
        } else {
            remaining
        }
    }

    pub(super) fn pending_increase(&self) -> Option<usize> {
        self.orders
            .iter()
            .position(|order| order.kind == ADD_ENTRY && order.status == "placed")
    }

    fn record_increase(&mut self, index: usize, execution: Execution) {
        self.amount = precise::string_add(&self.amount.to_string(), &execution.filled.to_string())
            .and_then(|amount| amount.parse().ok())
            .unwrap_or(self.amount + execution.filled);
        self.notional += execution.quote;
        self.entry_price = Some(self.notional / self.amount);
        self.verify_increase_protection = true;
        let order = &mut self.orders[index];
        order.average = Some(execution.average());
        order.execution = Some(execution);
        order.status = "filled".into();
        order.error = None;
    }
}

impl Trader {
    pub(super) async fn reconcile_round_increase(
        &self,
        core: &mut TradingClient,
        trade: &mut Trade,
    ) -> TradeResult<()> {
        let Some(index) = trade.pending_increase() else {
            return self.verify_round_increase(core, trade).await;
        };
        let order = &trade.orders[index];
        let client_id = order
            .client_order_id
            .as_deref()
            .ok_or("待核对的补仓缺少订单标识。")?;
        let args = [ExchangeValue::from_json(
            &json!({"symbol":trade.symbol,"origClientOrderId":client_id}),
        )];
        let result = core.signed(&args, |core, args| Box::pin(core.fapi_private_get_order(args))).await;
        match result {
            Ok(response) => {
                let response = response.to_json();
                if response["symbol"] != trade.symbol.as_str()
                    || response["positionSide"] != trade.side.position_side()
                    || !response["side"]
                        .as_str()
                        .is_some_and(|side| side.eq_ignore_ascii_case(&order.side))
                {
                    return Err("币安返回的补仓订单与记录不一致。".into());
                }
                trade.orders[index].exchange_id = order_id(&response["orderId"]);
                if let Some(execution) = binance_execution(&response) {
                    trade.record_increase(index, execution);
                } else if ioc_unfilled(&response) {
                    trade.orders[index].status = "canceled".into();
                    trade.orders[index].error = None;
                } else {
                    return Err("补仓成交待币安核对。".into());
                }
            }
            Err(error)
                if error.is("OrderNotFound")
                    && now_ms() - order.time >= ENTRY_RECOVERY_GRACE_MS =>
            {
                trade.orders[index].status = "failed".into();
                trade.orders[index].error = Some("币安没有查到该笔补仓。".into());
            }
            Err(error) => return Err(format!("补仓结果待币安核对：{}", readable(&error))),
        }
        self.save(trade)?;
        self.verify_round_increase(core, trade).await?;
        self.invalidate_balance().await;
        Ok(())
    }

    async fn verify_round_increase(
        &self,
        core: &mut TradingClient,
        trade: &mut Trade,
    ) -> TradeResult<()> {
        if !trade.verify_increase_protection {
            return Ok(());
        }
        if trade.last_spike_level.is_some() {
            let entry_index = trade.orders.iter().rposition(|order| {
                order.kind == ADD_ENTRY && order.spike_exit.is_some() && order.execution.is_some()
            });
            let result = self.setup_spike_exits(core, trade, entry_index).await;
            trade.verify_increase_protection = false;
            self.save(trade)?;
            return result;
        }
        if let Err(error) = check_increase_orders(core, trade).await {
            trade.status = "closing".into();
            trade.error = Some(format!("补仓后保护单无法确认：{error}"));
            trade.exit_reason = Some("补仓后保护单无法确认，市价平仓".into());
        }
        trade.verify_increase_protection = false;
        self.save(trade)
    }
}

pub(super) fn expected_position(trade: &Trade) -> f64 {
    // Keep decimal fills exact until the final conversion. A binary subtraction
    // such as 0.3 - 0.1 can otherwise truncate to one step below 0.2 on submit.
    let fills = trade
        .orders
        .iter()
        .filter(|order| !matches!(order.kind.as_str(), "entry" | ADD_ENTRY))
        .map(super::TradeOrder::filled_amount)
        .filter(|&qty| qty > 0.0);
    fills.clone()
        .try_fold(trade.amount.to_string(), |left, qty| precise::string_sub(&left, &qty.to_string()))
        .and_then(|qty| qty.parse().ok())
        .unwrap_or_else(|| trade.amount - fills.sum::<f64>())
}

pub(super) fn owns_position(trade: &Trade, position: f64) -> bool {
    let expected = expected_position(trade);
    position * trade.side.sign() > 0.0 && (expected - position.abs()).abs() <= trade.amount * 1e-8
}

async fn check_increase_orders(core: &mut TradingClient, trade: &Trade) -> TradeResult<()> {
    let query = [ExchangeValue::from_json(&json!({"symbol":trade.symbol}))];
    let regular = signed(core, &query, |core, args| Box::pin(core.fapi_private_get_open_orders(args)))
        .await?
        .to_json();
    let conditional = signed(core, &query, |core, args| Box::pin(core.fapi_private_get_open_algo_orders(args)))
        .await?
        .to_json();
    let side = trade.side.position_side();
    let regular = regular.as_array().ok_or("无法读取未成交订单。")?;
    let conditional = conditional.as_array().ok_or("无法读取未成交条件单。")?;
    let belongs_to_trade = |kind, id: Option<String>| {
        id.is_some_and(|id| {
            trade.orders.iter().any(|order| {
                order.kind == kind
                    && order.status == "placed"
                    && order.exchange_id.as_deref() == Some(id.as_str())
            })
        })
    };
    let same_side = |order: &&Value| order["positionSide"] == side;
    if regular
        .iter()
        .filter(same_side)
        .any(|order| !belongs_to_trade(LIMIT_EXIT, order_id(&order["orderId"])))
    {
        return Err("存在其他同方向未成交订单，跳过补仓。".into());
    }
    let mut protected = [false, false];
    for order in conditional.iter().filter(same_side) {
        let id = order_id(&order["algoId"]);
        if trade.last_spike_level.is_some() {
            if !belongs_to_trade("stop-loss", id) {
                return Err("存在其他同方向条件单，跳过补仓。".into());
            }
            continue;
        }
        if order["closePosition"] != true && order["closePosition"] != "true" {
            return Err("同方向条件单需要覆盖整个仓位才能补仓。".into());
        }
        if belongs_to_trade("stop-loss", id.clone()) {
            protected[0] = true;
        } else if belongs_to_trade("take-profit", id) {
            protected[1] = true;
        } else {
            return Err("存在其他同方向条件单，跳过补仓。".into());
        }
    }
    if trade.last_spike_level.is_some() && trade.orders.iter().any(|order| {
        order.kind == "stop-loss" && order.status == "placed" && !conditional.iter().filter(same_side)
            .any(|live| order_id(&live["algoId"]).as_ref() == order.exchange_id.as_ref() && order.exchange_id.is_some())
    }) {
        return Err("币安未确认本轮已有的止损单，跳过补仓。".into());
    }
    if trade.last_spike_level.is_none() && !protected.into_iter().all(|configured| configured) {
        return Err("止损和止盈条件单需有效，才能补仓。".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{order_record, Side};
    use super::*;

    fn demo_trade() -> Trade {
        serde_json::from_value(json!({
            "id":"test", "strategy":{"id":"market-spike","name":"Market Spike"}, "roundId":"BTCUSDT:1:1000",
            "mode":"demo", "symbol":"BTCUSDT", "unifiedSymbol":"BTC/USDT:USDT", "side":"long", "hedged":true,
            "amount":2.0, "notional":200.0, "leverage":1, "entryPrice":100.0, "stopLoss":99.0, "takeProfit":101.0,
            "stopLossPercent":1.0, "takeProfitPercent":1.0, "deadline":9000, "status":"open", "openedAt":1000,
            "note":"", "orders":[],
        })).unwrap()
    }

    #[tokio::test]
    async fn scored_increase_sizes_at_the_limit_and_protects_only_the_confirmed_fill() {
        run_increase(false).await;
    }

    #[tokio::test]
    async fn pause_committed_during_timestamp_rejection_prevents_a_second_buy() {
        run_increase(true).await;
    }

    async fn run_increase(pause_on_retry: bool) {
        use crate::{
            binance::{Binance, Contract}, candles::{Candle, CandleSource, CandleStore, Interval, HOUR_MS},
            spike_trade::{Evaluation, Evaluator, MarketStateSource}, store::Store, strategy::{Move, Sample},
        };
        use tokio::sync::{watch, Semaphore};
        use axum::{extract::Request, http::Method, Json, Router};
        use ccxt_pro::exchange_generated::ExchangeBase;
        use std::sync::Arc;
        use super::super::{AccountConfig, Settings};

        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(Store::open_memory().unwrap());
        let mut rule = crate::strategy::Rule { enabled: true, ..Default::default() };
        rule.continuation.auto_trade = true;
        rule.continuation.lookback_hours = 1;
        rule.continuation.initial_notional = 50.0;
        rule.continuation.max_round_notional = 60.0;
        rule.observation.up_percent = 1.0;
        store.save_rule(rule).unwrap();
        store.heartbeat("worker", "connected", now_ms()).unwrap();
        let server_store = store.clone();
        let server_attempts = attempts.clone();
        let app = Router::new().fallback(move |request: Request| {
            let db = server_store.clone();
            let buys = server_attempts.clone();
            async move {
                let method = request.method().clone();
                let uri = request.uri().clone();
                let body = axum::body::to_bytes(request.into_body(), 8192).await.unwrap();
                let fields = std::str::from_utf8(&body).unwrap();
                let has = |field| fields.split('&').any(|item| item == field);
                Json(match (method, uri.path()) {
                    (Method::GET, "/time") => json!({"serverTime":crate::clock::system_time_ms()}),
                    (Method::GET, "/premiumIndex") => json!({"markPrice":"105"}),
                    (Method::GET, "/positionSide/dual") => json!({"dualSidePosition":true}),
                    (Method::GET, "/openOrders" | "/openAlgoOrders" | "/positionRisk") => json!([]),
                    (Method::GET, "/ticker/price") => json!({"price":"105"}),
                    (Method::POST, "/leverage") => json!({"leverage":1}),
                    (Method::POST, "/order") if has("side=BUY") => {
                        assert!(fields.split('&').any(|field| field.starts_with("recvWindow=")));
                        if buys.fetch_add(1, Ordering::SeqCst) == 0 && pause_on_retry {
                            let now = now_ms();
                            let pause = json!({"symbol":"BTCUSDT","time":now,
                                "openingOrder":{"status":"drawdown-paused","pausedUntil":now+3_600_000}});
                            assert!(db.confirm("pause", &pause, rule, "worker", 0, now).unwrap());
                            return (axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({"code":-1021,"msg":"Timestamp outside recvWindow"}))).into_response();
                        }
                        assert!(has("type=LIMIT") && has("timeInForce=IOC") && has("quantity=0.56") && has("price=106.05"));
                        json!({"symbol":"BTCUSDT","orderId":1,"status":"EXPIRED","side":"BUY","type":"LIMIT",
                            "positionSide":"LONG","origQty":"0.56","executedQty":"0.30","avgPrice":"105","cumQuote":"31.50"})
                    }
                    (Method::POST, "/algoOrder") => {
                        assert!(has("side=SELL") && (has("quantity=0.18") || has("quantity=0.12")) && has("triggerPrice=98"));
                        json!({"algoId":if has("quantity=0.18") {232} else {233},"algoStatus":"NEW","symbol":"BTCUSDT","side":"SELL",
                            "positionSide":"LONG","orderType":"STOP_MARKET","quantity":if has("quantity=0.18") {"0.18"} else {"0.12"},"triggerPrice":"98"})
                    }
                    (Method::POST, "/order") => {
                        assert!(has("side=SELL") && has("timeInForce=GTC") && has("quantity=0.06") && has("price=106.05"));
                        json!({"symbol":"BTCUSDT","orderId":2,"status":"NEW","side":"SELL","type":"LIMIT",
                            "positionSide":"LONG","origQty":"0.06","executedQty":"0"})
                    }
                    (method, path) => panic!("unexpected request: {method} {path}"),
                }).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: AccountConfig = serde_json::from_value(json!({"mode":"demo","apiKey":"test","secret":"test"})).unwrap();
        let mut settings = Settings::from_account(&config);
        settings.max_notional = 100.0;
        let trader = Trader::new(settings, store.clone(), Arc::new(Binance::new()));
        {
            let account = trader.account.read().await;
            let mut core = account.entry_clients.as_ref().unwrap()[0].lock().await;
            core.core.urls = ExchangeValue::from_json(&json!({"api":{"fapiPrivate":url,"fapiPrivateV3":url,"fapiPublic":url,"fapiPublicV2":url}}));
            ExchangeBase::set_markets(&mut core.core, ExchangeValue::from_json(&json!([{
                "id":"BTCUSDT","symbol":"BTC/USDT:USDT","base":"BTC","quote":"USDT","settle":"USDT",
                "type":"swap","swap":true,"linear":true,"contract":true,"precision":{"price":0.01,"amount":0.01},
                "limits":{"cost":{"min":5}},"info":{"orderTypes":["LIMIT","STOP_MARKET"],"filters":[
                    {"filterType":"LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"100"},
                    {"filterType":"MARKET_LOT_SIZE","stepSize":"0.01","minQty":"0.01","maxQty":"100"}]}
            }])), &[]);
        }
        let trader = Arc::new(trader);
        // No existing trade or openingOrder. Only the higher score may submit a buy.
        for (id, high, points) in [("low", 116.0, 56), ("eligible", 104.0, 100)] {
            let (_stop, stop) = watch::channel(false);
            let candles = Arc::new(CandleStore::open(std::path::Path::new(":memory:")).unwrap());
            let evaluator = Evaluator {
                store: store.clone(), trader: trader.clone(), binance: Arc::new(Binance::new()),
                stop, candles: Some(candles.clone()), slots: Semaphore::new(1),
            };
            let time = now_ms();
            candles.save(&[(Interval::Hour, "BTCUSDT".into(), Candle {
                open_time: time.div_euclid(HOUR_MS) * HOUR_MS - HOUR_MS, open: 100.0, high, low: 100.0, close: 101.0,
            })], time, CandleSource::Rest).unwrap();
            let event = json!({"symbol":"BTCUSDT","roundId":id,"level":1,"time":time,"continuation":{"status":"pending"}});
            assert!(store.confirm(id, &event, rule, "worker", 0, time).unwrap());
            let (publish, _score) = watch::channel(None);
            let (_signal, active) = watch::channel(());
            let evaluation = Evaluation {
                id: id.into(), round_id: id.into(), contract: Contract { id: "BTCUSDT".into(), base: "BTC".into(),
                    quote: "USDT".into(), kind: "swap".into(), onboard_at: 0 },
                trigger_time: time, first_trigger_time: time, rule, owner: "worker".into(), version: 0, level: 1,
                source: MarketStateSource::First { baseline_percent: 5.0, publish },
            };
            let movement = Move {
                level: 1, previous: 98.0, original_reference: 98.0, first_trigger_time: time,
                target: 102.9, threshold: 5.0, sample: Sample { time, price: 104.0 },
                change: 6.12, observation_minutes: None,
            };
            let maintenance = trader.operations.lock().await;
            let account = trader.account.read().await;
            let exit = account.exchange.as_ref().unwrap().lock().await;
            tokio::time::timeout(std::time::Duration::from_secs(3),
                evaluator.evaluate(evaluation, Some((movement, active)))).await.unwrap().unwrap();
            drop(exit);
            drop(account);
            drop(maintenance);
            let saved = store.round_alert(id, None).unwrap().unwrap();
            let result = &saved["continuation"];
            assert_eq!(result["score"]["total"], points, "{result}");
            if points < 60 {
                assert_eq!(result["status"], "below-score");
                assert_eq!(attempts.load(Ordering::SeqCst), 0);
                assert_eq!(store.trade_page(10, 0).unwrap().1, 0);
                continue;
            }
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "{result}");
            assert_eq!(result["plannedNotional"], 60.0);
            if pause_on_retry {
                assert_eq!(result["status"], "add-skipped", "{result}");
                assert!(store.active_trades().unwrap().is_empty());
                continue;
            }
            assert_eq!(result["status"], "ordered", "{result}");
            let trade = trader.load(result["tradeId"].as_str().unwrap()).unwrap();
            assert_eq!(trade.notional, 31.5);
            assert_eq!(trade.orders[0].execution.as_ref().unwrap().filled, 0.3);
            assert_eq!(trade.orders[0].increase_trigger.unwrap().score, 100);
            assert!(trade.spike_stops_cover_remaining(), "{:?}", trade.error);
            assert_eq!(trade.orders[3].amount, 0.06);
        }
        server.abort();
    }

    #[test]
    fn position_warning_distinguishes_unavailable_from_mismatch_and_clears_in_isolation() {
        let mut trade = demo_trade();
        trade.error = Some("交易所持仓数量与分批成交记录不符，等待核对。".into());
        assert!(trade.clear_position_warning());
        assert!(trade.error.is_none());
        trade.error = Some("other warning".into());
        trade.warn_position(Some(1.5));
        assert_eq!(trade.public_value()["positionCheck"]["expected"], 2.0);
        assert_eq!(trade.public_value()["positionCheck"]["actual"], 1.5);
        trade.warn_position(None);
        assert!(trade.public_value()["positionCheck"]["actual"].is_null());
        assert!(trade.clear_position_warning());
        assert!(!trade.clear_position_warning());
        assert!(trade.public_value().get("positionCheck").is_none());
        assert_eq!(trade.error.as_deref(), Some("other warning"));
    }

    #[test]
    fn closing_a_fractional_position_does_not_lose_a_quantity_step() {
        let mut trade = demo_trade();
        trade.amount = 0.3;
        let mut stop = order_record("stop-loss", "sell", 0.1, Some(98.0), &Value::Null, "triggered");
        stop.execution = Some(Execution { filled: 0.1, quote: 9.8 });
        trade.orders.push(stop);
        assert_eq!(super::super::closing_order(&trade, 0.2).1, 0.2);
        assert_eq!(super::super::closing_order(&trade, 0.4).1, 0.2);
    }

    #[test]
    fn hedged_close_caps_each_attempt_at_the_remaining_strategy_quantity() {
        use super::super::closing_order;

        for (side, sign) in [(Side::Long, 1.0), (Side::Short, -1.0)] {
            let mut trade = demo_trade();
            trade.side = side;
            let mut profit = order_record(LIMIT_EXIT, side.exit(), 0.5, None, &Value::Null, "filled");
            profit.execution = Some(Execution { filled: 0.25, quote: 25.0 });
            // The stream is ahead of the REST execution. Count the cumulative fill only once.
            profit.reported_filled = Some(0.5);
            trade.orders.push(profit);
            assert_eq!(closing_order(&trade, sign * 2.0).1, 1.5);
            assert_eq!(closing_order(&trade, sign).1, 1.0);

            let mut exit = order_record("exit", side.exit(), 1.5, None, &Value::Null, "filled");
            exit.execution = Some(Execution { filled: 1.0, quote: 100.0 });
            trade.orders.push(exit);
            assert_eq!(closing_order(&trade, sign * 1.5).1, 0.5);
            trade.orders.last_mut().unwrap().execution.as_mut().unwrap().filled = 1.5;
            assert_eq!(closing_order(&trade, sign).1, 0.0);
        }
    }

    #[test]
    fn confirmed_addition_increases_managed_quantity_and_keeps_protection_and_deadline() {
        let mut trade = demo_trade();
        trade.max_round_notional = Some(250.0);
        let mut exit = order_record(LIMIT_EXIT, "sell", 2.0, None, &Value::Null, "placed");
        exit.execution = Some(Execution {
            filled: 0.5,
            quote: 50.0,
        });
        trade.orders.push(exit);
        assert!(owns_position(&trade, 1.5));
        assert!(!owns_position(&trade, 2.0));
        trade.orders.push(order_record(
            ADD_ENTRY,
            "buy",
            1.0,
            None,
            &Value::Null,
            "placed",
        ));
        assert_eq!(trade.pending_increase(), Some(1));
        trade.record_increase(
            1,
            Execution {
                filled: 1.0,
                quote: 98.0,
            },
        );
        assert_eq!(trade.pending_increase(), None);
        assert!(trade.verify_increase_protection);
        assert!(owns_position(&trade, 2.5));
        assert_eq!(trade.amount, 3.0);
        assert_eq!(trade.notional, 298.0);
        assert_eq!(trade.entry_price, Some(298.0 / 3.0));
        assert_eq!(
            (trade.stop_loss, trade.take_profit, trade.deadline),
            (Some(99.0), Some(101.0), Some(9000))
        );
    }

}
