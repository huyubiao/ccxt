use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{interval_at, sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::exit_orders::{LIMIT_EXIT, STOP_LOSS};
use super::{empty, number, order_id, typed, Mode, Trade, TradeOrder, Trader};
use crate::monitor::connect_market_stream;

const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const KEEPALIVE: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    StopTriggered,
    ProfitFilled(f64),
}

struct ExitUpdate<'a> {
    symbol: &'a str,
    side: &'a str,
    position_side: &'a str,
    exchange_id: Option<String>,
    client_id: Option<&'a str>,
    change: Change,
}

impl<'a> ExitUpdate<'a> {
    fn parse(message: &'a Value) -> Option<Self> {
        let order = &message["o"];
        let (change, exchange_id, client_id) = match message["e"].as_str()? {
            "ALGO_UPDATE"
                if order["o"] == "STOP_MARKET"
                    && matches!(
                        order["X"].as_str(),
                        Some("TRIGGERING" | "TRIGGERED" | "FINISHED")
                    ) =>
            {
                (
                    Change::StopTriggered,
                    order_id(&order["aid"]),
                    order["caid"].as_str(),
                )
            }
            "ORDER_TRADE_UPDATE" if order["o"] == "LIMIT" && order["x"] == "TRADE" => (
                Change::ProfitFilled(number(&order["z"]).filter(|qty| *qty > 0.0)?),
                order_id(&order["i"]),
                order["c"].as_str(),
            ),
            _ => return None,
        };
        let client_id = client_id.filter(|id| !id.is_empty());
        if exchange_id.is_none() && client_id.is_none() {
            return None;
        }
        Some(Self {
            symbol: order["s"].as_str()?,
            side: order["S"].as_str()?,
            position_side: order["ps"].as_str()?,
            exchange_id,
            client_id,
            change,
        })
    }

    fn batch_order(&self, trade: &Trade) -> Option<(usize, usize)> {
        if trade.symbol != self.symbol
            || trade.side.position_side() != self.position_side
            || !trade.side.exit().eq_ignore_ascii_case(self.side)
        {
            return None;
        }
        let kind = match self.change {
            Change::StopTriggered => STOP_LOSS,
            Change::ProfitFilled(_) => LIMIT_EXIT,
        };
        trade.orders.iter().enumerate().find_map(|(index, order)| {
            let entry_index = order.entry_index?;
            let same_id = match (&order.exchange_id, &self.exchange_id) {
                (Some(saved), Some(incoming)) => saved == incoming,
                _ => self.client_id.is_some() && self.client_id == order.client_order_id.as_deref(),
            };
            (order.kind == kind && same_id && trade.orders.get(entry_index)?.spike_exit.is_some())
                .then_some((index, entry_index))
        })
    }

    fn record(&self, order: &mut TradeOrder) -> bool {
        match self.change {
            Change::StopTriggered if !order.stop_triggered => order.stop_triggered = true,
            Change::ProfitFilled(qty) if qty > order.filled_amount() && qty <= order.amount => {
                order.reported_filled = Some(qty);
            }
            _ => return false,
        }
        if order.exchange_id.is_none() {
            order.exchange_id.clone_from(&self.exchange_id);
        }
        true
    }
}

pub(super) async fn supervise(trader: Arc<Trader>, mut stop: watch::Receiver<bool>) {
    let mut account_changes = trader.account_revision.subscribe();
    while !*stop.borrow() {
        let revision = *account_changes.borrow_and_update();
        let mode = trader.account.read().await.settings.mode;
        tokio::select! {
            _ = stop.changed() => break,
            _ = account_changes.changed() => {},
            _ = async {
                run_session(&trader, mode, revision).await;
                sleep(RECONNECT_DELAY).await;
            }, if mode != Mode::Off => {},
        }
    }
}

async fn run_session(trader: &Trader, mode: Mode, revision: Uuid) {
    let Some(response) = request_listen_key(trader, revision, true).await else {
        return;
    };
    let Some(listen_key) = response["listenKey"].as_str().filter(|key| {
        !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    }) else {
        return;
    };
    let stream = match mode {
        Mode::Demo => "wss://demo-fstream.binance.com/ws",
        Mode::Live => "wss://fstream.binance.com/private/ws",
        Mode::Off => return,
    };
    // Connection errors can contain the private URL, so keep the listen key out of logs.
    let url = format!("{stream}/{listen_key}");
    let Ok(Ok(mut socket)) = timeout(Duration::from_secs(10), connect_market_stream(&url)).await
    else {
        return;
    };
    let mut keepalive = interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                if request_listen_key(trader, revision, false).await.is_none() {
                    return;
                }
            }
            frame = socket.next() => match frame {
                Some(Ok(Message::Text(message))) => {
                    let Ok(message) = serde_json::from_str::<Value>(&message) else { continue; };
                    if message["e"] == "listenKeyExpired" { return; }
                    if let Some(update) = ExitUpdate::parse(&message) {
                        if let Err(error) = trader.apply_spike_exit_update(revision, update).await {
                            eprintln!("异动策略出场单更新待核对：{error}");
                        }
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() { return; }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                _ => {}
            },
        }
    }
}

