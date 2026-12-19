use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::json;

use crate::binance::{Binance, Endpoint};

const TIME_SAMPLE_COUNT: usize = 3;
const TIME_SAMPLE_TIMEOUT: Duration = Duration::from_millis(2500);
pub(crate) const DAY_MS: i64 = 86_400_000;
const BEIJING_OFFSET_MS: i64 = 28_800_000;
static CLOCK: OnceLock<TimeSample> = OnceLock::new();

pub(crate) fn beijing_day_start(time: i64) -> i64 {
    time - (time + BEIJING_OFFSET_MS).rem_euclid(DAY_MS)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerTime {
    pub(crate) server_time: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct TimeSample {
    received_at: Instant,
    server_time: i64,
    round_trip: Duration,
}

impl TimeSample {
    pub(crate) fn newer_than(&self, other: &Self) -> bool {
        self.received_at > other.received_at
    }

    fn new(start: Instant, round_trip: Duration, server_time: i64) -> Self {
        Self { received_at: start + round_trip, server_time, round_trip }
    }

    fn now_ms(&self, now: Instant) -> i64 {
        let midpoint = self.received_at - (self.round_trip - self.round_trip / 2);
        self.server_time + now.duration_since(midpoint).as_millis() as i64
    }

    pub(crate) fn lower_bound_ms(&self, now: Instant) -> i64 {
        // The server sent this timestamp before we received the response.
        self.server_time + now.duration_since(self.received_at).as_millis() as i64
    }

    pub(crate) fn round_trip(&self) -> Duration {
        self.round_trip
    }
}

pub(crate) async fn sample_time<C>(
    client: &mut C,
    timeout: Duration,
    mut fetch: impl for<'a> FnMut(&'a mut C) -> BoxFuture<'a, Option<i64>>,
) -> Option<TimeSample> {
    let mut best: Option<TimeSample> = None;
    for _ in 0..TIME_SAMPLE_COUNT {
        let start = Instant::now();
        let Ok(Some(server_time)) = tokio::time::timeout(timeout, fetch(client)).await else {
            continue;
        };
        let round_trip = start.elapsed();
        if server_time > 0 && best.as_ref().is_none_or(|sample| round_trip < sample.round_trip) {
            best = Some(TimeSample::new(start, round_trip, server_time));
        }
    }
    best
}

pub(crate) async fn calibrate(mut binance: &Binance) {
    let sample = sample_time(&mut binance, TIME_SAMPLE_TIMEOUT, |binance| Box::pin(async move {
        binance.get::<ServerTime>(Endpoint::ServerTime, json!({})).await.ok().map(|response| response.server_time)
    })).await;
    if let Some(sample) = sample {
        let offset = sample.now_ms(Instant::now()) - system_time_ms();
        let round_trip = sample.round_trip.as_millis();
        if CLOCK.set(sample).is_ok() {
            eprintln!("币安时钟校准完成：偏差 {offset:+} 毫秒，往返 {round_trip} 毫秒。");
            crate::spike_log::system("clock_calibration", "binance", json!({
                "offsetMs": offset, "roundTripMs": round_trip,
            }));
        }
    } else {
        eprintln!("币安时钟校准失败，沿用系统时间。");
        crate::spike_log::system("clock_calibration", "system-fallback", serde_json::Value::Null);
    }
}

pub(crate) fn now_ms() -> i64 {
    CLOCK.get().map_or_else(system_time_ms, |clock| clock.now_ms(Instant::now()))
}

pub(crate) fn system_time_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_time_advances_from_the_request_midpoint() {
        let start = Instant::now();
        let sample = TimeSample::new(start, Duration::from_millis(200), 1_795_000_002_000);
        assert_eq!(sample.now_ms(start + Duration::from_millis(200)), 1_795_000_002_100);
        assert_eq!(sample.now_ms(start + Duration::from_millis(850)), 1_795_000_002_750);
        assert_eq!(sample.lower_bound_ms(start + Duration::from_millis(850)), 1_795_000_002_650);
    }
}
