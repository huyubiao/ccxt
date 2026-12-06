use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::json;

use crate::binance::{Binance, Endpoint};

const TIME_SAMPLE_COUNT: usize = 3;
const TIME_SAMPLE_TIMEOUT: Duration = Duration::from_millis(2500);
static CLOCK: OnceLock<TimeSample> = OnceLock::new();

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerTime {
    server_time: i64,
}

struct TimeSample {
    midpoint: Instant,
    server_time: i64,
    round_trip: Duration,
}

impl TimeSample {
    fn new(start: Instant, round_trip: Duration, server_time: i64) -> Self {
        Self { midpoint: start + round_trip / 2, server_time, round_trip }
    }

    fn now_ms(&self, now: Instant) -> i64 {
        self.server_time + now.duration_since(self.midpoint).as_millis() as i64
    }
}

pub(crate) async fn calibrate(binance: &Binance) {
    let mut best: Option<TimeSample> = None;
    for _ in 0..TIME_SAMPLE_COUNT {
        let start = Instant::now();
        let request = binance.get::<ServerTime>(Endpoint::ServerTime, json!({}));
        let Ok(Ok(response)) = tokio::time::timeout(TIME_SAMPLE_TIMEOUT, request).await else {
            continue;
        };
        let round_trip = start.elapsed();
        if response.server_time > 0 && best.as_ref().is_none_or(|sample| round_trip < sample.round_trip) {
            best = Some(TimeSample::new(start, round_trip, response.server_time));
        }
    }
    if let Some(sample) = best {
        let offset = sample.now_ms(Instant::now()) - system_time_ms();
        let round_trip = sample.round_trip.as_millis();
        if CLOCK.set(sample).is_ok() {
            eprintln!("币安时钟校准完成：偏差 {offset:+} 毫秒，往返 {round_trip} 毫秒。");
        }
    } else {
        eprintln!("币安时钟校准失败，沿用系统时间。");
    }
}

pub(crate) fn now_ms() -> i64 {
    CLOCK.get().map_or_else(system_time_ms, |clock| clock.now_ms(Instant::now()))
}

fn system_time_ms() -> i64 {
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
    }
}
