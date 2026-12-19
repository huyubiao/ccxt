use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;

use crate::binance::{number, outbound_proxy, Binance, Contract};
use crate::now_ms;
use crate::spike_log::{self, SpikeTrace};
use crate::spike_trade::{Evaluation, Evaluator, FirstMarketState, MarketStateSource};
use crate::store::{Result, Store};
use crate::strategy::{Move, PriceWindow, Rule, Sample, DRAWDOWN_PAUSE_MS, DRAWDOWN_PAUSE_REASON, MARKET_SPIKE_NAME};

const CONTEXT_QUEUE_LIMIT: usize = 100;
const MAX_MARKET_QUOTE_AGE_MS: i64 = 15_000;
const MAX_EVALUATIONS: usize = 16;
const MAX_WATCHES: usize = 20;
const WATCH_DURATION: i64 = 3_600_000;
enum Feed {
    Tickers(Vec<Ticker>),
    Disconnected,
}

struct Ticker {
    symbol: String,
    sample: Sample,
}

struct Watch {
    signal_time: i64,
    expires: i64,
    after: i64,
    quote: Option<(Sample, f64, f64)>,
}

impl Watch {
    fn snapshot(&self, symbol: &str, status: &str) -> Value {
        let quote = self.quote.map(|(sample, low, high)| json!({"time": sample.time, "price": sample.price, "low": low, "high": high}));
        json!({"symbol": symbol, "strategy": {"id": "market-spike", "name": MARKET_SPIKE_NAME},
            "time": self.signal_time, "status": status, "quote": quote})
    }
}

struct Monitor {
    store: Arc<Store>,
    binance: Arc<Binance>,
    owner: String,
    rule: Rule,
    version: i64,
    held: std::collections::HashSet<String>,
    windows: HashMap<String, PriceWindow>,
    watches: HashMap<String, Watch>,
    contexts: JoinSet<(String, Value)>,
    context_queue: VecDeque<(String, String, i64)>,
    evaluator: Arc<Evaluator>,
    evaluations: JoinSet<Result<()>>,
    first_scores: HashMap<String, (i64, FirstMarketState)>,
    first_openings: HashMap<String, watch::Sender<()>>,
    openings: JoinSet<Result<()>>,
}

pub async fn supervise(
    store: Arc<Store>,
    binance: Arc<Binance>,
    evaluator: Arc<Evaluator>,
    owner: String,
    mut stop: watch::Receiver<bool>,
) {
    while !*stop.borrow() {
        let mut monitor = Monitor::new(Arc::clone(&store), Arc::clone(&binance), Arc::clone(&evaluator));
        monitor.owner.clone_from(&owner);
        if let Err(error) = monitor.run(&mut stop).await {
            eprintln!("Market monitor stopped: {error}");
        }
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            _ = stop.changed() => {},
        }
    }
}

impl Monitor {
    fn new(store: Arc<Store>, binance: Arc<Binance>, evaluator: Arc<Evaluator>) -> Self {
        Self {
            store,
            binance,
            owner: Uuid::new_v4().to_string(),
            rule: Rule::default(),
            version: 0,
            held: Default::default(),
            windows: HashMap::new(),
            watches: HashMap::new(),
            contexts: JoinSet::new(),
            context_queue: VecDeque::new(),
            evaluator,
            evaluations: JoinSet::new(),
            first_scores: HashMap::new(),
            first_openings: HashMap::new(),
            openings: JoinSet::new(),
        }
    }

    async fn run(&mut self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let now = now_ms();
        if !self.store.heartbeat(&self.owner, "idle", now)? {
            return Ok(());
        }
        let result = async {
            self.store.reset_watches(&self.owner)?;
            self.store.interrupt_spikes(&self.owner)?;
            self.store.interrupt_spike_evaluations(&self.owner, true)?;
            self.store.interrupt_spike_openings(&self.owner)?;
            self.event_loop(stop).await
        }
        .await;
        self.first_openings.clear();
        let interrupted = self.store.interrupt_spike_evaluations(&self.owner, false);
        while let Some(job) = self.evaluations.join_next().await {
            report_evaluation(job);
        }
        while let Some(job) = self.openings.join_next().await { report_evaluation(job); }
        let cleanup = (|| {
            self.store.interrupt_spikes(&self.owner)?;
            self.store.interrupt_spike_evaluations(&self.owner, true)?;
            self.store.reset_watches(&self.owner)?;
            self.store.release(&self.owner)
        })();
        result.and(interrupted).and(cleanup)
    }

