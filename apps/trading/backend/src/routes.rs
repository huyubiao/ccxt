use std::sync::Arc;

use axum::extract::{rejection::JsonRejection, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use crate::binance::{number, Binance, Endpoint};
use crate::candles::CandleWarmup;
use crate::clock::{beijing_day_start, DAY_MS};
use crate::markets::{Exchange, Kind, MarketError, Markets};
use crate::notifications::{format_test, Notifier};
use crate::now_ms;
use crate::store::{Store, ALERT_HISTORY_LIMIT};
use crate::strategy::Rule;
use crate::trading::{PositionRequest, Trader};

#[derive(Clone)]
struct Service {
    binance: Arc<Binance>,
    markets: Arc<Markets>,
    store: Option<Arc<Store>>,
    notifier: Arc<Notifier>,
    liquidation: Arc<crate::liquidation::Loader>,
    research: Arc<crate::research::Research>,
    holders: Arc<crate::holders::Holders>,
    trader: Option<Arc<Trader>>,
    candle_warmup: tokio::sync::watch::Receiver<CandleWarmup>,
}

pub fn router(
    binance: Arc<Binance>,
    store: Option<Arc<Store>>,
    notifier: Arc<Notifier>,
    trader: Option<Arc<Trader>>,
    token: Option<Arc<str>>,
    candle_warmup: tokio::sync::watch::Receiver<CandleWarmup>,
) -> crate::store::Result<Router> {
    let markets = Arc::new(Markets::new(Arc::clone(&binance))?);
    let research = Arc::new(crate::research::Research::new(Arc::clone(&markets))?);
    let liquidation = Arc::new(crate::liquidation::Loader::new(
        Arc::clone(&markets),
        Arc::clone(&research),
    )?);
    let holders = Arc::new(crate::holders::Holders::new(
        Arc::clone(&markets),
        Arc::clone(&research),
    ));
    let local = Router::new()
        .route(
            "/api/markets/background-monitor",
            get(monitor_status).put(monitor_rule).delete(monitor_delete),
        )
        .route(
            "/api/strategy-notifications",
            get(notification_status)
                .put(notification_settings)
                .post(notification_send),
        )
        .route("/api/trading", get(trading_status).delete(trading_delete))
        .route("/api/trading/account", axum::routing::put(trading_account))
        .route("/api/trading/close", post(trading_close))
        .route("/api/trading/position", post(trading_position))
        .route_layer(middleware::from_fn_with_state(token, require_local_token));
    let app = Router::new()
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/markets/contracts", get(contracts))
        .route("/api/markets/contract-market-caps", get(contract_caps))
        .route("/api/markets/fundamentals", get(fundamentals))
        .route("/api/markets/holders", get(holders_route))
        .route("/api/markets/alert-context", get(alert_context))
        .route("/api/markets/directory", get(directory))
        .route("/api/markets/ticker", get(ticker))
        .route("/api/markets/order-book", get(order_book))
        .route("/api/markets/funding-rates", get(funding_rates))
        .route("/api/markets/volume", get(volume))
        .route("/api/markets/liquidations", get(liquidations))
        .merge(local)
        .with_state(Service {
            binance,
            markets,
            store,
            notifier,
            liquidation,
            research,
            holders,
            trader,
            candle_warmup,
        });
    Ok(app)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarketQuery {
    exchange: Option<String>,
    market: Option<String>,
    symbol: Option<String>,
    closed_marks: Option<String>,
    view: Option<String>,
}

impl MarketQuery {
    fn exchange(&self) -> Option<Exchange> {
        match self.exchange.as_deref() {
            None | Some("binance") => Some(Exchange::Binance),
            Some("okx") => Some(Exchange::Okx),
            _ => None,
        }
    }

    fn kind(&self) -> Option<Kind> {
        match self.market.as_deref() {
            None | Some("futures") => Some(Kind::Futures),
            Some("spot") => Some(Kind::Spot),
            Some("alpha") => Some(Kind::Alpha),
            _ => None,
        }
    }

    fn symbol(&self) -> Option<&str> {
        self.symbol
            .as_deref()
            .filter(|symbol| !symbol.is_empty() && symbol.encode_utf16().count() <= 80)
    }
}

async fn directory(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(exchange) = query.exchange() else {
        return error(StatusCode::BAD_REQUEST, "未知的交易平台。");
    };
    no_store(Json(state.markets.directory(exchange).await).into_response())
}

async fn contract_caps(State(state): State<Service>) -> Response {
    match state.research.contract_caps().await {
        Ok(value) => no_store(Json(value).into_response()),
        Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法同步合约流通市值。"),
    }
}

async fn fundamentals(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol() else {
        return error(StatusCode::BAD_REQUEST, "请选择币安合约。");
    };
    let result = match state
        .markets
        .instrument(Exchange::Binance, Kind::Futures, symbol)
        .await
    {
        Ok(pair) => state.research.overview(&pair).await,
        Err(error) => Err(error),
    };
    market_response(result, "该合约已不在目录中。", "币种资料暂时无法同步。")
}

async fn holders_route(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol().filter(|symbol| {
        symbol
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    }) else {
        return error(StatusCode::BAD_REQUEST, "请选择币安 USDT 永续合约。");
    };
    let result = match state
        .markets
        .instrument(Exchange::Binance, Kind::Futures, symbol)
        .await
    {
        Ok(pair) => Ok(state.holders.response(&pair).await),
        Err(error) => Err(error),
    };
    market_response(result, "找不到此合约。", "暂时无法获取持币地址资料。")
}

async fn ticker(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(((exchange, kind), symbol)) = query.exchange().zip(query.kind()).zip(query.symbol())
    else {
        return error(StatusCode::BAD_REQUEST, "请从列表选择一个交易对。");
    };
    market_response(
        state.markets.ticker(exchange, kind, symbol).await,
        "这个交易对已不在可交易列表中，请重新选择。",
        "暂时无法取得行情，请稍后重试。",
    )
}

async fn order_book(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some((exchange, symbol)) = query.exchange().zip(query.symbol()) else {
        return error(StatusCode::BAD_REQUEST, "请选择永续合约。");
    };
    market_response(
        state.markets.book(exchange, symbol).await,
        "找不到该永续合约。",
        "订单簿暂不可用。",
    )
}

async fn funding_rates(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some((exchange, symbol)) = query.exchange().zip(query.symbol()) else {
        return error(StatusCode::BAD_REQUEST, "请选择永续合约。");
    };
    market_response(
        state.markets.funding(exchange, symbol).await,
        "找不到该永续合约。",
        "资金费率暂不可用。",
    )
}

async fn liquidations(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(symbol) = query.symbol() else {
        return error(StatusCode::BAD_REQUEST, "请选择币安合约。");
    };
    if query.closed_marks.as_deref() != Some("1") {
        use crate::liquidation::{LoadError, HISTORY_UNAVAILABLE, MARGIN_UNAVAILABLE};
        let unavailable = || error(StatusCode::BAD_GATEWAY, "币安强平风险图暂不可用。");
        let pair = match state
            .markets
            .instrument(Exchange::Binance, Kind::Futures, symbol)
            .await
        {
            Ok(pair) => pair,
            Err(MarketError::Missing) => return error(StatusCode::NOT_FOUND, "找不到该币安合约。"),
            Err(_) => return unavailable(),
        };
        return match state.liquidation.levels(&pair).await {
            Ok(model) => no_store(Json(model).into_response()),
            Err(LoadError::History) => error(StatusCode::BAD_GATEWAY, HISTORY_UNAVAILABLE),
            Err(LoadError::Margin) => error(StatusCode::SERVICE_UNAVAILABLE, MARGIN_UNAVAILABLE),
            Err(LoadError::Upstream) => unavailable(),
        };
    }
    let unavailable = || error(StatusCode::BAD_GATEWAY, "币安标记价 K 线暂不可用。");
    match state.binance.contract(symbol).await {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::NOT_FOUND, "找不到该币安合约。"),
        Err(_) => return unavailable(),
    }
    let step = 5 * 60_000;
    let boundary = now_ms().div_euclid(step) * step;
    let rows: Result<Vec<Vec<Value>>, _> = state
        .binance
        .get(
            Endpoint::MarkKlines,
            json!({"symbol": symbol, "interval": "5m", "limit": 49, "endTime": boundary - 1}),
        )
        .await;
    let Ok(rows) = rows else {
        return unavailable();
    };
    let bars: Vec<_> =
        rows.iter()
            .filter_map(|row| {
                let time = row.first()?.as_i64()?;
                let open = number(row.get(1)?)?;
                let high = number(row.get(2)?)?;
                let low = number(row.get(3)?)?;
                let close = number(row.get(4)?)?;
                (time % step == 0
                && time <= boundary - step
                && low > 0.0
                && high >= low
            && (low..=high).contains(&close) && (low..=high).contains(&open))
            .then(|| json!({"time": time, "open": open, "high": high, "low": low, "close": close}))
            })
            .collect();
    no_store(Json(bars).into_response())
}

fn market_response(
    result: Result<Value, MarketError>,
    missing: &str,
    unavailable: &str,
) -> Response {
    match result {
        Ok(value) => no_store(Json(value).into_response()),
        Err(MarketError::Missing) => error(StatusCode::NOT_FOUND, missing),
        Err(MarketError::RateLimit) => error(
            StatusCode::TOO_MANY_REQUESTS,
            "交易所暂时限制了请求频率，请稍后重试。",
        ),
        Err(MarketError::Unavailable) => error(StatusCode::BAD_GATEWAY, unavailable),
    }
}

async fn volume(State(state): State<Service>, Query(query): Query<MarketQuery>) -> Response {
    let Some(((exchange, kind), symbol)) = query.exchange().zip(query.kind()).zip(query.symbol())
    else {
        return error(StatusCode::BAD_REQUEST, "请从列表选择一个交易对。");
    };
    let result = match state.markets.instrument(exchange, kind, symbol).await {
        Ok(pair) => crate::volume::response(&state.markets, &pair, query.view.as_deref()).await,
        Err(error) => Err(error),
    };
    if matches!(result, Err(MarketError::RateLimit)) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "交易所暂时限制了请求频率，稍后会自动重试。",
        );
    }
    market_response(
        result,
        "这个交易对已不在可交易列表中。",
        "暂时无法取得成交额，稍后会自动重试。",
    )
}

