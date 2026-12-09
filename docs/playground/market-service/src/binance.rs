use std::env;

use ccxt_pro::exchanges::binanceusdm::BinanceusdmCore;
use ccxt_pro::{runtime::call_typed, Config, Value as ExchangeValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::now_ms;
use crate::spike_log::SpikeTrace;

pub const VOLUME_DELAY_MS: i64 = 2_000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contract {
    pub id: String,
    pub base: String,
    pub quote: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub onboard_at: i64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub contracts: Vec<Contract>,
    pub updated_at: i64,
}

#[derive(Deserialize)]
struct ExchangeInfo {
    symbols: Vec<ExchangeSymbol>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeSymbol {
    symbol: String,
    base_asset: String,
    quote_asset: String,
    margin_asset: String,
    contract_type: String,
    underlying_type: Option<String>,
    status: String,
    onboard_date: i64,
}

impl ExchangeSymbol {
    fn is_crypto_perpetual(&self) -> bool {
        self.status == "TRADING"
            && self.quote_asset == "USDT"
            && self.margin_asset == "USDT"
            && self.contract_type == "PERPETUAL"
            && matches!(self.underlying_type.as_deref(), Some("COIN" | "PREMARKET"))
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Endpoint {
    ServerTime,
    ExchangeInfo,
    Klines,
    AggregateTrades,
    AccountRatio,
    PositionRatio,
    Constituents,
    Ticker,
    BookTicker,
    Depth,
    FundingHistory,
    PremiumIndex,
    MarkKlines,
    OpenInterestHistory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamError {
    RateLimit,
    Missing,
    Unavailable,
    Network,
    RequestTimeout,
    InvalidResponse,
}

impl UpstreamError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::RateLimit => "upstream-rate-limited",
            Self::Missing => "upstream-missing",
            Self::Unavailable => "upstream-unavailable",
            Self::Network => "upstream-network-error",
            Self::RequestTimeout => "upstream-request-timeout",
            Self::InvalidResponse => "invalid-upstream-response",
        }
    }
}

pub struct Binance {
    rest: Mutex<BinanceusdmCore>,
    directory: Mutex<Option<Directory>>,
}

impl Binance {
    pub fn new() -> Self {
        Self::with_rest(BinanceusdmCore::new(exchange_config().into_option()))
    }

    fn with_rest(rest: BinanceusdmCore) -> Self {
        Self { rest: Mutex::new(rest), directory: Mutex::new(None) }
    }

    #[cfg(test)]
    pub(crate) fn with_test_rest_endpoint(url: &str) -> Self {
        let mut rest = BinanceusdmCore::new(Config::new().enable_rate_limit(false).into_option());
        let mut urls = rest.urls.to_json();
        urls["api"]["fapiPublic"] = json!(url);
        rest.urls = ExchangeValue::from_json(&urls);
        Self::with_rest(rest)
    }

    pub async fn get<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: Value,
    ) -> Result<T, UpstreamError> {
        self.get_traced(endpoint, query, None).await
    }

    pub(crate) async fn get_traced<T: serde::de::DeserializeOwned>(
        &self, endpoint: Endpoint, query: Value, trace: Option<SpikeTrace<'_>>,
    ) -> Result<T, UpstreamError> {
        let details = trace.map(|_| json!({
            "endpoint":format!("{endpoint:?}"),
            "startTime":query.get("startTime"),"endTime":query.get("endTime"),
            "limit":query.get("limit"),
        }));
        let wait = trace.zip(details.as_ref()).map(|(trace, details)| {
            trace.stage_with_details("wait_public_rest_client", details.clone())
        });
        let mut rest = self.rest.lock().await;
        if let Some(wait) = wait {
            wait.finish("completed", Value::Null);
        }
        let request = trace.zip(details.as_ref()).map(|(trace, details)| {
            trace.stage_with_details("public_rest_request", details.clone())
        });
        let args = [ExchangeValue::from_json(&query)];
        let response = call_typed(async {
            match endpoint {
                Endpoint::ServerTime => rest.fapi_public_get_time(&args).await,
                Endpoint::ExchangeInfo => rest.fapi_public_get_exchange_info(&args).await,
                Endpoint::Klines => rest.fapi_public_get_klines(&args).await,
                Endpoint::AggregateTrades => rest.fapi_public_get_agg_trades(&args).await,
                Endpoint::AccountRatio => {
                    rest.fapi_data_get_global_long_short_account_ratio(&args)
                        .await
                }
                Endpoint::PositionRatio => {
                    rest.fapi_data_get_top_long_short_position_ratio(&args)
                        .await
                }
                Endpoint::Constituents => rest.fapi_public_get_constituents(&args).await,
                Endpoint::Ticker => rest.fapi_public_get_ticker24hr(&args).await,
                Endpoint::BookTicker => rest.fapi_public_get_ticker_book_ticker(&args).await,
                Endpoint::Depth => rest.fapi_public_get_depth(&args).await,
                Endpoint::FundingHistory => rest.fapi_public_get_funding_rate(&args).await,
                Endpoint::PremiumIndex => rest.fapi_public_get_premium_index(&args).await,
                Endpoint::MarkKlines => rest.fapi_public_get_mark_price_klines(&args).await,
                Endpoint::OpenInterestHistory => rest.fapi_data_get_open_interest_hist(&args).await,
            }
        })
        .await;
        let error_kind = response.as_ref().err().map(|error| error.kind.clone());
        let result = response.map_err(|error| {
            if error.is("RateLimitExceeded") { UpstreamError::RateLimit }
            else if error.is("BadSymbol") { UpstreamError::Missing }
            else if error.is("RequestTimeout") { UpstreamError::RequestTimeout }
            else if error.is("BadResponse") { UpstreamError::InvalidResponse }
            else if error.is("NetworkError") { UpstreamError::Network }
            else { UpstreamError::Unavailable }
        }).and_then(|response| {
            serde_json::from_value(response.to_json()).map_err(|_| UpstreamError::InvalidResponse)
        });
        if let Some((request, mut details)) = request.zip(details) {
            let status = result.as_ref().err().map_or("completed", |error| error.reason());
            if result.is_err() {
                details["reason"] = json!(status);
                details["errorKind"] = json!(error_kind);
            }
            request.finish(status, details);
        }
        result
    }

    pub async fn directory(&self, max_age_ms: i64) -> Result<Directory, UpstreamError> {
        let mut cache = self.directory.lock().await;
        if let Some(current) = cache
            .as_ref()
            .filter(|entry| now_ms() - entry.updated_at < max_age_ms)
        {
            return Ok(current.clone());
        }
        let info: ExchangeInfo = self.get(Endpoint::ExchangeInfo, json!({})).await?;
        let mut contracts: Vec<_> = info
            .symbols
            .into_iter()
            .filter(ExchangeSymbol::is_crypto_perpetual)
            .map(|market| Contract {
                id: market.symbol,
                base: market.base_asset,
                quote: market.quote_asset,
                kind: market.contract_type,
                onboard_at: market.onboard_date,
            })
            .collect();
        contracts.sort_by(|left, right| left.id.cmp(&right.id));
        let directory = Directory {
            contracts,
            updated_at: now_ms(),
        };
        *cache = Some(directory.clone());
        Ok(directory)
    }

    pub async fn contract(&self, symbol: &str) -> Result<Option<Contract>, UpstreamError> {
        Ok(self
            .directory(15_000)
            .await?
            .contracts
            .into_iter()
            .find(|contract| contract.id == symbol))
    }

    pub async fn day_open(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Result<Option<f64>, UpstreamError> {
        let rows: Vec<Vec<Value>> = self.get(Endpoint::Klines, json!({
            "symbol": symbol, "interval": "1h", "startTime": start, "endTime": end, "limit": 24,
        })).await?;
        Ok(rows
            .iter()
            .find(|row| {
                row.first()
                    .and_then(Value::as_i64)
                    .is_some_and(|time| (start..=end).contains(&time))
            })
            .and_then(|row| number(row.get(1)?))
            .filter(|open| *open > 0.0))
    }

    pub async fn ratios(&self, symbol: &str, time: i64) -> AlertContext {
        let query = json!({"symbol": symbol, "period": "5m", "limit": 2, "endTime": time});
        let (accounts, positions): (Result<Vec<Value>, _>, Result<Vec<Value>, _>) = tokio::join!(
            self.get(Endpoint::AccountRatio, query.clone()),
            self.get(Endpoint::PositionRatio, query),
        );
        AlertContext {
            binance_accounts: accounts
                .ok()
                .and_then(|rows| read_ratio(&rows, time, "longAccount", "shortAccount")),
            binance_positions: positions
                .ok()
                .and_then(|rows| read_ratio(&rows, time, "longPosition", "shortPosition")),
        }
    }
}

fn exchange_config() -> Config {
    let mut config = Config::new().timeout_ms(8_000).enable_rate_limit(true);
    if let Some(proxy) = outbound_proxy() {
        config = config.set_str("httpsProxy", &proxy);
    }
    config
}

pub fn outbound_proxy() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .filter_map(|key| env::var(key).ok())
        .find(|value| !value.is_empty())
}

#[derive(Serialize)]
pub struct Ratio {
    ratio: f64,
    long: f64,
    short: f64,
    time: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertContext {
    binance_accounts: Option<Ratio>,
    binance_positions: Option<Ratio>,
}

fn read_ratio(rows: &[Value], end: i64, long_key: &str, short_key: &str) -> Option<Ratio> {
    let row = rows
        .iter()
        .rev()
        .find(|row| row["timestamp"].as_i64().is_some_and(|time| time <= end))?;
    let share = |key: &str, fallback: &str| {
        number(if row[key].is_null() {
            &row[fallback]
        } else {
            &row[key]
        })
        .filter(|n| *n >= 0.0)
    };
    Some(Ratio {
        ratio: share("longShortRatio", "longShortRatio")?,
        long: share(long_key, "longAccount")?,
        short: share(short_key, "shortAccount")?,
        time: row["timestamp"].as_i64()?,
    })
}

pub fn number(value: &Value) -> Option<f64> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    number.is_finite().then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_keeps_only_trading_usdt_crypto_perpetuals() {
        for (symbol, contract_type, underlying_type, expected) in [
            ("BTCUSDT", "PERPETUAL", Some("COIN"), true),
            ("PREDICTUSDT", "PERPETUAL", Some("PREMARKET"), true),
            ("HANMIUSDT", "TRADIFI_PERPETUAL", Some("KR_EQUITY"), false),
            ("NATGASUSDT", "TRADIFI_PERPETUAL", Some("COMMODITY"), false),
            ("OPENAIUSDT", "TRADIFI_PERPETUAL", Some("PREMARKET"), false),
            ("BTCDOMUSDT", "PERPETUAL", Some("INDEX"), false),
            ("UNKNOWNUSDT", "PERPETUAL", None, false),
        ] {
            let market: ExchangeSymbol = serde_json::from_value(json!({
                "symbol": symbol, "baseAsset": "TEST", "quoteAsset": "USDT",
                "marginAsset": "USDT", "contractType": contract_type, "status": "TRADING",
                "underlyingType": underlying_type, "onboardDate": 1,
            }))
            .unwrap();
            assert_eq!(market.is_crypto_perpetual(), expected, "{symbol}");
        }
    }
}
