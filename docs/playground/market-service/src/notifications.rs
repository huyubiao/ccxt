use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::prelude::{Engine as _, BASE64_STANDARD};
use hmac::{Hmac, Mac};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::sync::{watch, Mutex};

use crate::now_ms;
use crate::store::Store;
use crate::strategy::{MARKET_SPIKE_ID, MARKET_SPIKE_NAME};
use crate::trading::{Mode, ScoredIncreaseTrigger, Side, Trade, EXECUTION_RETRY_MS};

#[derive(Default, Deserialize, Serialize)]
struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    webhook: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    enabled: Option<bool>,
}

#[derive(Deserialize, Serialize)]
pub struct Message {
    title: String,
    lines: Vec<String>,
    id: Option<String>,
}

impl Message {
    fn text(&self) -> String {
        format!("{}\n{}", self.title, self.lines.join("\n"))
    }
}

#[derive(Default)]
struct Recent {
    attempts: VecDeque<i64>,
    ids: HashMap<String, i64>,
}

pub struct Notifier {
    client: Client,
    local: bool,
    path: PathBuf,
    write: Mutex<()>,
    recent: Mutex<Recent>,
}

impl Notifier {
    pub fn new(local: bool) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            local,
            path: PathBuf::from(".cache/strategy-notifications/dingtalk.json"),
            write: Mutex::new(()),
            recent: Mutex::new(Recent::default()),
        })
    }

    fn read(&self) -> crate::store::Result<Config> {
        let mut config = if self.local {
            self.read_saved()?
        } else {
            Config::default()
        };
        if config.webhook.is_none() {
            config.webhook = std::env::var("DINGTALK_WEBHOOK_URL").ok();
            config.secret = std::env::var("DINGTALK_WEBHOOK_SECRET").ok();
        }
        Ok(config)
    }

    fn read_saved(&self) -> crate::store::Result<Config> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                let config: Config = serde_json::from_slice(&bytes)?;
                if config.enabled.is_none() {
                    return Err("invalid saved notification settings".into());
                }
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn target(&self) -> Result<(Url, Option<String>), &'static str> {
        let config = self.read().map_err(|_| "config-unavailable")?;
        let url = webhook(config.webhook.as_deref())?;
        if config.enabled == Some(false) {
            return Err("paused");
        }
        Ok((url, config.secret))
    }

    pub fn status(&self) -> &'static str {
        self.target().err().unwrap_or("ready")
    }

    pub async fn save(&self, change: &Value) -> &'static str {
        let _write = self.write.lock().await;
        let config = if let Some((url, secret)) = change["webhook"]
            .as_str()
            .zip(change["secret"].as_str())
            .filter(|(url, secret)| {
                url.encode_utf16().count() <= 2_048 && secret.encode_utf16().count() <= 256
            }) {
            Config {
                webhook: Some(url.trim().to_owned()),
                secret: Some(secret.trim().to_owned()),
                enabled: Some(true),
            }
        } else if let Some(enabled) = change["enabled"]
            .as_bool()
            .filter(|_| change.get("webhook").is_none())
        {
            let Ok(mut config) = self.read_saved() else {
                return "config-unavailable";
            };
            config.enabled = Some(enabled);
            config
        } else {
            return "invalid";
        };
        let env_webhook = std::env::var("DINGTALK_WEBHOOK_URL").ok();
        if let Err(reason) = webhook(config.webhook.as_deref().or(env_webhook.as_deref())) {
            return reason;
        }
        if crate::store::write_private_json(&self.path, &config).is_err() {
            return "config-unavailable";
        }
        if config.enabled == Some(false) {
            "paused"
        } else {
            "ready"
        }
    }

    pub async fn send(&self, message: Message) -> &'static str {
        let (mut url, secret) = match self.target() {
            Ok(target) => target,
            Err(status) => return status,
        };
        let now = now_ms();
        {
            let mut recent = self.recent.lock().await;
            let cutoff = now - 60_000;
            while recent
                .attempts
                .front()
                .is_some_and(|attempt| *attempt <= cutoff)
            {
                recent.attempts.pop_front();
            }
            recent.ids.retain(|_, last_attempt| *last_attempt > cutoff);
            if message
                .id
                .as_ref()
                .is_some_and(|id| recent.ids.contains_key(id))
            {
                return "duplicate";
            }
            if recent.attempts.len() >= 20 {
                return "rate-limited";
            }
            recent.attempts.push_back(now);
            if let Some(id) = &message.id {
                recent.ids.insert(id.clone(), now);
            }
        }
        if let Some(secret) = secret
            .as_deref()
            .map(str::trim)
            .filter(|secret| !secret.is_empty())
        {
            let timestamp = now.to_string();
            let mut hmac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
                .expect("HMAC supports arbitrary key length");
            hmac.update(format!("{timestamp}\n{secret}").as_bytes());
            let signature = BASE64_STANDARD.encode(hmac.finalize().into_bytes());
            let retained: Vec<_> = url
                .query_pairs()
                .filter(|(name, _)| name != "timestamp" && name != "sign")
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(retained)
                .append_pair("timestamp", &timestamp)
                .append_pair("sign", &signature);
        }
        let content = message.text();
        if let Ok(response) = self
            .client
            .post(url)
            .json(&json!({"msgtype":"text","text":{"content":content}}))
            .send()
            .await
        {
            if response.status().is_success()
                && response
                    .json::<Value>()
                    .await
                    .is_ok_and(|body| body["errcode"].as_i64() == Some(0))
            {
                return "sent";
            }
        }
        if let Some(id) = &message.id {
            let mut recent = self.recent.lock().await;
            if recent.ids.get(id) == Some(&now) {
                recent.ids.remove(id);
            }
        }
        "failed"
    }
}