async fn contracts(State(Service { binance, .. }): State<Service>) -> Response {
    match binance.directory(0).await {
        Ok(directory) => no_store(Json(directory).into_response()),
        Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法同步币安合约列表。"),
    }
}

#[derive(Deserialize)]
struct AlertQuery {
    symbol: Option<String>,
    view: Option<String>,
    time: Option<String>,
}

async fn alert_context(
    State(Service { binance, .. }): State<Service>,
    Query(query): Query<AlertQuery>,
) -> Response {
    let invalid = || error(StatusCode::BAD_REQUEST, "无效的告警参数。");
    let Some(symbol) = query
        .symbol
        .as_deref()
        .filter(|symbol| valid_symbol(symbol))
    else {
        return invalid();
    };
    let Some(time) = query
        .time
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return invalid();
    };
    let now = now_ms();
    if query.view.as_deref() == Some("day-open") {
        if time <= 0 || time > now || time != beijing_day_start(time) {
            return invalid();
        }
        return match binance
            .day_open(symbol, time, (time + DAY_MS - 1).min(now))
            .await
        {
            Ok(open) => {
                let mut response = Json(json!({"open": open})).into_response();
                if open.is_some() {
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, max-age=86400"),
                    );
                }
                response
            }
            Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法取得告警行情。"),
        };
    }
    if !matches!(query.view.as_deref(), None | Some("ratios"))
        || !(now - 3_600_000..=now + 5_000).contains(&time)
    {
        return invalid();
    }
    match binance.contract(symbol).await {
        Ok(Some(_)) => no_store(Json(binance.ratios(symbol, time).await).into_response()),
        Ok(None) => error(StatusCode::NOT_FOUND, "找不到此合约。"),
        Err(_) => error(StatusCode::BAD_GATEWAY, "暂时无法取得告警行情。"),
    }
}