    async fn event_loop(&mut self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut feeds = JoinSet::new();
        let mut feed: Option<AbortHandle> = None;
        let (tx, mut frames) = mpsc::channel(4);
        let mut directories = JoinSet::new();
        let mut contracts = HashMap::new();
        let mut next_directory = 0;
        let mut next_prune = 0;
        let mut last_quote_at: Option<i64> = None;
        let mut generation = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = interval.tick() => {
                    let now = now_ms();
                    let rule = self.store.rule()?;
                    let version = self.store.stop_version()?;
                    let rule_changed = self.rule != rule || self.version != version;
                    let worker_state = if !rule.enabled {
                        "idle"
                    } else if !rule_changed && last_quote_at.is_some_and(|time| now - time < MAX_MARKET_QUOTE_AGE_MS) {
                        "connected"
                    } else {
                        "connecting"
                    };
                    if !self.store.heartbeat(&self.owner, worker_state, now)? { break; }
                    if rule_changed {
                        spike_log::system("monitor_rule", "updated", json!({
                            "enabled":rule.enabled,"autoTrade":rule.continuation.auto_trade,
                        }));
                        if let Some(active) = feed.take() { active.abort(); }
                        generation += 1;
                        self.clear_window(false)?;
                        last_quote_at = None;
                        if self.version != version || !rule.enabled { self.watches.clear(); }
                        self.rule = rule;
                        if rule.enabled { self.restore_rounds(now)?; }
                        self.version = version;
                    }
                    if rule.enabled {
                        if feed.is_none() { feed = Some(feeds.spawn(watch_tickers(tx.clone(), generation))); }
                        if directories.is_empty() && now >= next_directory {
                            let binance = Arc::clone(&self.binance);
                            directories.spawn(async move { binance.directory(45_000).await });
                            next_directory = now + 60_000;
                        }
                        for row in self.store.signals()? {
                            if let (Some(id), Some(symbol), Some(time)) = (row["id"].as_str(), row["signal"]["symbol"].as_str(), row["signal"]["time"].as_i64()) {
                                self.start_watch(symbol, time)?;
                                self.store.finish_signal(id, &self.owner)?;
                            }
                        }
                        self.expire_watches(now)?;
                        self.first_scores.retain(|_, (_, score)| score.has_changed().is_ok());
                        self.first_openings.retain(|_, signal| !signal.is_closed());
                    }
                    if now >= next_prune {
                        self.store.prune(now)?;
                        next_prune = now + WATCH_DURATION;
                    }
                }
                frame = frames.recv() => match frame {
                    Some((epoch, _)) if epoch != generation => {},
                    Some((_, Feed::Tickers(tickers))) => {
                        self.held = self.store.active_symbols()?;
                        for Ticker { symbol, sample } in tickers {
                            if let Some(contract) = contracts.get(&symbol) {
                                self.observe(contract, sample)?;
                                self.quote_watch(&symbol, sample)?;
                                last_quote_at = Some(last_quote_at.map_or(sample.time, |time| time.max(sample.time)));
                            }
                        }
                    }
                    Some((_, Feed::Disconnected)) => {
                        spike_log::system("ticker_stream", "disconnected", json!({"lastQuoteAtMs":last_quote_at}));
                        last_quote_at = None;
                        self.clear_window(true)?;
                    }
                    None => break,
                },
                next = feeds.join_next_with_id(), if !feeds.is_empty() => {
                    if let Some(next) = next {
                        let id = match next { Ok((id, ())) => id, Err(error) => error.id() };
                        if feed.as_ref().is_some_and(|active| active.id() == id) { feed = None; }
                    }
                }
                updated = directories.join_next(), if !directories.is_empty() => match updated {
                    Some(Ok(Ok(directory))) => {
                        contracts = directory.contracts.into_iter().map(|contract| (contract.id.clone(), contract)).collect();
                    }
                    _ => next_directory = now_ms() + 5_000,
                },
                task = self.contexts.join_next(), if !self.contexts.is_empty() => {
                    if let Some(Ok((id, context))) = task { self.store.save_context(&id, &context)?; }
                }
                task = self.evaluations.join_next(), if !self.evaluations.is_empty() => {
                    if let Some(task) = task { report_evaluation(task); }
                }
                task = self.openings.join_next(), if !self.openings.is_empty() => {
                    if let Some(task) = task { report_evaluation(task); }
                }
            }
            if self.contexts.is_empty() {
                if let Some((id, symbol, time)) = self.context_queue.pop_front() {
                    let binance = Arc::clone(&self.binance);
                    self.contexts
                        .spawn(async move { (id, json!(binance.ratios(&symbol, time).await)) });
                }
            }
        }
        Ok(())
    }

    fn restore_rounds(&mut self, now: i64) -> Result<()> {
        self.held = self.store.active_symbols()?;
        for row in self.store.alert_rounds()? {
            let event = &row["event"];
            let Some(symbol) = event["symbol"].as_str() else { continue; };
            let Some(time) = row["confirmedAt"].as_i64() else { continue; };
            if !self.held.contains(symbol) && now - time >= i64::from(self.rule.observation.minutes) * 60_000 {
                continue;
            }
            if let Some(window) = PriceWindow::restore(event, time, self.rule.observation) {
                self.windows.insert(symbol.to_owned(), window);
            }
        }
        Ok(())
    }

    fn clear_window(&mut self, keep_series: bool) -> Result<()> {
        self.first_openings.clear();
        if !keep_series { self.first_scores.clear(); }
        self.windows.retain(|_, window| keep_series && window.has_confirmed_series());
        self.store.interrupt_spikes(&self.owner)
    }

    fn observe(&mut self, contract: &Contract, sample: Sample) -> Result<()> {
        let window = self.windows.entry(contract.id.clone()).or_default();
        let observing = window.has_confirmed_series();
        let observation = window.observe_position(sample, self.rule, self.held.contains(&contract.id));
        if observing && !window.has_confirmed_series() {
            self.first_openings.remove(&contract.id);
        }
        let Some(movement) = observation else { return Ok(()); };
        self.record_trigger(&contract.id, movement);
        let first = movement.observation_minutes.is_none();
        let confirmed_at = self.confirm(contract, movement, now_ms())?;
        if first {
            self.windows.get_mut(&contract.id).expect("observed price window")
                .finish_first(movement, self.rule.observation, confirmed_at);
        }
        Ok(())
    }

    fn record_trigger(&self, symbol: &str, movement: Move) {
        SpikeTrace::new(symbol, movement.sample.time).event("price_trigger", "detected", json!({
            "roundId": round_id(symbol, movement), "level": movement.level,
            "price": movement.sample.price, "referencePrice": movement.previous,
            "changePercent": movement.change, "thresholdPercent": movement.threshold,
            "windowSeconds": self.rule.seconds, "autoTrade": self.rule.continuation.auto_trade,
        }));
    }

    fn event(&self, symbol: &str, movement: Move) -> Value {
        let mut event = json!({"symbol":symbol,"time":movement.sample.time,"level":movement.level,"seconds":self.rule.seconds,
            "previous":movement.previous,"originalReference":movement.original_reference,
            "price":movement.sample.price,"change":movement.change,"threshold":movement.threshold,
            "roundId":round_id(symbol, movement)});
        if let Some(minutes) = movement.observation_minutes {
            event["observationMinutes"] = json!(minutes);
        }
        event
    }

    fn confirm(
        &mut self,
        contract: &Contract,
        movement: Move,
        confirmed_at: i64,
    ) -> Result<Option<i64>> {
        let symbol = &contract.id;
        let mut event = self.event(symbol, movement);
        let threshold = movement.threshold;
        let time = movement.sample.time;
        let trace = SpikeTrace::new(symbol, time);
        let first = movement.observation_minutes.is_none();
        let auto_open = first && self.rule.continuation.auto_trade;
        let mut paused_until = self.store.spike_opening_paused_until(symbol, confirmed_at)?;
        let check: Result<bool> = self.evaluator.candles.as_ref()
            .ok_or_else(|| "K 线数据库不可用。".into())
            .and_then(|candles| candles.drawdown_triggered(contract, confirmed_at));
        if matches!(check, Ok(true)) {
            paused_until = paused_until.max(Some(confirmed_at + DRAWDOWN_PAUSE_MS));
        } else if let Err(error) = &check {
            trace.event("drawdown_check", "unavailable", json!({"error":error.to_string()}));
        }
        let can_open = auto_open && paused_until.is_none() && check.is_ok();
        let id = format!(
            "market-spike:{symbol}:{time}:{}:{threshold}:{}",
            self.rule.seconds, movement.level
        );
        event["kind"] = json!("market-spike");
        if first {
            event["marketStateLookbackHours"] = json!(self.rule.continuation.lookback_hours);
            event["observationUpPercent"] = json!(self.rule.observation.up_percent);
        }
        if let Some(until) = paused_until {
            event["openingOrder"] = json!({"status":"drawdown-paused","pausedUntil":until,"error":DRAWDOWN_PAUSE_REASON});
        } else if can_open {
            event["openingOrder"] = json!({"status":"pending"});
        } else if auto_open {
            event["openingOrder"] = json!({"status":"failed","error":"跌幅保护所需的 K 线暂未齐备，跳过本次开仓。"});
        }
        let can_queue = self.evaluations.len() < MAX_EVALUATIONS;
        event["continuation"] = json!({"status":if can_queue { "pending" } else { "queue-skipped" }});
        if !can_queue {
            event["continuation"]["issue"] = json!({"reason":"evaluation-queue-full"});
        }
        let confirm = trace.stage("confirm_alert");
        let saved = self
            .store
            .confirm(&id, &event, self.rule, &self.owner, self.version, confirmed_at);
        let status = match &saved {
            Ok(true) => "confirmed",
            Ok(false) => "interrupted",
            Err(_) => "failed",
        };
        confirm.finish(status, json!({
            "alertId": id, "roundId": event["roundId"],
            "evaluationQueued": can_queue, "pendingEvaluations": self.evaluations.len(),
            "evaluationLimit":MAX_EVALUATIONS,
            "error":saved.as_ref().err().map(ToString::to_string),
        }));
        if saved? {
            trace.snapshot("alert_confirmed", "confirmed", json!({
                "alertId":id,"roundId":event["roundId"],"confirmedAtMs":confirmed_at,
                "alert":event,
                "settings":{"autoTrade":self.rule.continuation.auto_trade,"up":self.rule.up,
                    "marketStateLookbackHours":self.rule.continuation.lookback_hours},
            }));
            let mut spike = self.event(symbol, movement);
            spike["status"] = json!("alerted");
            self.store.record_spike(&spike)?;
            trace.event("alert", "alerted", json!({"roundId":spike["roundId"], "level":movement.level}));
            let round_id = round_id(symbol, movement);
            let opening = if can_open {
                let (complete, opening) = oneshot::channel();
                let (signal, active_round) = watch::channel(());
                self.first_openings.insert(symbol.clone(), signal);
                let evaluator = Arc::clone(&self.evaluator);
                let alert_id = id.clone();
                let owner = self.owner.clone();
                let round = round_id.clone();
                let contract = contract.clone();
                let rule = self.rule;
                let version = self.version;
                self.openings.spawn(async move {
                    let result = evaluator.open_first(&alert_id, &owner, version, rule, &contract, movement, &round, active_round).await;
                    let _ = complete.send(());
                    result
                });
                Some(opening)
            } else { None };
            if can_queue {
                let evaluator = Arc::clone(&self.evaluator);
                let source = if first {
                    let (publish, score) = watch::channel(None);
                    self.first_scores.insert(symbol.clone(), (time, score));
                    MarketStateSource::First { baseline_percent: threshold, publish }
                } else {
                    let pending = self.first_scores.get(symbol)
                        .filter(|(time, _)| *time == movement.first_trigger_time)
                        .map(|(_, score)| score.clone());
                    MarketStateSource::Upgrade(pending)
                };
                let evaluation = Evaluation {
                    id: id.clone(), round_id, contract: contract.clone(), trigger_time: time,
                    first_trigger_time: movement.first_trigger_time,
                    rule: self.rule, owner: self.owner.clone(), version: self.version, level: movement.level, source,
                };
                self.evaluations.spawn(async move {
                    let symbol = evaluation.contract.id.clone();
                    let trace = SpikeTrace::new(&symbol, evaluation.trigger_time);
                    trace.measure_result("evaluation_task", evaluator.evaluate(evaluation, opening)).await
                });
            }
            self.start_watch(symbol, time)?;
            self.store.finish_signal(&id, &self.owner)?;
            if self.context_queue.len() < CONTEXT_QUEUE_LIMIT {
                self.context_queue.push_back((id, symbol.to_owned(), time));
            } else {
                self.store.save_context(&id, &json!("queue-skipped"))?;
            }
            return Ok(Some(confirmed_at));
        }
        Ok(None)
    }

    fn start_watch(&mut self, symbol: &str, time: i64) -> Result<()> {
        if !is_spike_symbol(symbol) {
            return Ok(());
        }
        let now = now_ms();
        let after = self
            .windows
            .get(symbol)
            .and_then(PriceWindow::latest)
            .map_or(time, |sample| sample.time);
        let watch = Watch {
            signal_time: time,
            expires: now + WATCH_DURATION,
            after,
            quote: None,
        };
        if let Some(current) = self.watches.get_mut(symbol) {
            if current.signal_time >= time {
                return Ok(());
            }
            current.signal_time = time;
            current.expires = watch.expires;
            return self.store.save_watch(
                &current.snapshot(
                    symbol,
                    if current.quote.is_some() {
                        "watching"
                    } else {
                        "starting"
                    },
                ),
                &self.owner,
                self.version,
            );
        }
        if self.watches.len() >= MAX_WATCHES {
            let mut failed = watch.snapshot(symbol, "failed");
            failed["failure"] = json!("capacity");
            return self.store.save_watch(&failed, &self.owner, self.version);
        }
        self.store.save_watch(
            &watch.snapshot(symbol, "starting"),
            &self.owner,
            self.version,
        )?;
        self.watches.insert(symbol.to_owned(), watch);
        Ok(())
    }

    fn quote_watch(&mut self, symbol: &str, sample: Sample) -> Result<()> {
        let Some(watch) = self
            .watches
            .get_mut(symbol)
            .filter(|watch| sample.time > watch.after)
        else {
            return Ok(());
        };
        let (_, low, high) = watch.quote.unwrap_or((sample, sample.price, sample.price));
        watch.quote = Some((sample, low.min(sample.price), high.max(sample.price)));
        watch.after = sample.time;
        self.store.save_watch(
            &watch.snapshot(symbol, "watching"),
            &self.owner,
            self.version,
        )
    }

    fn expire_watches(&mut self, now: i64) -> Result<()> {
        let expired: Vec<_> = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.expires <= now)
            .map(|(symbol, _)| symbol.clone())
            .collect();
        for symbol in expired {
            if let Some(watch) = self.watches.remove(&symbol) {
                self.store.save_watch(
                    &watch.snapshot(&symbol, "finished"),
                    &self.owner,
                    self.version,
                )?;
            }
        }
        Ok(())
    }
}