fn webhook(value: Option<&str>) -> Result<Url, &'static str> {
    let raw = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("unconfigured")?;
    let url = Url::parse(raw).map_err(|_| "invalid")?;
    if url.scheme() != "https"
        || url.host_str() != Some("oapi.dingtalk.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path() != "/robot/send"
    {
        return Err("invalid");
    }
    let mut tokens = url.query_pairs().filter(|(name, _)| name == "access_token");
    if !tokens
        .next()
        .is_some_and(|(_, token)| !token.trim().is_empty())
        || tokens.next().is_some()
    {
        return Err("invalid");
    }
    Ok(url)
}

pub fn format_test(event: &Value) -> Option<Message> {
    if event["kind"] != "test" {
        return None;
    }
    let text = match event.get("text") {
        Some(text) => text.as_str()?,
        None => "",
    };
    if text.encode_utf16().count() > 500 {
        return None;
    }
    let text = text.trim();
    let text = if text.is_empty() { "交易策略通知已连通。" } else { text };
    Some(Message { title: "钉钉推送测试".into(), lines: vec![text.into()], id: None })
}

// Match the standard taker fee estimate shown in the trade history.
const ESTIMATED_TAKER_FEE_RATE: f64 = 0.0005;

#[derive(Deserialize, Serialize)]
pub(crate) struct TradeNotification {
    pub(crate) message: Message,
    reconcile_trade: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    round_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger: Option<ScoredIncreaseTrigger>,
}

impl TradeNotification {
    pub(crate) fn id(&self) -> &str {
        self.message.id.as_deref().expect("trade notification has an ID")
    }

    fn resolve(self, store: &Store) -> Message {
        let mut message = if let Some(trade) = self.reconcile_trade.as_deref()
            .and_then(|id| store.trade(id).ok().flatten())
            .and_then(|value| serde_json::from_value::<Trade>(value).ok())
        {
            close_message(&trade, net_pnl(&trade))
        } else {
            self.message
        };
        if self.round_id.is_some() || self.trigger.is_some() {
            let first = self.round_id.as_deref()
                .and_then(|id| store.round_alert(id, None).ok().flatten())
                .filter(|alert| alert.get("observationMinutes").is_none());
            append_score(&mut message, first.as_ref().unwrap_or(&Value::Null), self.trigger);
        }
        message
    }
}