async fn require_local_token(
    State(token): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if headers.get(header::ORIGIN).is_none()
        && token
            .as_deref()
            .zip(provided)
            .is_some_and(|(expected, provided)| {
                bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
            })
    {
        return next.run(request).await;
    }
    if request.uri().path() == "/api/strategy-notifications" {
        return notification_response(StatusCode::FORBIDDEN, "forbidden");
    }
    no_store(error(
        StatusCode::FORBIDDEN,
        "后台监控仅在本地设置模式下可管理。",
    ))
}

async fn monitor_status(State(state): State<Service>) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "后台监控仅在本地设置模式下可管理。");
    };
    store_response(move || monitor_snapshot(&store, &state.candle_warmup), "无法读取后台监控记录。").await
}

fn monitor_snapshot(store: &Store, warmup: &tokio::sync::watch::Receiver<CandleWarmup>) -> crate::store::Result<Value> {
    let mut status = store.status(now_ms())?;
    status["scoreOnlyEntry"] = json!(true);
    status["candleWarmup"] = json!(*warmup.borrow());
    Ok(status)
}

async fn monitor_rule(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "当前请求无法修改后台监控设置。");
    };
    if !has_json(&headers) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 规则。");
    }
    if body_too_large(&body) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。");
    }
    let rule = body.ok().and_then(|Json(value)| {
        let revision = value["accountRevision"].as_str().and_then(|revision| uuid::Uuid::parse_str(revision).ok());
        Rule::from_settings(value)
            .ok()
            .filter(|rule| rule.is_valid())
            .map(|rule| (rule, revision))
    });
    let Some((rule, revision)) = rule else {
        return error(
            StatusCode::BAD_REQUEST,
            "请检查告警时间窗口、上涨幅度和观察期。基础补仓金额至少为 5 USDT，最高投入金额不得低于基础补仓金额。",
        );
    };
    if rule.enabled && !state.candle_warmup.borrow().ready
        && (rule.continuation.auto_trade || !store.rule().is_ok_and(|current| current.enabled))
    {
        let warmup = *state.candle_warmup.borrow();
        let reason = format!("正在补齐 24 根已收盘小时线、60 根已收盘分钟线和两个周期的当前 K 线，已完成 {}/{} 个币种，补齐后才能启用策略。",
            warmup.complete, warmup.total);
        return no_store(error(StatusCode::CONFLICT, &reason));
    }
    if rule.continuation.auto_trade {
        let (Some(trader), Some(revision)) = (state.trader, revision) else {
            return no_store(error(StatusCode::BAD_REQUEST, "请连接币安账号后再保存自动下单设置。"));
        };
        if let Err(message) = trader.save_automatic_rule(rule, revision, &state.candle_warmup).await {
            return no_store(error(StatusCode::BAD_REQUEST, &message));
        }
        return store_response(move || monitor_snapshot(&store, &state.candle_warmup), "无法读取后台监控记录。").await;
    }
    store_response(
        move || {
            {
                let warmup = state.candle_warmup.borrow();
                if rule.enabled && !warmup.ready {
                    // Allow turning off automatic trading during a directory refresh.
                    // A concurrent stop must still prevent this request from restarting monitoring.
                    store.save_rule_guarded(rule, |previous| {
                        if previous.is_some_and(|current| current.enabled) { Ok(()) }
                        else { Err("正在补齐 K 线。".into()) }
                    })?;
                } else {
                    store.save_rule(rule)?;
                }
            }
            monitor_snapshot(&store, &state.candle_warmup)
        },
        "无法保存后台监控设置。",
    )
    .await
}