fn round_id(symbol: &str, movement: Move) -> String {
    format!("{symbol}:{}:{}", movement.threshold.signum(), movement.first_trigger_time)
}

fn report_evaluation(job: std::result::Result<Result<()>, tokio::task::JoinError>) {
    match job {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("Market spike evaluation failed: {error}"),
        Err(error) => eprintln!("Market spike evaluation worker failed: {error}"),
    }
}

const MARKET_STREAM: &str = "wss://fstream.binance.com/market/ws/!miniTicker@arr";
const MAX_MARKET_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) type MarketSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn watch_tickers(tx: mpsc::Sender<(u64, Feed)>, generation: u64) {
    loop {
        // Read the original exchange frame. The generated Pro venue wrappers
        // currently fail to dispatch this stream and can overflow the stack.
        if let Ok(Ok(mut connection)) =
            tokio::time::timeout(Duration::from_secs(10), connect_market_stream(MARKET_STREAM)).await
        {
            while let Ok(Some(tickers)) =
                tokio::time::timeout(Duration::from_secs(15), next_market_frame(&mut connection))
                    .await
            {
                let now = now_ms();
                let ticks = tickers
                    .iter()
                    .filter_map(|ticker| {
                        let (symbol, sample) = ticker_sample(ticker, now)?;
                        Some(Ticker { symbol, sample })
                    })
                    .collect();
                if tx.send((generation, Feed::Tickers(ticks))).await.is_err() {
                    return;
                }
            }
        }
        if tx.send((generation, Feed::Disconnected)).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

pub(crate) async fn connect_market_stream(url: &str) -> Result<MarketSocket> {
    let config = Some(WebSocketConfig {
        max_message_size: Some(MAX_MARKET_MESSAGE_BYTES),
        max_frame_size: Some(MAX_MARKET_MESSAGE_BYTES),
        ..WebSocketConfig::default()
    });
    let destination = reqwest::Url::parse(url)?;
    let host = destination.host_str().ok_or("Missing WebSocket host")?;
    let Some(proxy) = outbound_proxy().filter(|_| !no_proxy_market_host(host)) else {
        return Ok(
            tokio_tungstenite::connect_async_with_config(url, config, false)
                .await?
                .0,
        );
    };
    let proxy = reqwest::Url::parse(&proxy)?;
    if proxy.scheme() != "http" || !proxy.username().is_empty() || proxy.password().is_some() {
        return Err("The market WebSocket requires a direct connection or an unauthenticated HTTP CONNECT proxy".into());
    }
    let mut tunnel = TcpStream::connect((
        proxy.host_str().ok_or("Missing proxy host")?,
        proxy.port_or_known_default().ok_or("Missing proxy port")?,
    ))
    .await?;
    tunnel
        .write_all(
            format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let mut reply = Vec::with_capacity(512);
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() == 8_192 {
            return Err("Invalid HTTP CONNECT response".into());
        }
        reply.push(tunnel.read_u8().await?);
    }
    let status = std::str::from_utf8(&reply)?
        .lines()
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1));
    if status != Some("200") {
        return Err("HTTP CONNECT proxy rejected the market WebSocket".into());
    }
    Ok(
        tokio_tungstenite::client_async_tls_with_config(url, tunnel, config, None)
            .await?
            .0,
    )
}