async fn request_listen_key(trader: &Trader, revision: Uuid, start: bool) -> Option<Value> {
    let account = trader.account.read().await;
    if account.revision != revision {
        return None;
    }
    let mut core = account.exchange.as_ref()?.lock().await;
    let args = [empty()];
    let response = if start {
        typed(core.core.fapi_private_post_listen_key(&args)).await
    } else {
        typed(core.core.fapi_private_put_listen_key(&args)).await
    };
    Some(response.ok()?.to_json())
}

impl Trader {
    async fn apply_spike_exit_update(
        &self,
        revision: Uuid,
        update: ExitUpdate<'_>,
    ) -> super::TradeResult<()> {
        let _symbol = self.symbol_lock(update.symbol).lock_owned().await;
        let account = self.account.read().await;
        let Some(exchange) = account
            .exchange
            .as_ref()
            .filter(|_| account.revision == revision)
        else {
            return Ok(());
        };
        let rows = self
            .store
            .active_trades()
            .map_err(|_| "无法读取进行中的交易。")?;
        for row in rows {
            if row["symbol"] != update.symbol
                || row["status"] != "open"
                || !row["lastSpikeLevel"].is_number()
            {
                continue;
            }
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            let Ok(_lease) = self.begin_trade_operation(id) else {
                continue;
            };
            let mut trade = self.load(id)?;
            if trade.status != "open"
                || trade.mode != account.settings.mode
                || !account.matches_key(trade.account_fingerprint.as_deref())
            {
                continue;
            }
            let Some((index, batch)) = update.batch_order(&trade) else {
                continue;
            };
            if update.record(&mut trade.orders[index]) {
                self.save(&trade)?;
            } else if matches!(update.change, Change::ProfitFilled(_)) {
                return Ok(());
            }
            let mut core = exchange.lock().await;
            return match update.change {
                Change::StopTriggered => {
                    if trade.orders[index].spike_trend_stop {
                        Ok(())
                    } else {
                        self.cancel_spike_profit(&mut core, &mut trade, batch).await
                    }
                }
                Change::ProfitFilled(_) => {
                    self.sync_spike_exits(&mut core, &mut trade, Some(batch))
                        .await
                }
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn two_batches() -> Trade {
        let mut trade: Trade = serde_json::from_value(json!({
            "id":"round","strategy":{"id":"market-spike","name":"Spike"},"mode":"demo",
            "symbol":"BTCUSDT","unifiedSymbol":"BTC/USDT:USDT","side":"long","hedged":true,
            "amount":20,"notional":2000,"leverage":1,"stopLossPercent":1,"takeProfitPercent":1,
            "deadline":super::super::now_ms() + 60_000,"status":"open","openedAt":1000,
            "note":"","lastSpikeLevel":2,"orders":[]
        }))
        .unwrap();
        for (batch, exchange_id) in ["231", "232"].into_iter().enumerate() {
            let mut entry =
                super::super::order_record("entry", "buy", 10.0, None, &Value::Null, "filled");
            entry.spike_exit = Some(super::super::SpikeExitPlan {
                level: (batch + 1) as u32,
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
            stop.entry_index = Some(batch * 2);
            stop.exchange_id = Some(exchange_id.into());
            trade.orders.push(stop);
        }
        for (batch, exchange_id) in ["641", "642"].into_iter().enumerate() {
            let mut limit =
                super::super::order_record(LIMIT_EXIT, "sell", 3.0, None, &Value::Null, "placed");
            limit.entry_index = Some(batch * 2);
            limit.exchange_id = Some(exchange_id.into());
            trade.orders.push(limit);
        }
        trade
    }

    #[test]
    fn stop_triggers_match_only_the_recorded_batch_and_position_side() {
        let mut trade = two_batches();
        let mut update = json!({"e":"ALGO_UPDATE","o":{
            "o":"STOP_MARKET","X":"NEW","aid":231,"s":"BTCUSDT","S":"SELL","ps":"LONG"
        }});
        assert!(ExitUpdate::parse(&update).is_none());
        update["o"]["X"] = json!("TRIGGERING");
        let trigger = ExitUpdate::parse(&update).unwrap();
        assert_eq!(trigger.batch_order(&trade), Some((1, 0)));
        assert!(trigger.record(&mut trade.orders[1]));
        assert!(trade.orders[1].spike_stop_triggered());
        assert_eq!(trade.orders[1].filled_amount(), 0.0);
        assert!(!trade.orders[3].spike_stop_triggered());
        assert!(!trigger.record(&mut trade.orders[1]));
        update["o"]["ps"] = json!("SHORT");
        assert_eq!(
            ExitUpdate::parse(&update).unwrap().batch_order(&trade),
            None
        );
    }

    #[test]
    fn profit_updates_use_cumulative_fills_and_ignore_replays() {
        let mut limit =
            super::super::order_record(LIMIT_EXIT, "sell", 30.0, None, &Value::Null, "placed");
        let mut update = json!({"e":"ORDER_TRADE_UPDATE","o":{
            "o":"LIMIT","x":"NEW","i":64,"s":"BTCUSDT","S":"SELL","ps":"LONG","z":"0"
        }});
        assert!(ExitUpdate::parse(&update).is_none());
        update["o"]["x"] = json!("TRADE");
        for (qty, changed, filled) in [
            (20, true, 20.0),
            (20, false, 20.0),
            (19, false, 20.0),
            (31, false, 20.0),
            (30, true, 30.0),
        ] {
            update["o"]["z"] = json!(qty.to_string());
            assert_eq!(
                ExitUpdate::parse(&update).unwrap().record(&mut limit),
                changed
            );
            assert_eq!(limit.filled_amount(), filled);
        }
    }

    #[tokio::test]
    async fn exchange_updates_replace_the_filled_batch_stop_and_cancel_the_triggered_batch_profit()
    {
        use super::super::{AccountConfig, ExchangeValue, Settings};
        use crate::{binance::Binance, store::Store};
        use axum::{extract::Request, http::Method, Json, Router};
        use ccxt_pro::exchange_generated::ExchangeBase;

        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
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
                    (Method::GET, "/premiumIndex") => json!({"markPrice":"108"}),
                    (Method::DELETE, "/algoOrder") => {
                        assert!(uri.query().unwrap_or_default().contains("algoId=231") || body.contains("algoId=231"));
                        log.lock().unwrap().push("cancel stop 231");
                        json!({"code":"200"})
                    }
                    (Method::POST, "/algoOrder") => {
                        assert!(body.split('&').any(|field| field == "quantity=7"));
                        assert!(body.split('&').any(|field| field == "triggerPrice=98"));
                        log.lock().unwrap().push("place stop for 7");
                        json!({"algoId":233,"algoStatus":"NEW","symbol":"BTCUSDT","side":"SELL",
                            "positionSide":"LONG","orderType":"STOP_MARKET","quantity":"7","triggerPrice":"98"})
                    }
                    (Method::DELETE, "/order") => {
                        assert!(uri.query().unwrap_or_default().contains("orderId=642") || body.contains("orderId=642"));
                        log.lock().unwrap().push("cancel limit 642");
                        json!({"orderId":642,"status":"CANCELED","symbol":"BTCUSDT","side":"SELL",
                            "positionSide":"LONG","executedQty":"0"})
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
            Settings::from_account(&config),
            Arc::new(Store::open_memory().unwrap()),
            Arc::new(Binance::new()),
        );
        let revision = {
            let account = trader.account.read().await;
            let mut core = account.exchange.as_ref().unwrap().lock().await;
            core.core.urls =
                ExchangeValue::from_json(&json!({"api":{"fapiPrivate":url,"fapiPublic":url}}));
            ExchangeBase::set_markets(
                &mut core.core,
                ExchangeValue::from_json(&json!([{
                    "id":"BTCUSDT","symbol":"BTC/USDT:USDT","base":"BTC","quote":"USDT","settle":"USDT",
                    "type":"swap","swap":true,"linear":true,"contract":true,
                    "precision":{"price":0.01,"amount":0.1},"info":{"orderTypes":["STOP_MARKET"]}
                }])),
                &[],
            );
            account.revision
        };
        let mut trade = two_batches();
        trade.deadline = Some(1000 + 30 * 60 * 1000);
        trader.save(&trade).unwrap();
        // Neither a slow entry nor a full entry pool may stall another symbol's stops.
        let _sol = trader.entry_access("SOLUSDT", revision).await.unwrap();
        let _eth = trader.entry_access("ETHUSDT", revision).await.unwrap();
        for update in [
            json!({"e":"ORDER_TRADE_UPDATE","o":{"o":"LIMIT","x":"TRADE","i":641,"s":"BTCUSDT","S":"SELL","ps":"LONG","z":"3"}}),
            json!({"e":"ALGO_UPDATE","o":{"o":"STOP_MARKET","X":"TRIGGERING","aid":232,"s":"BTCUSDT","S":"SELL","ps":"LONG"}}),
        ] {
            let apply = trader.apply_spike_exit_update(revision, ExitUpdate::parse(&update).unwrap());
            timeout(Duration::from_secs(2), apply).await.expect("exit blocked by entries").unwrap();
        }
        assert_eq!(
            *requests.lock().unwrap(),
            ["cancel stop 231", "place stop for 7", "cancel limit 642"]
        );
        let trade = trader.load("round").unwrap();
        assert_eq!(trade.status, "open");
        assert_eq!(trade.orders[1].status, "canceled");
        assert_eq!(trade.orders[3].status, "placed");
        assert_eq!(trade.orders[5].status, "canceled");
        assert_eq!(trade.orders[6].amount, 7.0);
        assert_eq!(trade.orders[6].entry_index, Some(0));
        server.abort();
    }
}