async fn monitor_delete(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(store) = state.store else {
        return error(StatusCode::FORBIDDEN, "当前请求无法删除监控记录。");
    };
    if !has_json(&headers) {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "需要 JSON 格式的监控记录。",
        );
    }
    if body_too_large(&body) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。");
    }
    let body = body.map(|Json(value)| value).unwrap_or_default();
    if let Some(watches) = body.get("autoOrderWatches") {
        let Some(rows) = watches
            .as_array()
            .filter(|rows| {
                !rows.is_empty()
                    && rows.iter().all(|row| {
                        text_within(&row["symbol"], 80)
                            && text_within(&row["strategy"]["id"], 80)
                            && valid_record_time(&row["time"])
                    })
            })
            .cloned()
        else {
            return error(StatusCode::BAD_REQUEST, "请选择有效的自动下单任务记录。");
        };
        return store_response(
            move || {
                store.delete_watches(&rows)?;
                monitor_snapshot(&store, &state.candle_warmup)
            },
            "无法删除自动下单任务记录。",
        )
        .await;
    }
    let Some(rows) = body
        .as_array()
        .filter(|rows| {
            !rows.is_empty()
                && rows.len() <= ALERT_HISTORY_LIMIT as usize
                && rows.iter().all(|row| {
                    text_within(&row["symbol"], 64)
                        && valid_record_time(&row["time"])
                        && row["threshold"].as_f64().is_some()
                })
        })
        .cloned()
    else {
        return error(StatusCode::BAD_REQUEST, "请选择有效的告警记录。");
    };
    store_response(
        move || {
            store.delete_spikes(&rows)?;
            monitor_snapshot(&store, &state.candle_warmup)
        },
        "无法删除告警记录。",
    )
    .await
}