fn append_score(message: &mut Message, first: &Value, trigger: Option<ScoredIncreaseTrigger>) {
    let evaluation = &first["continuation"];
    let score = &evaluation["score"];
    let state = &score["marketState"];
    let level = first["level"].as_u64().or_else(|| trigger.map(|t| u64::from(t.alert_level)));
    let mut source = level.map_or_else(|| "首报".to_owned(), |level| format!("首报 {level} 级"));
    if let Some(up) = first["threshold"].as_f64().or_else(|| state["baselinePercent"].as_f64()) {
        source.push_str(&format!(" · 首报涨幅阈值 {up}%"));
    }
    if let Some(up) = first["observationUpPercent"].as_f64() {
        source.push_str(&format!(" · 告警升级阈值 {up}%"));
    }
    message.lines.push(String::new());
    message.lines.push(source);

    let mut summary = match score["pricePoints"].as_u64() {
        Some(points) if score["liquidationPoints"].is_u64() => {
            format!("涨跌幅：{points}/60 分 · 强平：{}/10 分", score["liquidationPoints"])
        }
        Some(points) if score["priceMaxPoints"] == 100 || score.get("marketState").is_some() => {
            let max = score["priceMaxPoints"].as_u64().unwrap_or(35);
            format!("异动前长线走势：{points}/{max} 分")
        }
        _ => {
            if let Some(trigger) = trigger {
                format!("补仓触发评分：{} 分", trigger.score)
            } else if let Some(total) = score["total"].as_u64() {
                format!("首报评分：{total} 分")
            } else {
                message.lines.push("暂无评分".into());
                return;
            }
        }
    };
    let target = evaluation["target"].as_u64()
        .or_else(|| trigger.map(|t| u64::from(t.minimum_score)))
        .or_else(|| (score["priceMaxPoints"] == 100).then_some(u64::from(crate::spike_trade::MIN_INCREASE_SCORE)));
    if let Some(target) = target {
        summary.push_str(&format!(" · 补仓评分门槛 {target} 分"));
    }
    message.lines.push(summary);

    if let (Some(count), Some(range)) = (state["candleCount"].as_u64(), state["rangePercent"].as_f64()) {
        message.lines.push(format!("异动前{count} 根小时线 · 振幅 {range:.2}%"));
    } else if score.get("marketState") == Some(&Value::Null) && score["pricePoints"] == 0 {
        message.lines.push("历史行情不足或获取失败，走势计 0 分".into());
    }
}

pub(crate) fn trade_notifications(
    previous: &Trade,
    trade: &Trade,
    now: i64,
) -> Vec<(TradeNotification, i64)> {
    if trade.strategy.id != MARKET_SPIKE_ID
        || !matches!(previous.status.as_str(), "opening" | "open" | "closing")
    {
        return Vec::new();
    }
    let mut notifications = Vec::new();
    let notification = |message, reconcile_trade| TradeNotification {
        message,
        reconcile_trade,
        round_id: trade.round_id.clone(),
        trigger: trade.orders.iter().find_map(|order| order.increase_trigger),
    };
    for (index, order) in trade.orders.iter().enumerate() {
        if !matches!(order.kind.as_str(), "entry" | "add-entry") {
            continue;
        }
        let Some(execution) = order.execution.as_ref() else { continue; };
        if previous.orders.get(index).is_some_and(|order| order.execution.is_some()) {
            continue;
        }
        let action = if order.kind == "entry" { "自动开仓成交" } else { "自动补仓成交" };
        let id = format!("{}:entry:{index}", trade.id);
        let mut message = trade_message(trade, action, id);
        message.lines.push(format!(
            "成交均价 {} USDT · 数量 {} · 成交额 {} USDT",
            execution.average(), execution.filled, execution.quote
        ));
        message.lines.push("盈亏状态：持仓中，尚未结算".into());
        notifications.push((notification(message, None), now));
    }
    if trade.status == "closed" {
        let pnl = net_pnl(trade);
        let waiting_for_fills = pnl.is_none()
            && trade.orders.iter().any(|order| trade.order_needs_execution(order));
        let reconcile_trade = waiting_for_fills.then(|| trade.id.clone());
        let due = if waiting_for_fills { now + EXECUTION_RETRY_MS + 5_000 } else { now };
        notifications.push((notification(close_message(trade, pnl), reconcile_trade), due));
    }
    notifications
}