fn no_proxy_market_host(host: &str) -> bool {
    std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .is_ok_and(|entries| {
            entries.split(',').map(str::trim).any(|entry| {
                let domain = entry
                    .strip_suffix(":443")
                    .unwrap_or(entry)
                    .trim_start_matches('.');
                domain == "*"
                    || host.eq_ignore_ascii_case(domain)
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
        })
}

async fn next_market_frame(socket: &mut MarketSocket) -> Option<Vec<Value>> {
    while let Some(frame) = socket.next().await {
        match frame.ok()? {
            Message::Text(text) => {
                if let Ok(ticks) = serde_json::from_str(&text) {
                    return Some(ticks);
                }
            }
            Message::Ping(_) => socket.flush().await.ok()?,
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

fn is_spike_symbol(symbol: &str) -> bool {
    !matches!(symbol, "BTCUSDT" | "ETHUSDT")
}

fn ticker_sample(raw: &Value, now: i64) -> Option<(String, Sample)> {
    let symbol = raw["s"].as_str()?;
    if raw["e"] != "24hrMiniTicker" || raw["st"].as_i64() == Some(2) || !is_spike_symbol(symbol) {
        return None;
    }
    let time = raw["E"].as_i64()?;
    let price = number(&raw["c"])?;
    if !(now - MAX_MARKET_QUOTE_AGE_MS..=now + 5_000).contains(&time) || !price.is_finite() || price <= 0.0 {
        return None;
    }
    Some((symbol.to_owned(), Sample { time, price }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candles::{CandleStore, HOUR_MS};

    #[tokio::test]
    async fn drawdown_pauses_new_entries_but_keeps_rebound_alerts() {
        let path = std::env::temp_dir().join(format!("playground-alert-candles-{}.sqlite", Uuid::new_v4()));
        let candles = Arc::new(CandleStore::open(&path).unwrap());
        let midnight = 40 * HOUR_MS;
        let now = midnight + 4_000;
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute("INSERT INTO candle_1h_live VALUES ('SOLUSDT', ?, 100, 100, 89, 89, ?)",
            [midnight, now]).unwrap();
        let store = Arc::new(Store::open_memory().unwrap());
        let binance = Arc::new(Binance::new());
        let trader = Arc::new(crate::trading::Trader::new(
            crate::trading::Settings::from_lookup(|_| None), store.clone(), binance.clone(),
        ));
        let (_stop, stopped) = watch::channel(false);
        let evaluator = Arc::new(Evaluator {
            store: store.clone(), binance: binance.clone(), trader, stop: stopped,
            slots: tokio::sync::Semaphore::new(2), candles: Some(candles),
        });
        let mut monitor = Monitor::new(store.clone(), binance, evaluator);
        monitor.rule = Rule { enabled: true, up: 4.0, ..Rule::default() };
        monitor.rule.continuation.auto_trade = true;
        store.save_rule(monitor.rule).unwrap();
        assert!(store.heartbeat(&monitor.owner, "connected", now).unwrap());
        let contract = Contract {
            id: "SOLUSDT".into(), base: "SOL".into(), quote: "USDT".into(),
            kind: "swap".into(), onboard_at: 0,
        };
        monitor.observe(&contract, Sample { time: now - 3_000, price: 100.0 }).unwrap();
        monitor.observe(&contract, Sample { time: now - 2_000, price: 84.0 }).unwrap();
        assert_eq!(store.spike_opening_paused_until(&contract.id, now).unwrap(), None);
        let movement = monitor.windows.get_mut(&contract.id).unwrap()
            .observe(Sample { time: now, price: 89.0 }, monitor.rule).unwrap();
        assert_eq!(monitor.confirm(&contract, movement, now).unwrap(), Some(now));
        let round = format!("SOLUSDT:1:{now}");
        let alert = store.round_alert(&round, None).unwrap().unwrap();
        assert_eq!(alert["openingOrder"]["status"], "drawdown-paused");
        assert_eq!(alert["openingOrder"]["pausedUntil"], now + HOUR_MS);
        assert!(monitor.openings.is_empty());
        assert_eq!(monitor.evaluations.len(), 1);
        assert_eq!(store.spike_opening_paused_until("XRPUSDT", now).unwrap(), None);

        let later = now + 1_000;
        let window = monitor.windows.get_mut(&contract.id).unwrap();
        window.finish_first(movement, monitor.rule.observation, Some(now));
        let upgrade = window.observe(Sample { time: later, price: 94.0 }, monitor.rule).unwrap();
        assert_eq!(monitor.confirm(&contract, upgrade, later).unwrap(), Some(later));
        let alert = store.round_alert(&round, Some(later + 1)).unwrap().unwrap();
        assert_eq!(alert["openingOrder"]["status"], "drawdown-paused");
        assert_eq!(alert["openingOrder"]["pausedUntil"], later + DRAWDOWN_PAUSE_MS);
        assert!(monitor.openings.is_empty());
        monitor.evaluations.shutdown().await;
        drop(monitor);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn drawdown_rechecks_a_first_order_queued_before_the_drop() {
        let store = Arc::new(Store::open_memory().unwrap());
        let binance = Arc::new(Binance::new());
        let trader = Arc::new(crate::trading::Trader::new(
            crate::trading::Settings::from_lookup(|_| None), store.clone(), binance.clone(),
        ));
        let (_stop, stopped) = watch::channel(false);
        let evaluator = Arc::new(Evaluator {
            store: store.clone(), binance: binance.clone(), trader, stop: stopped,
            slots: tokio::sync::Semaphore::new(2), candles: Some(Arc::new(CandleStore::test_ready("SOLUSDT", now_ms()))),
        });
        let mut monitor = Monitor::new(store.clone(), binance, evaluator);
        monitor.rule = Rule { enabled: true, up: 4.0, ..Rule::default() };
        monitor.rule.continuation.auto_trade = true;
        store.save_rule(monitor.rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat(&monitor.owner, "connected", now).unwrap());
        let contract = Contract {
            id: "SOLUSDT".into(), base: "SOL".into(), quote: "USDT".into(),
            kind: "swap".into(), onboard_at: 0,
        };
        let trigger = now - 2_000;
        monitor.observe(&contract, Sample { time: trigger - 1_000, price: 100.0 }).unwrap();
        monitor.observe(&contract, Sample { time: trigger, price: 120.0 }).unwrap();
        let first = monitor.openings.len();
        assert_eq!(first, 1);
        let until = now + DRAWDOWN_PAUSE_MS;
        let pause = json!({"symbol":contract.id,"time":now,"openingOrder":{"status":"drawdown-paused","pausedUntil":until}});
        assert!(store.confirm("new-alert", &pause, monitor.rule, &monitor.owner, monitor.version, now).unwrap());
        monitor.evaluations.abort_all();
        monitor.openings.join_next().await.unwrap().unwrap().unwrap();
        let alert = store.round_alert(&format!("SOLUSDT:1:{trigger}"), None).unwrap().unwrap();
        assert_eq!(alert["openingOrder"]["status"], "drawdown-paused");
        assert_eq!(alert["openingOrder"]["pausedUntil"], until);
    }

    #[tokio::test]
    async fn upgrade_confirms_while_the_first_score_and_opening_are_pending() {
        let store = Arc::new(Store::open_memory().unwrap());
        let binance = Arc::new(Binance::new());
        let trader = Arc::new(crate::trading::Trader::new(
            crate::trading::Settings::from_lookup(|_| None), store.clone(), binance.clone(),
        ));
        let (_stop, stopped) = watch::channel(false);
        let evaluator = Arc::new(Evaluator {
            store: store.clone(), binance: binance.clone(), trader, stop: stopped,
            slots: tokio::sync::Semaphore::new(2), candles: Some(Arc::new(CandleStore::test_ready("SOLUSDT", now_ms()))),
        });
        let mut monitor = Monitor::new(store.clone(), binance, evaluator);
        monitor.rule = Rule { enabled: true, up: 4.0, ..Rule::default() };
        monitor.rule.continuation.auto_trade = true;
        store.save_rule(monitor.rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat(&monitor.owner, "connected", now).unwrap());
        let contract = Contract {
            id: "SOLUSDT".into(), base: "SOL".into(), quote: "USDT".into(),
            kind: "swap".into(), onboard_at: 0,
        };
        monitor.observe(&contract, Sample { time: now - 4_000, price: 100.0 }).unwrap();
        let trigger = now - 3_000;
        monitor.observe(&contract, Sample { time: trigger, price: 106.0 }).unwrap();
        let round = format!("{}:1:{trigger}", contract.id);
        let first = store.round_alert(&round, None).unwrap().unwrap();
        assert_eq!(first["observationUpPercent"], monitor.rule.observation.up_percent);
        assert_eq!(first["level"], 1);
        assert_eq!(first["threshold"], 4.0);
        assert!(first.get("marketStateBaselinePercent").is_none());
        assert_eq!(first["continuation"]["status"], "pending");
        assert_eq!(first["openingOrder"]["status"], "pending");
        assert!(first.get("volume").is_none());

        monitor.observe(&contract, Sample { time: trigger + 1_000, price: 107.12 }).unwrap();
        monitor.observe(&contract, Sample { time: trigger + 2_000, price: 106.0 }).unwrap();
        let upgrade = store.round_alert(&round, Some(now)).unwrap().unwrap();
        assert_eq!(upgrade["level"], 2);
        assert_eq!(upgrade["threshold"], 3.0);
        assert_eq!(upgrade["time"], trigger + 1_000);
        assert_eq!(upgrade["continuation"]["status"], "pending");
        assert!(upgrade.get("openingOrder").is_none());

        monitor.observe(&contract, Sample { time: now, price: 110.3336 }).unwrap();
        let latest = store.round_alert(&round, Some(now + 1)).unwrap().unwrap();
        assert_eq!(latest["level"], 3);
        assert_eq!(latest["time"], now);
        assert_eq!(latest["continuation"]["status"], "pending");
        assert!(latest.get("openingOrder").is_none());

        let first = store.round_alert(&round, None).unwrap().unwrap();
        assert_eq!(first["continuation"]["status"], "pending");
        assert_eq!(first["openingOrder"]["status"], "pending");
        assert_eq!(monitor.openings.len(), 1);
        assert_eq!(monitor.evaluations.len(), 3);
        assert_eq!(monitor.first_scores.len(), 1);

        let old_opening = monitor.first_openings[&contract.id].subscribe();
        monitor.observe(&contract, Sample { time: now + 1, price: 100.0 }).unwrap();
        assert!(old_opening.has_changed().is_ok());
        monitor.observe(&contract, Sample { time: now + 2, price: 105.0 }).unwrap();
        assert_eq!(monitor.openings.len(), 1);
        monitor.windows.clear();
        monitor.restore_rounds(now + 3).unwrap();
        assert!(monitor.windows[&contract.id].has_confirmed_series());
        let new_opening = monitor.first_openings[&contract.id].subscribe();
        assert!(new_opening.has_changed().is_ok());
        assert!(old_opening.has_changed().is_ok());
        monitor.clear_window(true).unwrap();
        assert!(new_opening.has_changed().is_err());
    }

    #[test]
    fn reads_raw_mini_ticker_for_monitored_usdt_contracts() {
        let packet =
            |symbol: &str, kind| json!({"e":"24hrMiniTicker","s":symbol,"E":50_000,"st":kind,"c":"102.5"});
        assert_eq!(
            ticker_sample(&packet("SOLUSDT", 1), 60_000),
            Some((
                "SOLUSDT".into(),
                Sample {
                    time: 50_000,
                    price: 102.5
                }
            ))
        );
        assert!(ticker_sample(&packet("SOLUSDT", 2), 60_000).is_none());
        assert!(ticker_sample(&packet("SOLUSDT", 1), 70_000).is_none());
        assert!(ticker_sample(&packet("BTCUSDT", 1), 60_000).is_none());
        assert!(ticker_sample(&packet("ETHUSDT", 1), 60_000).is_none());
    }
}