async fn notification_status(State(state): State<Service>) -> Response {
    notification_response(StatusCode::OK, state.notifier.status())
}

async fn notification_settings(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if !has_json(&headers) {
        return notification_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid-event");
    }
    if body_too_large(&body) {
        return notification_response(StatusCode::PAYLOAD_TOO_LARGE, "invalid-event");
    }
    let change = body.map(|Json(value)| value).unwrap_or_default();
    let status = state.notifier.save(&change).await;
    let code = match status {
        "ready" | "paused" => StatusCode::OK,
        "config-unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    notification_response(code, status)
}

async fn notification_send(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    if !has_json(&headers) {
        return notification_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid-event");
    }
    if body_too_large(&body) {
        return notification_response(StatusCode::PAYLOAD_TOO_LARGE, "invalid-event");
    }
    let event = body.map(|Json(value)| value).unwrap_or_default();
    let Some(message) = format_test(&event) else {
        return notification_response(StatusCode::BAD_REQUEST, "invalid-event");
    };
    let status = state.notifier.send(message).await;
    let code = match status {
        "invalid" | "config-unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "rate-limited" => StatusCode::TOO_MANY_REQUESTS,
        "failed" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::OK,
    };
    notification_response(code, status)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TradeQuery {
    history_offset: Option<u32>,
}

async fn trading_status(State(state): State<Service>, Query(query): Query<TradeQuery>) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    if let Some(offset) = query.history_offset {
        return store_response(move || trader.history_page(i64::from(offset)), "无法读取历史下单记录。").await;
    }
    no_store(Json(trader.status().await).into_response())
}

async fn trading_delete(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单记录仅可在本机删除。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的下单记录。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DeleteTrades {
        trade_ids: Vec<String>,
    }
    let Some(request) = body.ok()
        .and_then(|Json(value)| serde_json::from_value::<DeleteTrades>(value).ok())
        .filter(|request| !request.trade_ids.is_empty()
            && request.trade_ids.len() <= crate::trading::HISTORY_LIMIT as usize
            && request.trade_ids.iter().all(|id| !id.trim().is_empty() && id.encode_utf16().count() <= 200))
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择有效的下单记录。"));
    };
    match trader.delete_finished_trades(&request.trade_ids).await {
        Ok(true) => no_store(Json(json!({"deleted": true})).into_response()),
        Ok(false) => no_store(error(StatusCode::CONFLICT, "选中的交易仍在进行或同步，请稍后重试。")),
        Err(_) => no_store(error(StatusCode::INTERNAL_SERVER_ERROR, "无法删除下单记录。")),
    }
}