fn trade_message(trade: &Trade, action: &str, id: String) -> Message {
    let mode = match trade.mode {
        Mode::Demo => "模拟盘",
        Mode::Live => "实盘",
        Mode::Off => "未开启",
    };
    let side = match trade.side {
        Side::Long => "做多",
        Side::Short => "做空",
    };
    let name = MARKET_SPIKE_NAME.trim_end_matches("策略");
    Message {
        title: format!("【{name}】{} {action}", trade.symbol),
        lines: vec![format!("{mode} · {side}")],
        id: Some(id),
    }
}

fn close_message(trade: &Trade, pnl: Option<f64>) -> Message {
    let mut message = trade_message(trade, "已平仓", format!("{}:close", trade.id));
    if let Some(reason) = &trade.exit_reason {
        message.lines.push(format!("平仓原因：{reason}"));
    }
    let status = match pnl {
        Some(pnl) => {
            let label = if pnl > 0.0 { "盈利" } else if pnl < 0.0 { "亏损" } else { "持平" };
            format!("{label} · 预估净盈亏 {pnl:+.8} USDT（按标准手续费估算）")
        }
        None => "待核对 · 成交记录不完整".into(),
    };
    message.lines.push(format!("盈亏状态：{status}"));
    message
}

fn net_pnl(trade: &Trade) -> Option<f64> {
    let mut entry_quantity = 0.0;
    let mut entry_quote = 0.0;
    let mut exit_quantity = 0.0;
    let mut exit_quote = 0.0;
    for order in &trade.orders {
        let Some(execution) = &order.execution else { continue; };
        if !execution.filled.is_finite() || execution.filled <= 0.0
            || !execution.quote.is_finite() || execution.quote <= 0.0
        {
            return None;
        }
        if matches!(order.kind.as_str(), "entry" | "add-entry") {
            entry_quantity += execution.filled;
            entry_quote += execution.quote;
        } else {
            exit_quantity += execution.filled;
            exit_quote += execution.quote;
        }
    }
    let tolerance = entry_quantity.max(exit_quantity) * 1e-8;
    if entry_quantity <= 0.0 || exit_quantity <= 0.0
        || (entry_quantity - exit_quantity).abs() > tolerance
    {
        return None;
    }
    let gross = match trade.side {
        Side::Long => exit_quote - entry_quote,
        Side::Short => entry_quote - exit_quote,
    };
    let net = gross - (entry_quote + exit_quote) * ESTIMATED_TAKER_FEE_RATE;
    net.is_finite().then_some(net)
}

