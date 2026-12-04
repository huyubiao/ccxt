use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::Duration;

use crate::binance::{AggregateTrade, TradeWindow};
use crate::now_ms;
use crate::strategy::MAX_WINDOW_SECONDS;

pub(crate) const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_TRADE_TIMES: usize = 65_000;
const HISTORY_MS: i64 = MAX_WINDOW_SECONDS as i64 * 1_000 + 10_000;

#[derive(Default)]
pub(crate) struct RecentTrades(RwLock<HashMap<String, History>>);

#[derive(Default)]
struct History {
    latest_id: Option<i64>,
    trades: VecDeque<(i64, TradeWindow)>,
}

impl RecentTrades {
    pub fn retain(&self, symbols: &[String]) {
        let mut history = self.0.write().unwrap();
        history.retain(|symbol, _| symbols.contains(symbol));
        for symbol in symbols {
            if !history.contains_key(symbol) {
                history.insert(symbol.clone(), History::default());
            }
        }
    }

    pub fn record(&self, symbol: &str, trade: &AggregateTrade) {
        let mut histories = self.0.write().unwrap();
        let Some(history) = histories.get_mut(symbol) else {
            return;
        };
        let time = trade.time;
        if let Some(previous) = history.latest_id {
            if trade.id == previous {
                return;
            }
            if previous.checked_add(1) != Some(trade.id)
                || history.trades.back().is_some_and(|(last, _)| time < *last)
            {
                history.trades.clear();
            }
        }
        history.latest_id = Some(trade.id);
        if history.trades.back().is_none_or(|(last, _)| *last != time) {
            history.trades.push_back((time, TradeWindow::default()));
        }
        if history.trades.back_mut().unwrap().1.add(trade).is_err() {
            history.trades.clear();
            return;
        }
        while history.trades.len() > MAX_TRADE_TIMES
            || history
                .trades
                .front()
                .is_some_and(|(oldest, _)| *oldest < time.saturating_sub(HISTORY_MS))
        {
            history.trades.pop_front();
        }
    }

    pub async fn window(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        wait_until: i64,
    ) -> Option<TradeWindow> {
        loop {
            {
                let histories = self.0.read().unwrap();
                let history = histories.get(symbol)?;
                // A trade on either side proves coverage, even if trades share a timestamp.
                if history.trades.front()?.0 >= start {
                    return None;
                }
                if history.trades.back()?.0 >= end {
                    let first = history.trades.partition_point(|(time, _)| *time < start);
                    let last = history.trades.partition_point(|(time, _)| *time < end);
                    let mut result = TradeWindow::default();
                    for (_, trades) in history.trades.range(first..last) {
                        result.merge(trades);
                    }
                    return (result.total.is_finite() && result.taker_buy.is_finite())
                        .then_some(result);
                }
            }
            let remaining = wait_until - now_ms();
            if remaining <= 0 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(remaining.min(50) as u64)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(cache: &RecentTrades, id: i64, time: i64, price: u32, maker: bool) {
        let trade =
            serde_json::from_value(json!({"a": id, "T": time, "p":price, "q":2, "m":maker}))
                .unwrap();
        cache.record("EVAAUSDT", &trade);
    }

    #[tokio::test]
    async fn covered_window_counts_each_trade_once_and_uses_exact_boundaries() {
        let cache = RecentTrades::default();
        cache.retain(&["EVAAUSDT".into()]);
        record(&cache, 1, 99, 9, false);
        record(&cache, 2, 100, 11, false);
        record(&cache, 2, 100, 11, false);
        record(&cache, 3, 100, 13, true);
        record(&cache, 4, 104, 12, false);
        assert!(cache.window("EVAAUSDT", 100, 105, 0).await.is_none());
        record(&cache, 5, 105, 20, false);
        let result = cache.window("EVAAUSDT", 100, 105, 0).await.unwrap();
        assert_eq!(
            (result.total, result.taker_buy, result.low, result.high),
            (72.0, 46.0, 11.0, 13.0)
        );
        assert_eq!(result.last.unwrap().price, 12.0);
        assert!(cache.window("EVAAUSDT", 99, 105, 0).await.is_none());
    }

    #[tokio::test]
    async fn gaps_and_disconnections_require_new_coverage() {
        let cache = RecentTrades::default();
        let symbols = ["EVAAUSDT".into()];
        cache.retain(&symbols);
        record(&cache, 1, 99, 9, false);
        record(&cache, 3, 100, 11, false);
        record(&cache, 4, 105, 13, true);
        assert!(cache.window("EVAAUSDT", 100, 105, 0).await.is_none());
        assert!(cache.window("EVAAUSDT", 101, 105, 0).await.is_some());
        cache.retain(&[]);
        cache.retain(&symbols);
        assert!(cache.window("EVAAUSDT", 101, 105, 0).await.is_none());
    }
}