async fn trading_account(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "币安账号仅可在本机设置。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的账号设置。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let Some(change) = body.ok()
        .and_then(|Json(value)| serde_json::from_value::<crate::trading::AccountChange>(value).ok())
    else {
        return no_store(error(StatusCode::BAD_REQUEST, "币安账号设置格式无效。"));
    };
    match trader.change_account(change).await {
        Ok(()) => no_store(Json(trader.status().await).into_response()),
        Err(message) => no_store(error(StatusCode::UNPROCESSABLE_ENTITY, &message)),
    }
}

async fn trading_close(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "下单仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    let id = body.ok().and_then(|Json(value)| value["tradeId"].as_str().map(str::to_owned));
    let Some(id) = id.filter(|id| text_within(&json!(id), 200)) else {
        return no_store(error(StatusCode::BAD_REQUEST, "请选择要平仓的交易。"));
    };
    trading_response(trader.close(&id).await)
}

async fn trading_position(
    State(state): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Some(trader) = state.trader else {
        return no_store(error(StatusCode::FORBIDDEN, "交易操作仅在本地设置模式下可用。"));
    };
    if !has_json(&headers) {
        return no_store(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "需要 JSON 格式的请求。"));
    }
    if body_too_large(&body) {
        return no_store(error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大。"));
    }
    let request = body.ok().and_then(|Json(value)| {
        if !text_within(&value["tradeId"], 200) {
            return None;
        }
        serde_json::from_value::<PositionRequest>(value).ok()
    });
    let Some(request) = request else {
        return no_store(error(StatusCode::BAD_REQUEST, "请检查交易、账号、限价或止损止盈触发价。"));
    };
    trading_response(trader.manage_position(request).await)
}

fn trading_response(result: Result<Value, String>) -> Response {
    match result {
        Ok(trade) => no_store(Json(json!({"trade": trade})).into_response()),
        Err(message) => no_store(error(StatusCode::UNPROCESSABLE_ENTITY, &message)),
    }
}

fn notification_response(code: StatusCode, status: &str) -> Response {
    no_store((code, Json(json!({"status":status}))).into_response())
}

fn has_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

fn body_too_large(body: &Result<Json<Value>, JsonRejection>) -> bool {
    body.as_ref()
        .is_err_and(|error| error.status() == StatusCode::PAYLOAD_TOO_LARGE)
}

fn text_within(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && text.encode_utf16().count() <= max)
}

fn valid_record_time(value: &Value) -> bool {
    value
        .as_i64()
        .is_some_and(|time| (1..=8_640_000_000_000_000).contains(&time))
}

async fn store_response(
    work: impl FnOnce() -> crate::store::Result<Value> + Send + 'static,
    failure: &str,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => no_store(Json(value).into_response()),
        _ => no_store(error(StatusCode::SERVICE_UNAVAILABLE, failure)),
    }
}

