use std::time::{Duration, Instant};

use ccxt_pro::exchanges::binanceusdm::BinanceusdmCore;
use ccxt_pro::runtime::{add_element_to_object, call_typed};
use ccxt_pro::{ExchangeError, Value as ExchangeValue};
use futures::future::BoxFuture;
use serde_json::json;
use super::{binance_error_body, empty, Mode};
use crate::clock::{sample_time, system_time_ms, TimeSample};

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const FAILED_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const CALIBRATION_ERROR: &str = "无法校准币安交易时间，请稍后重试。";

pub(super) struct TradingClient {
    pub(super) core: BinanceusdmCore,
    pub(super) mode: Mode,
    clock: Option<TimeSample>,
    next_refresh: Instant,
}

impl TradingClient {
    pub(super) fn new(core: BinanceusdmCore, mode: Mode) -> Self {
        Self {
            core,
            mode,
            clock: None,
            next_refresh: Instant::now(),
        }
    }

    pub(super) fn sync_clock_from(&mut self, primary: &Self) {
        if let Some(sample) = primary.clock {
            if self.clock.is_none_or(|current| sample.newer_than(&current)) {
                self.clock = Some(sample);
                self.next_refresh = primary.next_refresh;
            }
        }
    }

    pub(super) async fn refresh_if_due(&mut self) {
        if Instant::now() >= self.next_refresh {
            self.refresh_clock().await;
        }
    }

    async fn refresh_clock(&mut self) -> bool {
        let sample = sample_time(&mut self.core, SAMPLE_TIMEOUT, |core| {
            Box::pin(async move {
                let response = call_typed(core.fapi_public_get_time(&[empty()]))
                    .await
                    .ok()?
                    .to_json();
                response["serverTime"].as_i64()
            })
        })
        .await;
        let Some(sample) = sample else {
            self.next_refresh = Instant::now() + FAILED_REFRESH_INTERVAL;
            crate::spike_log::system(
                "trading_clock_calibration",
                "failed",
                json!({"mode":self.mode}),
            );
            return false;
        };
        let offset = sample.lower_bound_ms(Instant::now()) - system_time_ms();
        crate::spike_log::system(
            "trading_clock_calibration",
            "calibrated",
            json!({
                "mode":self.mode, "offsetMs":offset, "roundTripMs":sample.round_trip().as_millis(),
            }),
        );
        self.clock = Some(sample);
        self.next_refresh = Instant::now() + REFRESH_INTERVAL;
        true
    }

    pub(super) async fn signed<C: Sync>(
        &mut self,
        context: &C,
        request: impl for<'a> FnMut(&'a mut BinanceusdmCore, &'a C) -> BoxFuture<'a, ExchangeValue>
            + Send,
    ) -> Result<ExchangeValue, ExchangeError> {
        let mut request = request;
        self.signed_with_reservation(false, context, |core, context, _| {
            Box::pin(call_typed(request(core, context)))
        }).await
    }

    pub(super) async fn signed_with_reservation<C: Sync>(
        &mut self,
        reserved: bool,
        context: &C,
        mut request: impl for<'a> FnMut(&'a mut BinanceusdmCore, &'a C, bool) -> BoxFuture<'a, Result<ExchangeValue, ExchangeError>>
            + Send,
    ) -> Result<ExchangeValue, ExchangeError> {
        for attempt in 0..2 {
            if self.clock.is_none() && !self.refresh_clock().await {
                return Err(ExchangeError::new("ExchangeError", CALIBRATION_ERROR));
            }
            let sample = self
                .clock
                .as_ref()
                .expect("a successful calibration stores a sample");
            let signing_now = sample.lower_bound_ms(Instant::now());
            add_element_to_object(
                &mut self.core.options,
                &ExchangeValue::from("timeDifference"),
                ExchangeValue::Int(system_time_ms() - signing_now),
            );

            let response = request(&mut self.core, context, reserved && attempt == 0).await;
            // Binance rejects -1021 during timestamp validation, before executing the request.
            if response.as_ref().is_err_and(invalid_timestamp) {
                self.clock = None;
                self.next_refresh = Instant::now();
                if attempt == 0 {
                    continue;
                }
            }
            return response;
        }
        unreachable!()
    }
}