pub(crate) async fn supervise(store: Arc<Store>, notifier: Arc<Notifier>, mut stop: watch::Receiver<bool>) {
    while !*stop.borrow() {
        match store.claim_delivery(now_ms()) {
            Ok(Some(delivery)) => {
                let message = delivery.event.resolve(&store);
                let status = notifier.send(message).await;
                if let Err(error) = store.finish_delivery(&delivery.id, delivery.attempts, status, now_ms()) {
                    eprintln!("保存钉钉交易通知状态失败：{error}");
                }
                continue;
            }
            Ok(None) => {}
            Err(error) => eprintln!("读取钉钉交易通知失败：{error}"),
        }
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::Rule;
    use crate::trading::{Execution, TradeOrder};

    fn trade() -> Trade {
        serde_json::from_value(json!({
            "id": "trade", "strategy": {"id": MARKET_SPIKE_ID, "name": MARKET_SPIKE_NAME},
            "mode": "demo", "side": "long", "symbol": "BTCUSDT", "unifiedSymbol": "BTC/USDT:USDT",
            "amount": 1, "notional": 100, "leverage": 2, "stopLossPercent": 1, "takeProfitPercent": 1,
            "openedAt": 1_700_000_000_000_i64, "deadline": 1_700_000_060_000_i64,
            "status": "opening", "note": "", "orders": []
        })).unwrap()
    }

    fn order(kind: &str, side: &str, filled: f64, quote: f64) -> TradeOrder {
        serde_json::from_value(json!({
            "kind": kind, "side": side, "amount": filled, "status": "filled", "exchangeId": "1",
            "time": 1_700_000_000_000_i64, "execution": {"filled": filled, "quote": quote}
        })).unwrap()
    }

    #[test]
    fn public_notification_formatter_only_accepts_explicit_test_messages() {
        assert!(format_test(&json!({"kind":"market-spike", "symbol":"BTCUSDT"})).is_none());
        assert!(format_test(&json!({"kind":"trade-close", "symbol":"BTCUSDT"})).is_none());
        assert_eq!(format_test(&json!({"kind":"test"})).unwrap().text(),
            "钉钉推送测试\n交易策略通知已连通。");
    }

    #[test]
    fn only_new_fills_and_a_full_close_enqueue_trade_notifications() {
        let store = Store::open_memory().unwrap();
        let rule = Rule { enabled: true, notify: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat("owner", "connected", now).unwrap());
        let alert = json!({"kind":"market-spike", "symbol":"BTCUSDT", "time":now});
        assert!(store.confirm("alert", &alert, rule, "owner", 0, now).unwrap());
        assert!(store.claim_delivery(now).unwrap().is_none());

        let mut trade = trade();
        store.reserve_trade(&trade.to_value(), |_| Ok(())).unwrap();
        let mut pending = order("entry", "buy", 1.0, 100.0);
        pending.execution = None;
        pending.status = "placed".into();
        trade.orders.push(pending);
        store.save_managed_trade(&trade).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());

        trade.orders[0] = order("entry", "buy", 1.0, 100.0);
        trade.status = "open".into();
        store.save_managed_trade(&trade).unwrap();
        store.save_managed_trade(&trade).unwrap();
        let opening = store.claim_delivery(now_ms()).unwrap().unwrap();
        assert!(opening.event.message.text().contains("自动开仓成交"));
        assert!(opening.event.message.text().contains("盈亏状态：持仓中，尚未结算"));
        store.finish_delivery(&opening.id, opening.attempts, "sent", now_ms()).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());

        trade.orders.push(order("add-entry", "buy", 1.0, 120.0));
        store.save_managed_trade(&trade).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().unwrap().event.message.text().contains("自动补仓成交"));
        trade.orders.push(order("take-profit", "sell", 0.5, 65.0));
        trade.status = "closing".into();
        store.save_managed_trade(&trade).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());

        // Closing an existing position still sends after price monitoring stops.
        store.save_rule(Rule { enabled: false, ..rule }).unwrap();
        trade.orders.push(order("exit", "sell", 1.5, 180.0));
        trade.status = "closed".into();
        trade.closed_at = Some(now_ms());
        trade.exit_reason = Some("手动平仓".into());
        store.save_managed_trade(&trade).unwrap();
        let closing = store.claim_delivery(now_ms()).unwrap().unwrap();
        let message = closing.event.message.text();
        assert!(message.contains("已平仓"));
        assert!(message.contains("平仓原因：手动平仓"));
        assert!(message.contains("盈利 · 预估净盈亏 +24.76750000 USDT"));
        store.finish_delivery(&closing.id, closing.attempts, "sent", now_ms()).unwrap();
        store.save_managed_trade(&trade).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());
    }

    fn opening_with_pending_score() -> (Store, Trade, i64) {
        let store = Store::open_memory().unwrap();
        let rule = Rule { enabled: true, notify: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat("owner", "connected", now).unwrap());
        let alert = json!({"symbol":"BTCUSDT","time":now,"roundId":"round","level":2,
            "threshold":4.0,"observationUpPercent":3.25,
            "continuation":{"status":"pending"}});
        assert!(store.confirm("first", &alert, rule, "owner", 0, now).unwrap());
        let mut trade = trade();
        trade.round_id = Some("round".into());
        store.reserve_trade(&trade.to_value(), |_| Ok(())).unwrap();
        trade.orders.push(order("entry", "buy", 1.0, 100.0));
        trade.status = "open".into();
        store.save_managed_trade(&trade).unwrap();
        (store, trade, now)
    }

    #[test]
    fn entry_message_matches_the_dingtalk_layout() {
        let before = trade();
        let mut after = before.clone();
        after.orders.push(order("entry", "buy", 0.001, 95.0));
        let (event, _) = trade_notifications(&before, &after, now_ms()).pop().unwrap();
        let mut message = event.message;
        let first = json!({"level":2,"threshold":3.1,"observationUpPercent":3.1,
            "continuation":{"target":60,"score":{"total":95,"pricePoints":95,"priceMaxPoints":100,
                "marketState":{"candleCount":12,"rangePercent":5.0,"baselinePercent":3.1}}}});
        append_score(&mut message, &first, None);
        assert_eq!(message.text(), concat!(
            "【异动上涨监控】BTCUSDT 自动开仓成交\n",
            "模拟盘 · 做多\n",
            "成交均价 95000 USDT · 数量 0.001 · 成交额 95 USDT\n",
            "盈亏状态：持仓中，尚未结算\n\n",
            "首报 2 级 · 首报涨幅阈值 3.1% · 告警升级阈值 3.1%\n",
            "异动前长线走势：95/100 分 · 补仓评分门槛 60 分\n",
            "异动前12 根小时线 · 振幅 5.00%",
        ));
    }

    #[test]
    fn older_alerts_do_not_invent_an_upgrade_threshold() {
        let first = json!({"level":1,"continuation":{"score":{
            "total":80,"pricePoints":80,"priceMaxPoints":100,
            "marketState":{"baselinePercent":4.5,"candleCount":6,"rangePercent":9.0}
        }}});
        let mut message = trade_message(&trade(), "已平仓", "trade:close".into());
        append_score(&mut message, &first, None);
        assert!(message.text().contains("首报 1 级 · 首报涨幅阈值 4.5%\n"));
        assert!(!message.text().contains("告警升级阈值"));
    }

    #[test]
    fn fills_and_close_use_the_first_score_even_when_it_arrives_after_the_fill() {
        let (store, mut trade, now) = opening_with_pending_score();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());

        let upgrade = json!({"symbol":"BTCUSDT","time":now+1,"roundId":"round","level":3,
            "observationMinutes":5,"continuation":{"status":"pending"}});
        assert!(store.confirm("upgrade", &upgrade, store.rule().unwrap(), "owner", 0, now+1).unwrap());
        let score = json!({"total":95,"pricePoints":95,"priceMaxPoints":100,
            "marketState":{"candleCount":12,"rangePercent":5.0,"baselinePercent":4.0}});
        store.save_spike_metrics("first", "owner", &json!({}), Some(&score)).unwrap();
        let check = |action: &str| {
            let delivery = store.claim_delivery(now_ms()).unwrap().unwrap();
            assert_eq!(delivery.attempts, 1);
            let text = delivery.event.resolve(&store).text();
            assert!(text.contains(action));
            assert!(text.ends_with(concat!(
                "\n\n首报 2 级 · 首报涨幅阈值 4% · 告警升级阈值 3.25%\n",
                "异动前长线走势：95/100 分 · 补仓评分门槛 60 分\n",
                "异动前12 根小时线 · 振幅 5.00%",
            )));
            store.finish_delivery(&delivery.id, delivery.attempts, "sent", now_ms()).unwrap();
        };
        check("自动开仓成交");
        trade.orders.push(order("add-entry", "buy", 1.0, 100.0));
        store.save_managed_trade(&trade).unwrap();
        check("自动补仓成交");
        trade.orders.push(order("exit", "sell", 2.0, 210.0));
        trade.status = "closed".into();
        store.save_managed_trade(&trade).unwrap();
        check("已平仓");
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());
    }

    #[test]
    fn pending_score_has_a_deadline_and_is_not_a_zero_score() {
        let (store, mut trade, now) = opening_with_pending_score();
        assert!(store.claim_delivery(now + 4_999).unwrap().is_none());
        let message = store.claim_delivery(now + 5_000).unwrap().unwrap().event.resolve(&store);
        assert!(message.text().contains("暂无评分"));
        assert!(message.text().contains("首报涨幅阈值 4% · 告警升级阈值 3.25%"));
        assert!(!message.text().contains("0/100"));

        let score = json!({"total":0,"pricePoints":0,"priceMaxPoints":100,"marketState":null});
        store.save_spike_metrics("first", "owner", &json!({}), Some(&score)).unwrap();
        trade.status = "closed".into();
        trade.orders.push(order("exit", "sell", 1.0, 100.0));
        store.save_managed_trade(&trade).unwrap();
        let text = store.claim_delivery(now_ms()).unwrap().unwrap().event.resolve(&store).text();
        assert!(text.contains("异动前长线走势：0/100 分"));
        assert!(text.contains("历史行情不足或获取失败"));
    }

    #[test]
    fn a_pending_round_does_not_block_another_round_with_only_a_saved_trigger() {
        let (store, _, _) = opening_with_pending_score();
        let mut other = trade();
        other.id = "other".into();
        other.round_id = Some("removed".into());
        other.status = "open".into();
        other.orders.push(order("entry", "buy", 1.0, 100.0));
        store.reserve_trade(&other.to_value(), |_| Ok(())).unwrap();
        let mut addition = order("add-entry", "buy", 1.0, 120.0);
        addition.increase_trigger = Some(ScoredIncreaseTrigger {
            alert_time: now_ms(), alert_level: 1, score: 75, minimum_score: 65,
        });
        other.orders.push(addition);
        store.save_managed_trade(&other).unwrap();
        let text = store.claim_delivery(now_ms()).unwrap().unwrap().event.resolve(&store).text();
        assert!(text.contains("自动补仓成交"));
        assert!(text.contains("首报 1 级\n补仓触发评分：75 分 · 补仓评分门槛 65 分"));
        assert!(!text.contains("异动前长线走势"));
    }

    #[test]
    fn an_incomplete_close_can_use_reconciled_fills_without_sending_twice() {
        let store = Store::open_memory().unwrap();
        store.save_rule(Rule { notify: true, ..Rule::default() }).unwrap();
        let mut trade = trade();
        trade.side = Side::Short;
        trade.status = "open".into();
        trade.orders.push(order("entry", "sell", 1.0, 100.0));
        store.reserve_trade(&trade.to_value(), |_| Ok(())).unwrap();
        trade.status = "closed".into();
        trade.closed_at = Some(now_ms());
        let mut exit = order("exit", "buy", 1.0, 102.0);
        exit.execution = None;
        trade.orders.push(exit);
        store.save_managed_trade(&trade).unwrap();
        assert!(store.claim_delivery(now_ms()).unwrap().is_none());
        assert!(close_message(&trade, net_pnl(&trade)).text().contains("盈亏状态：待核对"));

        trade.orders[1].execution = Some(Execution { filled: 1.0, quote: 102.0 });
        store.save_managed_trade(&trade).unwrap();
        let later = now_ms() + EXECUTION_RETRY_MS + 5_000;
        let message = store.claim_delivery(later).unwrap().unwrap().event.resolve(&store);
        assert!(message.text().contains("亏损 · 预估净盈亏 -2.10100000 USDT"));
        assert!(store.claim_delivery(later).unwrap().is_none());
    }
}