pub(crate) fn valid_symbol(symbol: &str) -> bool {
    let mut letters = symbol.chars();
    letters.next().is_some_and(char::is_alphanumeric)
        && symbol.encode_utf16().count() <= 80
        && letters.all(|letter| letter.is_alphanumeric() || letter == '_' || letter == '-')
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Method;
    use tower::ServiceExt;

    #[tokio::test]
    async fn monitor_accepts_an_upward_only_rule() {
        let token: Arc<str> = "a".repeat(64).into();
        let store = Arc::new(Store::open_memory().unwrap());
        let (warmup, readiness) = tokio::sync::watch::channel(CandleWarmup { ready: false, complete: 1, total: 2 });
        let app = router(
            Arc::new(Binance::new()),
            Some(Arc::clone(&store)),
            Arc::new(Notifier::new(false).unwrap()),
            None,
            Some(token.clone()),
            readiness,
        ).unwrap();
        let rule = json!({
            "enabled": true, "notify": false, "up": 6, "seconds": 30,
            "turnoverMultiple": 3, "observation": {"minutes": 12, "upPercent": 4},
            "continuation": {"lookbackHours": 16, "maxRangePercent": 6.5, "initialNotional": 12.5, "maxRoundNotional": 35}
        });
        let request = axum::http::Request::builder()
            .uri("/api/markets/background-monitor")
            .method(Method::PUT)
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(rule.to_string()))
            .unwrap();
        let blocked = app.clone().oneshot(request).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::CONFLICT);
        assert!(!store.rule().unwrap().enabled);
        let status = monitor_snapshot(&store, &warmup.subscribe()).unwrap();
        assert_eq!(status["candleWarmup"], json!({"ready":false,"complete":1,"total":2}));
        warmup.send_replace(CandleWarmup { ready: true, complete: 2, total: 2 });
        for (up, status) in [(Value::Null, StatusCode::BAD_REQUEST), (json!(-6), StatusCode::BAD_REQUEST),
            (json!(6), StatusCode::OK)] {
            let mut body = rule.clone();
            body["up"] = up;
            let request = axum::http::Request::builder()
                .uri("/api/markets/background-monitor")
                .method(Method::PUT)
                .header(header::HOST, "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
        let saved = store.rule().unwrap();
        assert_eq!(saved.up, 6.0);
        assert_eq!(saved.observation.up_percent, 4.0);
        assert_eq!(saved.continuation.lookback_hours, 16);
        assert_eq!(saved.continuation.initial_notional, 12.5);
        let continuation = serde_json::to_value(saved.continuation).unwrap();
        assert!(continuation.get("maxRangePercent").is_none());
        assert_eq!(continuation["maxRoundNotional"], 35.0);

        let mut automatic = saved;
        automatic.continuation.auto_trade = true;
        store.save_rule(automatic).unwrap();
        warmup.send_replace(CandleWarmup { ready: false, complete: 2, total: 3 });
        let disable_orders = axum::http::Request::builder()
            .uri("/api/markets/background-monitor")
            .method(Method::PUT)
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(rule.to_string())).unwrap();
        assert_eq!(app.clone().oneshot(disable_orders).await.unwrap().status(), StatusCode::OK);
        assert_eq!(store.rule().unwrap(), saved);
        warmup.send_replace(CandleWarmup { ready: true, complete: 3, total: 3 });

        let request = axum::http::Request::builder()
            .uri("/api/markets/background-monitor")
            .method(Method::PUT)
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({
                "enabled": true, "notify": false, "up": 100, "seconds": 30,
                "turnoverMultiple": 101, "observation": {"minutes": null, "upPercent": 4},
                "continuation": {"lookbackHours": 3.5, "maxRangePercent": ""}
            }).to_string()))
            .unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
        let saved = store.rule().unwrap();
        assert!(serde_json::to_value(saved).unwrap().get("turnoverMultiple").is_none());
        assert_eq!(saved.up, 100.0);
        assert_eq!(saved.observation.minutes, 15);
        assert_eq!(saved.observation.up_percent, 4.0);
        assert_eq!(saved.continuation.lookback_hours, 12);
    }

    #[tokio::test]
    async fn monitor_returns_the_latest_thousand_alerts_and_accepts_deleting_all_of_them() {
        let token: Arc<str> = "a".repeat(64).into();
        let store = Arc::new(Store::open_memory().unwrap());
        let rule = Rule { enabled: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        let now = now_ms();
        assert!(store.heartbeat("owner", "connected", now).unwrap());
        let rows: Vec<_> = (1..=1_001).map(|time| json!({
            "symbol": "BTCUSDT", "time": time, "threshold": 5,
        })).collect();
        for identity in &rows {
            let mut event = identity.clone();
            event["status"] = json!("alerted");
            let time = event["time"].as_i64().unwrap();
            store.record_spike(&event).unwrap();
            assert!(store.confirm(&time.to_string(), &event, rule, "owner", 0, now + time).unwrap());
        }
        let app = router(
            Arc::new(Binance::new()), Some(store), Arc::new(Notifier::new(false).unwrap()),
            None, Some(token.clone()),
            tokio::sync::watch::channel(CandleWarmup::default()).1,
        ).unwrap();
        let request = |method, body| axum::http::Request::builder()
            .uri("/api/markets/background-monitor")
            .method(method)
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();

        let response = app.clone().oneshot(request(Method::GET, Body::empty())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let data: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(data["spikes"].as_array().unwrap().len(), 1_000);
        assert_eq!(data["spikes"][0]["time"], 1_001);
        assert_eq!(data["spikes"][999]["time"], 2);
        assert_eq!(data["records"].as_array().unwrap().len(), 1_000);
        assert_eq!(data["records"][0]["event"]["time"], 1_001);
        assert_eq!(data["records"][999]["event"]["time"], 2);

        let oversized = Body::from(serde_json::to_string(&rows).unwrap());
        let response = app.clone().oneshot(request(Method::DELETE, oversized)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let visible = Body::from(serde_json::to_string(&rows[1..]).unwrap());
        let response = app.oneshot(request(Method::DELETE, visible)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let data: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(data["spikes"].as_array().unwrap().len(), 1);
        assert_eq!(data["spikes"][0]["time"], 1);
        assert_eq!(data["records"].as_array().unwrap().len(), 1);
        assert_eq!(data["records"][0]["event"]["time"], 1);
    }

    #[tokio::test]
    async fn internal_routes_require_a_server_token_before_reading_json() {
        let token: Arc<str> = "a".repeat(64).into();
        let app = router(
            Arc::new(Binance::new()),
            None,
            Arc::new(Notifier::new(false).unwrap()),
            None,
            Some(token.clone()),
            tokio::sync::watch::channel(CandleWarmup::default()).1,
        )
        .unwrap();
        let notification = "/api/strategy-notifications";
        let monitor = "/api/markets/background-monitor";
        let call = |path, method, authorization: Option<&str>, origin: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .uri(path)
                .method(method)
                .header(header::HOST, "127.0.0.1")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(authorization) = authorization {
                request = request.header(header::AUTHORIZATION, format!("Bearer {authorization}"));
            }
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            app.clone().oneshot(request.body(Body::from("{")).unwrap())
        };
        for (path, method) in [
            (notification, Method::GET),
            (notification, Method::PUT),
            (notification, Method::POST),
            (monitor, Method::GET),
            (monitor, Method::PUT),
            (monitor, Method::DELETE),
            ("/api/trading", Method::GET),
            ("/api/trading", Method::DELETE),
            ("/api/trading/account", Method::PUT),
            ("/api/trading/position", Method::POST),
            ("/api/trading/close", Method::POST),
        ] {
            assert_eq!(
                call(path, method, None, None).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            call("/api/trading/test-order", Method::POST, Some(&token), None)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(notification, Method::POST, Some(&"b".repeat(64)), None)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                notification,
                Method::POST,
                Some(&token),
                Some("http://127.0.0.1")
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(notification, Method::POST, Some(&token), None)
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call("/health", Method::GET, None, None)
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
}