fn invalid_timestamp(error: &ExchangeError) -> bool {
    binance_error_body(error).is_some_and(|body| body["code"].as_i64() == Some(-1021))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::Relaxed};
    use std::sync::Arc;

    use axum::{extract::Request, http::StatusCode, routing::get, Json, Router};
    use ccxt_pro::Config;

    use super::*;
    use crate::trading::require_hedge_mode;

    #[tokio::test]
    async fn signed_requests_recalibrate_on_timestamp_rejection_and_leave_unknown_results_alone() {
        let offset = Arc::new(AtomicI64::new(-1_120));
        let samples = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let error_code = Arc::new(AtomicI64::new(0));
        let time = {
            let (offset, samples) = (offset.clone(), samples.clone());
            move || {
                samples.fetch_add(1, Relaxed);
                let server_time = system_time_ms() + offset.load(Relaxed);
                async move { Json(json!({"serverTime": server_time})) }
            }
        };
        let position_mode = {
            let (offset, requests, error_code) =
                (offset.clone(), requests.clone(), error_code.clone());
            move |request: Request| {
                requests.fetch_add(1, Relaxed);
                let timestamp: i64 = request
                    .uri()
                    .query()
                    .unwrap()
                    .split('&')
                    .find_map(|field| field.strip_prefix("timestamp="))
                    .unwrap()
                    .parse()
                    .unwrap();
                let server_time = system_time_ms() + offset.load(Relaxed);
                let error_code = error_code.load(Relaxed);
                async move {
                    if error_code == -1007 {
                        return (
                            StatusCode::GATEWAY_TIMEOUT,
                            Json(json!({"code":-1007,"msg":"Timeout waiting for response"})),
                        );
                    }
                    if error_code == -1021 || timestamp >= server_time + 1_000 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(
                                json!({"code":-1021,"msg":"Timestamp for this request was 1000ms ahead of the server's time."}),
                            ),
                        );
                    }
                    assert!(
                        (-5..500).contains(&(server_time - timestamp)),
                        "uncalibrated timestamp: {timestamp}, serverTime: {server_time}"
                    );
                    (StatusCode::OK, Json(json!({"dualSidePosition":true})))
                }
            }
        };
        let app = Router::new()
            .route("/time", get(time))
            .route("/positionSide/dual", get(position_mode));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = Config::new()
            .api_key("fixture-key")
            .secret("fixture-secret")
            .enable_rate_limit(false);
        let mut core = BinanceusdmCore::new(config.into_option());
        core.urls = ExchangeValue::from_json(&json!({"api":{"fapiPublic":url,"fapiPrivate":url}}));
        let mut client = TradingClient::new(core, Mode::Demo);

        require_hedge_mode(&mut client).await.unwrap();
        assert_eq!(samples.load(Relaxed), 3);
        assert_eq!(requests.load(Relaxed), 1);

        offset.store(-4_000, Relaxed);
        require_hedge_mode(&mut client).await.unwrap();
        assert_eq!(samples.load(Relaxed), 6);
        assert_eq!(requests.load(Relaxed), 3);

        error_code.store(-1007, Relaxed);
        assert!(require_hedge_mode(&mut client).await.is_err());
        assert_eq!(samples.load(Relaxed), 6);
        assert_eq!(requests.load(Relaxed), 4);

        error_code.store(-1021, Relaxed);
        assert!(require_hedge_mode(&mut client)
            .await
            .unwrap_err()
            .contains("-1021"));
        assert_eq!(samples.load(Relaxed), 9);
        assert_eq!(requests.load(Relaxed), 6);
        server.abort();
    }

    #[tokio::test]
    async fn signed_requests_wait_for_valid_server_time() {
        let mut client = TradingClient::new(BinanceusdmCore::new(None), Mode::Live);
        client.core.enableRateLimit = ExchangeValue::Bool(false);
        client.core.mock_response = ExchangeValue::from_json(&json!({"serverTime":0}));
        let error = client
            .signed(&(), |_, _| {
                panic!("a signed request requires a valid clock sample")
            })
            .await
            .unwrap_err();
        assert_eq!(error.message, CALIBRATION_ERROR);
    }
}
