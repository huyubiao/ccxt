use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;

use crate::binance::{number, Binance, Contract, Endpoint, UpstreamError};
use crate::clock::beijing_day_start;
use crate::monitor::connect_market_stream;
use crate::now_ms;
use crate::store::Result;

const MINUTE_MS: i64 = 60_000;
pub(crate) const HOUR_MS: i64 = 60 * MINUTE_MS;
pub(crate) const HISTORY_HOURS: u32 = 24;
const HISTORY_MINUTES: i64 = 60;
const LIVE_CANDLE_MAX_AGE_MS: i64 = 60_000;
const DRAWDOWN_CLOSED_MINUTES: i64 = 15;
const STREAMS_PER_CONNECTION: usize = 200;
const BATCH_SIZE: usize = 1_024;
const CLOSE_GRACE_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Interval {
    Hour,
    Minute,
}

impl Interval {
    const ALL: [Self; 2] = [Self::Hour, Self::Minute];

    fn ms(self) -> i64 {
        match self {
            Self::Hour => HOUR_MS,
            Self::Minute => MINUTE_MS,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::Minute => "1m",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Hour => "candle_1h",
            Self::Minute => "candle_1m",
        }
    }

    fn live_table(self) -> &'static str {
        match self {
            Self::Hour => "candle_1h_live",
            Self::Minute => "candle_1m_live",
        }
    }

    fn live_exists_query(self) -> String {
        format!(
            "SELECT EXISTS(SELECT 1 FROM {}
                WHERE symbol = ? AND open_time = ? AND observed_at >= ?)",
            self.live_table()
        )
    }

    fn boundary(self, now: i64) -> i64 {
        now.div_euclid(self.ms()) * self.ms()
    }

    fn window(self, now: i64) -> (i64, i64) {
        let end = self.boundary(now);
        let count = match self {
            Self::Hour => i64::from(HISTORY_HOURS),
            Self::Minute => HISTORY_MINUTES,
        };
        (end - count * self.ms(), end)
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub(crate) struct CandleWarmup {
    pub ready: bool,
    pub complete: usize,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Candle {
    pub open_time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

impl Candle {
    fn new(
        interval: Interval,
        open_time: i64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
    ) -> Option<Self> {
        (open_time >= 0
            && open_time % interval.ms() == 0
            && [open, high, low, close]
                .iter()
                .all(|price| price.is_finite() && *price > 0.0)
            && low <= open.min(close)
            && high >= open.max(close))
        .then_some(Self {
            open_time,
            open,
            high,
            low,
            close,
        })
    }

    fn from_rest(interval: Interval, row: &[Value], start: i64, end: i64) -> Option<Self> {
        let open_time = row.first()?.as_i64()?;
        let close_time = row.get(6)?.as_i64()?;
        if !(start..end).contains(&open_time) || close_time != open_time + interval.ms() - 1 {
            return None;
        }
        Self::new(
            interval,
            open_time,
            number(&row[1])?,
            number(&row[2])?,
            number(&row[3])?,
            number(&row[4])?,
        )
    }
}

#[derive(Deserialize)]
struct KlineEvent<'a> {
    e: &'a str,
    #[serde(rename = "E")]
    event_time: Option<i64>,
    s: &'a str,
    st: Option<i64>,
    #[serde(borrow)]
    k: WireCandle<'a>,
}

#[derive(Deserialize)]
struct WireCandle<'a> {
    t: i64,
    i: &'a str,
    x: bool,
    o: &'a str,
    h: &'a str,
    l: &'a str,
    c: &'a str,
}

type Bar = (Interval, String, Candle);

#[derive(Clone, Copy, Debug, PartialEq)]
struct LiveCandle {
    candle: Candle,
    observed_at: i64,
}

type LiveCandles = HashMap<(Interval, String), LiveCandle>;

#[derive(Default, Clone, Copy)]
struct LatestBars {
    minute: Option<LiveCandle>,
    hour: Option<LiveCandle>,
    closed_minute: Option<Candle>,
    closed_hour: Option<Candle>,
}

#[derive(Debug, PartialEq)]
enum CandleUpdate {
    Closed(Bar),
    Live(Interval, String, LiveCandle),
}

fn candle_update(text: &str) -> Option<CandleUpdate> {
    let KlineEvent {
        e,
        event_time,
        s,
        st,
        k,
    } = serde_json::from_str(text).ok()?;
    if e != "kline" || st.is_some_and(|kind| kind != 1) {
        return None;
    }
    let interval = match k.i {
        "1h" => Interval::Hour,
        "1m" => Interval::Minute,
        _ => return None,
    };
    let candle = Candle::new(
        interval,
        k.t,
        k.o.parse().ok()?,
        k.h.parse().ok()?,
        k.l.parse().ok()?,
        k.c.parse().ok()?,
    )?;
    if k.x {
        return Some(CandleUpdate::Closed((interval, s.to_owned(), candle)));
    }
    Some(CandleUpdate::Live(
        interval,
        s.to_owned(),
        LiveCandle {
            candle,
            observed_at: event_time?,
        },
    ))
}

fn retention_start(time: i64) -> i64 {
    Interval::Hour.window(time).0
}

type HourRanges = HashMap<String, BTreeMap<i64, (f64, f64)>>;

pub(crate) enum CandleSource {
    Rest,
    WebSocket,
}

pub(crate) struct CandleStore {
    db: Mutex<Connection>,
    // A WAL reader lets the order path bypass batch writes, backfills and warmup scans.
    alert_reader: Option<Mutex<Connection>>,
    hourly: RwLock<HourRanges>,
    latest: RwLock<HashMap<String, LatestBars>>,
    hour_updates: watch::Sender<()>,
}

impl CandleStore {
    #[cfg(test)]
    pub(crate) fn test_ready(symbol: &str, now: i64) -> Self {
        let store = Self::open(Path::new(":memory:")).unwrap();
        let minute = Interval::Minute.boundary(now);
        let day = beijing_day_start(now);
        let mut bars = Vec::new();
        for i in 1..=15 {
            bars.push((
                Interval::Minute,
                symbol.into(),
                Candle::new(
                    Interval::Minute,
                    minute - i * MINUTE_MS,
                    100.0,
                    100.0,
                    100.0,
                    100.0,
                )
                .unwrap(),
            ));
        }
        bars.push((
            Interval::Hour,
            symbol.into(),
            Candle::new(Interval::Hour, day, 100.0, 100.0, 100.0, 100.0).unwrap(),
        ));
        store.save(&bars, now, CandleSource::Rest).unwrap();
        for interval in Interval::ALL {
            let start = interval.boundary(now);
            let candle = Candle::new(interval, start, 100.0, 100.0, 100.0, 100.0).unwrap();
            store.publish(&CandleUpdate::Live(
                interval,
                symbol.into(),
                LiveCandle {
                    candle,
                    observed_at: start,
                },
            ));
        }
        store
    }

    fn warmup(&self, contracts: &[Contract], now: i64) -> Result<CandleWarmup> {
        let db = self.db()?;
        let mut hours = db.prepare(
            "SELECT COUNT(*) FROM candle_1h WHERE symbol = ? AND open_time >= ? AND open_time < ?",
        )?;
        let mut minutes = db.prepare(
            "SELECT COUNT(*) FROM candle_1m WHERE symbol = ? AND open_time >= ? AND open_time < ?",
        )?;
        let mut live_hour = db.prepare(&Interval::Hour.live_exists_query())?;
        let mut live_minute = db.prepare(&Interval::Minute.live_exists_query())?;
        let (hour_start, hour_end) = Interval::Hour.window(now);
        let (minute_start, minute_end) = Interval::Minute.window(now);
        let mut complete = 0;
        for contract in contracts {
            let hourly: i64 =
                hours.query_row(params![contract.id, hour_start, hour_end], |r| r.get(0))?;
            let minute: i64 =
                minutes.query_row(params![contract.id, minute_start, minute_end], |r| r.get(0))?;
            if hourly == i64::from(HISTORY_HOURS) && minute == HISTORY_MINUTES {
                let hour_active: bool =
                    live_hour.query_row(params![contract.id, hour_end, hour_end], |r| r.get(0))?;
                let minute_active: bool = live_minute
                    .query_row(params![contract.id, minute_end, minute_end], |r| r.get(0))?;
                complete += usize::from(hour_active && minute_active);
            }
        }
        let total = contracts.len();
        Ok(CandleWarmup {
            ready: total > 0 && complete == total,
            complete,
            total,
        })
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "cache_size", -4096)?;
        for interval in Interval::ALL {
            db.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {} (
                symbol TEXT NOT NULL, open_time INTEGER NOT NULL,
                open REAL NOT NULL, high REAL NOT NULL, low REAL NOT NULL, close REAL NOT NULL,
                PRIMARY KEY (symbol, open_time)
                ) WITHOUT ROWID;
                CREATE TABLE IF NOT EXISTS {} (
                    symbol TEXT PRIMARY KEY NOT NULL, open_time INTEGER NOT NULL,
                    open REAL NOT NULL, high REAL NOT NULL, low REAL NOT NULL, close REAL NOT NULL,
                    observed_at INTEGER NOT NULL
                ) WITHOUT ROWID;",
                interval.table(),
                interval.live_table()
            ))?;
        }
        let alert_reader = if path == Path::new(":memory:") {
            None
        } else {
            let reader =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            reader.busy_timeout(Duration::ZERO)?;
            Some(Mutex::new(reader))
        };
        Ok(Self {
            db: Mutex::new(db),
            alert_reader,
            hourly: RwLock::new(HashMap::new()),
            latest: RwLock::new(HashMap::new()),
            hour_updates: watch::channel(()).0,
        })
    }

    fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| "candle database lock poisoned".into())
    }

    fn load_hours(&self, now: i64) -> Result<()> {
        let db = self.db()?;
        let (start, end) = Interval::Hour.window(now);
        // Reuse each complete hour in the existing minute archive on upgrade.
        db.execute("INSERT OR IGNORE INTO candle_1h
            SELECT bar.symbol, bar.hour, first.open, bar.high, bar.low, last.close
            FROM (SELECT symbol, open_time / ?1 * ?1 AS hour, MAX(high) AS high, MIN(low) AS low
                FROM candle_1m WHERE open_time >= ?2 AND open_time < ?3
                GROUP BY symbol, open_time / ?1 HAVING COUNT(*) = 60) AS bar
            JOIN candle_1m first ON first.symbol = bar.symbol AND first.open_time = bar.hour
            JOIN candle_1m last ON last.symbol = bar.symbol AND last.open_time = bar.hour + ?1 - ?4",
            params![HOUR_MS, start, end, MINUTE_MS])?;
        let mut hours = HourRanges::new();
        let mut query = db.prepare(
            "SELECT symbol, open_time, high, low
            FROM candle_1h WHERE open_time >= ? AND open_time < ?",
        )?;
        let mut rows = query.query(params![start, end])?;
        while let Some(row) = rows.next()? {
            hours
                .entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?, (row.get(2)?, row.get(3)?));
        }
        *self
            .hourly
            .write()
            .map_err(|_| "hourly candle cache lock poisoned")? = hours;
        Ok(())
    }

    pub(crate) fn hourly_range(&self, symbol: &str, start: i64, end: i64) -> Option<(f64, f64)> {
        let pending = self
            .latest
            .read()
            .ok()?
            .get(symbol)
            .and_then(|bars| bars.closed_hour);
        let cache = self.hourly.read().ok()?;
        let hours = cache.get(symbol);
        let mut high: f64 = 0.0;
        let mut low = f64::INFINITY;
        for hour in (start..end).step_by(HOUR_MS as usize) {
            let (hour_high, hour_low) = pending
                .filter(|bar| bar.open_time == hour)
                .map(|bar| (bar.high, bar.low))
                .or_else(|| hours?.get(&hour).copied())?;
            high = high.max(hour_high);
            low = low.min(hour_low);
        }
        (high > 0.0 && low.is_finite()).then_some((high, low))
    }

    pub(crate) async fn scoring_range(
        &self,
        symbol: &str,
        start: i64,
        end: i64,
        now: i64,
    ) -> Option<(f64, f64)> {
        // Subscribe before reading so an arriving close cannot be lost between the two.
        let mut updates = self.hour_updates.subscribe();
        let wait_ms = (end + 1_500 - now).clamp(0, 1_500);
        let deadline = time::Instant::now() + Duration::from_millis(wait_ms as u64);
        loop {
            if let Some(range) = self.hourly_range(symbol, start, end) {
                return Some(range);
            }
            if time::Instant::now() >= deadline {
                return None;
            }
            time::timeout_at(deadline, updates.changed())
                .await
                .ok()?
                .ok()?;
        }
    }

    // Publish before sending to the batched writer, including when its queue is full.
    fn publish(&self, update: &CandleUpdate) {
        let mut latest = self.latest.write().expect("candle snapshot lock");
        match update {
            CandleUpdate::Live(interval, symbol, live) => {
                let bars = latest.entry(symbol.clone()).or_default();
                let slot = match interval {
                    Interval::Minute => &mut bars.minute,
                    Interval::Hour => &mut bars.hour,
                };
                if slot.is_none_or(|old| old.observed_at <= live.observed_at) {
                    *slot = Some(*live);
                }
            }
            CandleUpdate::Closed((interval, symbol, candle)) => {
                let bars = latest.entry(symbol.clone()).or_default();
                let slot = match interval {
                    Interval::Minute => &mut bars.closed_minute,
                    Interval::Hour => &mut bars.closed_hour,
                };
                if slot.is_none_or(|old| old.open_time <= candle.open_time) {
                    *slot = Some(*candle);
                    if *interval == Interval::Hour {
                        self.hour_updates.send_replace(());
                    }
                }
            }
        }
    }

    pub(crate) fn drawdown_triggered(&self, contract: &Contract, now: i64) -> Result<bool> {
        let mut reader = self
            .alert_reader
            .as_ref()
            .unwrap_or(&self.db)
            .lock()
            .map_err(|_| "candle reader lock poisoned")?;
        // Both windows must see the same committed history even if a batch commits mid-check.
        let db = reader.transaction()?;
        let symbol = &contract.id;
        let latest = self
            .latest
            .read()
            .map_err(|_| "candle snapshot lock poisoned")?
            .get(symbol)
            .copied()
            .unwrap_or_default();
        let minute = Interval::Minute.boundary(now);
        let live_candle = |interval: Interval| -> rusqlite::Result<Option<(f64, f64, i64)>> {
            let start = interval.boundary(now);
            let pending = match interval {
                Interval::Minute => latest.minute,
                Interval::Hour => latest.hour,
            }
            .filter(|live| {
                live.candle.open_time == start && (start..=now).contains(&live.observed_at)
            });
            let saved = db
                .query_row(
                    &format!(
                        "SELECT open, close, observed_at FROM {} WHERE symbol = ?
                    AND open_time = ? AND observed_at BETWEEN ? AND ?",
                        interval.live_table()
                    ),
                    params![symbol, start, start, now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            Ok(saved
                .into_iter()
                .chain(pending.map(|live| (live.candle.open, live.candle.close, live.observed_at)))
                .max_by_key(|&(_, _, observed_at)| observed_at))
        };
        let live_minute = live_candle(Interval::Minute)?;
        let mut minute_complete = false;
        if let Some((_, close, _)) = live_minute {
            let start = minute - DRAWDOWN_CLOSED_MINUTES * MINUTE_MS;
            let last_pending = latest
                .closed_minute
                .is_some_and(|bar| bar.open_time == minute - MINUTE_MS);
            let count = DRAWDOWN_CLOSED_MINUTES - i64::from(last_pending);
            let open: Option<f64> = db.query_row(
                "SELECT CASE WHEN COUNT(*) = ?4 THEN MAX(CASE WHEN open_time = ?2 THEN open END) END
                FROM candle_1m WHERE symbol = ?1 AND open_time >= ?2 AND open_time < ?3",
                params![symbol, start, start + count * MINUTE_MS, count],
                |row| row.get(0),
            )?;
            if open.is_some_and(|open| reached_drop(open, close, 0.93)) {
                return Ok(true);
            }
            minute_complete = open.is_some();
        }

        let day_open_hour =
            beijing_day_start(now).max(Interval::Hour.boundary(contract.onboard_at));
        let live_hour = live_candle(Interval::Hour)?;
        let daily_open = if day_open_hour == Interval::Hour.boundary(now) {
            live_hour.map(|(open, _, _)| open)
        } else if let Some(bar) = latest
            .closed_hour
            .filter(|bar| bar.open_time == day_open_hour)
        {
            Some(bar.open)
        } else {
            db.query_row(
                "SELECT open FROM candle_1h WHERE symbol = ? AND open_time = ?",
                params![symbol, day_open_hour],
                |row| row.get(0),
            )
            .optional()?
        };
        let daily_close = live_minute
            .into_iter()
            .chain(live_hour)
            .filter(|&(_, _, observed_at)| now - observed_at <= LIVE_CANDLE_MAX_AGE_MS)
            .max_by_key(|&(_, _, observed_at)| observed_at)
            .map(|(_, close, _)| close);
        match daily_open.zip(daily_close) {
            Some((open, close)) if reached_drop(open, close, 0.89) => Ok(true),
            Some(_) if minute_complete => Ok(false),
            _ => Err("跌幅保护所需的 K 线暂未齐备，跳过本次开仓。".into()),
        }
    }

    pub(crate) fn save(&self, candles: &[Bar], now: i64, source: CandleSource) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        let mut updated = Vec::new();
        let replace = matches!(source, CandleSource::WebSocket);
        // A confirmed WebSocket close can arrive ahead of the local clock.
        let end = now + if replace { CLOSE_GRACE_MS } else { 0 };
        for interval in Interval::ALL {
            // Prefer the exchange's final WebSocket values to early REST responses.
            let mut insert = tx.prepare(&format!("INSERT INTO {} VALUES (?, ?, ?, ?, ?, ?)
                ON CONFLICT(symbol, open_time) DO UPDATE SET
                open = excluded.open, high = excluded.high, low = excluded.low, close = excluded.close
                WHERE ?", interval.table()))?;
            for (_, symbol, candle) in candles.iter().filter(|(kind, _, _)| *kind == interval) {
                if candle.open_time < retention_start(now - CLOSE_GRACE_MS)
                    || candle.open_time + interval.ms() > end
                {
                    continue;
                }
                let changed = insert.execute(params![
                    symbol,
                    candle.open_time,
                    candle.open,
                    candle.high,
                    candle.low,
                    candle.close,
                    replace
                ])?;
                if changed > 0 && interval == Interval::Hour {
                    updated.push((symbol, candle));
                }
            }
        }
        tx.commit()?;
        if !updated.is_empty() {
            let mut hours = self
                .hourly
                .write()
                .map_err(|_| "hourly candle cache lock poisoned")?;
            for (symbol, candle) in updated {
                hours
                    .entry(symbol.clone())
                    .or_default()
                    .insert(candle.open_time, (candle.high, candle.low));
            }
            self.hour_updates.send_replace(());
        }
        Ok(())
    }

    fn save_live_candles(&self, candles: &LiveCandles, now: i64) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        for interval in Interval::ALL {
            let table = interval.live_table();
            let mut upsert = tx.prepare(&format!(
                "INSERT INTO {table} VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(symbol) DO UPDATE SET open_time = excluded.open_time,
                    open = excluded.open, high = excluded.high, low = excluded.low,
                    close = excluded.close, observed_at = excluded.observed_at
                WHERE excluded.open_time > {table}.open_time OR
                    (excluded.open_time = {table}.open_time
                     AND excluded.observed_at >= {table}.observed_at)"
            ))?;
            let current = interval.boundary(now);
            for ((_, symbol), live) in candles.iter().filter(|((kind, _), _)| *kind == interval) {
                let candle = live.candle;
                if candle.open_time != current || interval.boundary(live.observed_at) != current {
                    continue;
                }
                upsert.execute(params![
                    symbol,
                    candle.open_time,
                    candle.open,
                    candle.high,
                    candle.low,
                    candle.close,
                    live.observed_at
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn has_live_candle(&self, interval: Interval, symbol: &str, now: i64) -> Result<bool> {
        Ok(self.db()?.query_row(
            &interval.live_exists_query(),
            params![symbol, interval.boundary(now), now - LIVE_CANDLE_MAX_AGE_MS],
            |r| r.get(0),
        )?)
    }

    fn missing(
        &self,
        interval: Interval,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<(i64, i64)>> {
        if start >= end {
            return Ok(Vec::new());
        }
        let db = self.db()?;
        let mut query = db.prepare(&format!(
            "SELECT open_time FROM {} WHERE symbol = ?
            AND open_time >= ? AND open_time < ? ORDER BY open_time",
            interval.table()
        ))?;
        let rows = query.query_map(params![symbol, start, end], |row| row.get::<_, i64>(0))?;
        let mut missing = Vec::new();
        let mut cursor = start;
        for time in rows {
            let time = time?;
            if cursor < time {
                missing.push((cursor, time));
            }
            cursor = time + interval.ms();
        }
        if cursor < end {
            missing.push((cursor, end));
        }
        Ok(missing)
    }

    fn prune(&self, now: i64) -> Result<()> {
        let db = self.db()?;
        let cutoff = retention_start(now);
        for interval in Interval::ALL {
            db.execute(
                &format!("DELETE FROM {} WHERE open_time < ?", interval.table()),
                [cutoff],
            )?;
            db.execute(
                &format!("DELETE FROM {} WHERE open_time < ?", interval.live_table()),
                [interval.boundary(now)],
            )?;
        }
        self.hourly
            .write()
            .map_err(|_| "hourly candle cache lock poisoned")?
            .retain(|_, hours| {
                hours.retain(|&hour, _| hour >= cutoff);
                !hours.is_empty()
            });
        Ok(())
    }
}

fn reached_drop(open: f64, close: f64, remaining: f64) -> bool {
    let threshold = open * remaining;
    close <= threshold + threshold * f64::EPSILON * 4.0
}

async fn fill_gap(
    binance: &Binance,
    store: &Arc<CandleStore>,
    symbol: &str,
    interval: Interval,
    start: i64,
    end: i64,
) -> Result<()> {
    let observed_at = now_ms();
    let response = binance
        .get::<Vec<Vec<Value>>>(
            Endpoint::Klines,
            json!({
                "symbol":symbol, "interval":interval.name(), "startTime":start, "endTime":(end-1).min(observed_at),
                "limit":(end-start)/interval.ms(),
            }),
        )
        .await;
    // Backfill shares the venue's IP limit with the trading client.
    time::sleep(Duration::from_millis(125)).await;
    let rows = response.map_err(|error| error.reason())?;
    let mut bars = Vec::new();
    let mut live_candles = LiveCandles::new();
    for candle in rows
        .iter()
        .filter_map(|row| Candle::from_rest(interval, row, start, end))
    {
        if candle.open_time + interval.ms() <= observed_at - CLOSE_GRACE_MS {
            bars.push((interval, symbol.to_owned(), candle));
        } else if candle.open_time == interval.boundary(observed_at) {
            live_candles.insert(
                (interval, symbol.to_owned()),
                LiveCandle {
                    candle,
                    observed_at,
                },
            );
        }
    }
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let now = now_ms();
        if !bars.is_empty() {
            store.save(&bars, now, CandleSource::Rest)?;
        }
        if !live_candles.is_empty() {
            store.save_live_candles(&live_candles, now)?;
        }
        Ok(())
    })
    .await??;
    Ok(())
}

async fn backfill(
    binance: Arc<Binance>,
    store: Arc<CandleStore>,
    contracts: Vec<Contract>,
) -> Result<()> {
    for contract in contracts {
        for interval in Interval::ALL {
            let now = now_ms();
            let (start, end) = interval.window(now);
            let start = start.max(contract.onboard_at.div_euclid(interval.ms()) * interval.ms());
            let worker = Arc::clone(&store);
            let symbol = contract.id.clone();
            let gaps = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut gaps = worker.missing(interval, &symbol, start, end)?;
                if !worker.has_live_candle(interval, &symbol, now)? {
                    match gaps.last_mut() {
                        Some((_, gap_end)) if *gap_end == end => *gap_end += interval.ms(),
                        _ => gaps.push((end, end + interval.ms())),
                    }
                }
                Ok(gaps)
            })
            .await??;
            for (start, end) in gaps.into_iter().rev() {
                if let Err(error) =
                    fill_gap(&binance, &store, &contract.id, interval, start, end).await
                {
                    if error.to_string() == UpstreamError::RateLimit.reason() {
                        return Err(error);
                    }
                    eprintln!(
                        "Binance {} candle backfill for {}: {error}",
                        interval.name(),
                        contract.id
                    );
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn watch_candles(
    symbols: Vec<String>,
    sender: mpsc::Sender<CandleUpdate>,
    store: Arc<CandleStore>,
) {
    let streams: Vec<_> = symbols
        .iter()
        .flat_map(|symbol| {
            Interval::ALL.map(|interval| {
                format!("{}@kline_{}", symbol.to_ascii_lowercase(), interval.name())
            })
        })
        .collect();
    let subscribe = json!({"method":"SUBSCRIBE","params":streams,"id":1}).to_string();
    loop {
        if let Ok(Ok(mut socket)) = time::timeout(
            Duration::from_secs(10),
            connect_market_stream("wss://fstream.binance.com/market/ws"),
        )
        .await
        {
            if socket
                .send(Message::Text(subscribe.clone().into()))
                .await
                .is_ok()
            {
                while let Ok(Some(Ok(message))) =
                    time::timeout(Duration::from_secs(35), socket.next()).await
                {
                    match message {
                        Message::Text(text) => {
                            if let Some(update) = candle_update(&text) {
                                let symbol = match &update {
                                    CandleUpdate::Closed((_, symbol, _))
                                    | CandleUpdate::Live(_, symbol, _) => symbol,
                                };
                                if symbols.binary_search(symbol).is_ok() {
                                    store.publish(&update);
                                    if sender.send(update).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        Message::Ping(_) => {
                            if socket.flush().await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            }
        }
        time::sleep(Duration::from_secs(5)).await;
    }
}

async fn flush_candles(store: &Arc<CandleStore>, pending: &mut Vec<Bar>) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
    let writer = Arc::clone(store);
    match tokio::task::spawn_blocking(move || {
        writer.save(&batch, now_ms(), CandleSource::WebSocket)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("Unable to save Binance candles: {error}"),
        Err(error) => eprintln!("Binance candle writer stopped: {error}"),
    }
}

async fn flush_live_candles(store: &Arc<CandleStore>, pending: &mut LiveCandles) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
    let writer = Arc::clone(store);
    match tokio::task::spawn_blocking(move || writer.save_live_candles(&batch, now_ms())).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("Unable to save current Binance candles: {error}"),
        Err(error) => eprintln!("Binance current candle writer stopped: {error}"),
    }
}

fn queue_update(update: CandleUpdate, closed: &mut Vec<Bar>, live: &mut LiveCandles) {
    match update {
        CandleUpdate::Closed(bar) => closed.push(bar),
        CandleUpdate::Live(interval, symbol, candle) => {
            let latest = live.entry((interval, symbol)).or_insert(candle);
            if candle.observed_at >= latest.observed_at {
                *latest = candle;
            }
        }
    }
}

async fn update_warmup(
    store: &Arc<CandleStore>,
    contracts: &[Contract],
    warmup: &watch::Sender<CandleWarmup>,
) {
    let store = Arc::clone(store);
    let contracts = contracts.to_vec();
    match tokio::task::spawn_blocking(move || store.warmup(&contracts, now_ms())).await {
        Ok(Ok(status)) => {
            warmup.send_replace(status);
        }
        error => eprintln!("Unable to check Binance candle warmup: {error:?}"),
    }
}

pub(crate) async fn supervise(
    directory: Arc<Binance>,
    store: Arc<CandleStore>,
    warmup: watch::Sender<CandleWarmup>,
    mut stop: watch::Receiver<bool>,
) {
    let loader = Arc::clone(&store);
    let loaded = tokio::task::spawn_blocking(move || {
        let now = now_ms();
        loader.prune(now)?;
        loader.load_hours(now)
    })
    .await;
    if !matches!(loaded, Ok(Ok(()))) {
        eprintln!("Unable to restore Binance hourly candle cache: {loaded:?}");
    }

    let rest = Arc::new(Binance::new());
    let mut polling = time::interval(Duration::from_secs(60));
    let mut flush = time::interval(Duration::from_secs(1));
    let mut flush_live = time::interval(Duration::from_secs(5));
    polling.set_missed_tick_behavior(MissedTickBehavior::Skip);
    flush.set_missed_tick_behavior(MissedTickBehavior::Skip);
    flush_live.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (sender, mut receiver) = mpsc::channel(2 * BATCH_SIZE);
    let mut symbols = Vec::new();
    let mut contracts = Vec::new();
    let mut pending = Vec::new();
    let mut live_candles = LiveCandles::new();
    let mut feeds = JoinSet::new();
    let mut directories = JoinSet::new();
    let mut repairs = JoinSet::new();
    let mut last_prune_hour = Interval::Hour.boundary(now_ms());

    while !*stop.borrow() {
        tokio::select! {
            _ = stop.changed() => break,
            _ = polling.tick(), if directories.is_empty() => {
                let directory = Arc::clone(&directory);
                directories.spawn(async move { directory.directory(45_000).await });
            }
            updated = directories.join_next(), if !directories.is_empty() => {
                if let Some(Ok(Ok(updated))) = updated {
                    let next: Vec<_> = updated.contracts.iter().map(|contract| contract.id.clone()).collect();
                    if next != symbols {
                        // Withdraw the previous directory's permission before yielding to feed shutdown.
                        warmup.send_replace(CandleWarmup { total: next.len(), ..Default::default() });
                        feeds.shutdown().await;
                        for chunk in next.chunks(STREAMS_PER_CONNECTION) {
                            feeds.spawn(watch_candles(chunk.to_vec(), sender.clone(), store.clone()));
                        }
                        symbols = next;
                    }
                    contracts = updated.contracts;
                    if !warmup.borrow().ready {
                        update_warmup(&store, &contracts, &warmup).await;
                    }
                    if repairs.is_empty() {
                        repairs.spawn(backfill(Arc::clone(&rest), Arc::clone(&store), contracts.clone()));
                    }
                }
            }
            repaired = repairs.join_next(), if !repairs.is_empty() => {
                if !matches!(repaired, Some(Ok(Ok(())))) {
                    eprintln!("Binance candle backfill interrupted: {repaired:?}");
                } else if !warmup.borrow().ready {
                    update_warmup(&store, &contracts, &warmup).await;
                }
            }
            update = receiver.recv() => {
                if let Some(update) = update { queue_update(update, &mut pending, &mut live_candles); }
                if pending.len() >= BATCH_SIZE { flush_candles(&store, &mut pending).await; }
            }
            _ = flush_live.tick() => {
                if !live_candles.is_empty() {
                    flush_live_candles(&store, &mut live_candles).await;
                    if !warmup.borrow().ready && repairs.is_empty() {
                        update_warmup(&store, &contracts, &warmup).await;
                    }
                }
            }
            _ = flush.tick() => {
                flush_candles(&store, &mut pending).await;
                let hour = Interval::Hour.boundary(now_ms());
                if hour > last_prune_hour {
                    let writer = Arc::clone(&store);
                    if matches!(tokio::task::spawn_blocking(move || writer.prune(hour)).await, Ok(Ok(()))) {
                        last_prune_hour = hour;
                    }
                }
            }
        }
    }
    directories.shutdown().await;
    repairs.shutdown().await;
    feeds.shutdown().await;
    while let Ok(update) = receiver.try_recv() {
        queue_update(update, &mut pending, &mut live_candles);
    }
    flush_candles(&store, &mut pending).await;
    flush_live_candles(&store, &mut live_candles).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(interval: Interval, symbol: &str, time: i64) -> Bar {
        (
            interval,
            symbol.into(),
            Candle::new(interval, time, 100.0, 102.0, 99.0, 101.0).unwrap(),
        )
    }

    fn save_live_close(store: &CandleStore, interval: Interval, now: i64, close: f64) {
        let candle =
            Candle::new(interval, interval.boundary(now), 100.0, 100.0, close, close).unwrap();
        store
            .save_live_candles(
                &LiveCandles::from([(
                    (interval, "SOLUSDT".into()),
                    LiveCandle {
                        candle,
                        observed_at: now,
                    },
                )]),
                now,
            )
            .unwrap();
    }

    fn sol_contract() -> Contract {
        Contract {
            id: "SOLUSDT".into(),
            base: "SOL".into(),
            quote: "USDT".into(),
            kind: "swap".into(),
            onboard_at: 0,
        }
    }

    #[test]
    fn daily_drawdown_uses_beijing_day_open_and_a_current_close() {
        let store = CandleStore::open(Path::new(":memory:")).unwrap();
        let contract = sol_contract();
        let midnight = 40 * HOUR_MS;
        let now = midnight + 2 * HOUR_MS + 10 * MINUTE_MS;
        store
            .save(
                &[row(Interval::Hour, &contract.id, midnight)],
                now,
                CandleSource::Rest,
            )
            .unwrap();
        save_live_close(&store, Interval::Hour, now, 89.001);
        assert!(store.drawdown_triggered(&contract, now).is_err());
        save_live_close(&store, Interval::Hour, now, 89.0);
        assert!(store.drawdown_triggered(&contract, now).unwrap());
        save_live_close(&store, Interval::Minute, now + 1, 89.001);
        assert!(store.drawdown_triggered(&contract, now + 1).is_err());
        assert!(store
            .drawdown_triggered(&contract, now + LIVE_CANDLE_MAX_AGE_MS + 1)
            .is_err());

        let next_day = midnight + 24 * HOUR_MS;
        assert!(store.drawdown_triggered(&contract, next_day).is_err());
        save_live_close(&store, Interval::Hour, next_day + 1, 89.0);
        assert!(store.drawdown_triggered(&contract, next_day + 1).unwrap());
    }

    #[test]
    fn minute_drawdown_uses_fifteen_closed_bars_and_the_current_minute() {
        let store = CandleStore::open(Path::new(":memory:")).unwrap();
        let contract = sol_contract();
        let minute = 40 * HOUR_MS + 25 * MINUTE_MS;
        let now = minute + 10_000;
        let start = minute - 15 * MINUTE_MS;
        let bars: Vec<_> = (start..minute)
            .step_by(MINUTE_MS as usize)
            .map(|time| row(Interval::Minute, &contract.id, time))
            .collect();
        store.save(&bars[1..], now, CandleSource::Rest).unwrap();
        save_live_close(&store, Interval::Minute, now, 93.0);
        assert!(store.drawdown_triggered(&contract, now).is_err());

        store.save(&bars[..1], now, CandleSource::Rest).unwrap();
        assert!(store.drawdown_triggered(&contract, now).unwrap());
        assert!(store
            .drawdown_triggered(&contract, minute + MINUTE_MS)
            .is_err());
        save_live_close(&store, Interval::Minute, now + 1, 93.001);
        save_live_close(&store, Interval::Hour, now + 1, 93.001);
        assert!(!store.drawdown_triggered(&contract, now + 1).unwrap());
    }

    #[tokio::test]
    async fn directory_replacement_rechecks_the_current_symbols_even_at_the_same_count() {
        let store = Arc::new(CandleStore::open(Path::new(":memory:")).unwrap());
        let (tx, rx) = watch::channel(CandleWarmup {
            ready: true,
            complete: 1,
            total: 1,
        });
        let sol = sol_contract();
        let mut xrp = sol.clone();
        xrp.id = "XRPUSDT".into();
        update_warmup(&store, &[xrp.clone()], &tx).await;
        assert!(!rx.borrow().ready);
        tx.send_replace(CandleWarmup {
            ready: true,
            complete: 1,
            total: 1,
        });
        update_warmup(&store, &[sol, xrp], &tx).await;
        let status = *rx.borrow();
        assert!(!status.ready);
        assert_eq!((status.complete, status.total), (0, 2));
    }

    #[tokio::test]
    async fn scoring_wakes_on_the_correct_hour_close_before_sqlite_flush() {
        let store = CandleStore::open(Path::new(":memory:")).unwrap();
        let end = 40 * HOUR_MS;
        let start = end - HOUR_MS;
        let score = store.scoring_range("SOLUSDT", start, end, end + 100);
        tokio::pin!(score);
        assert!(futures::poll!(&mut score).is_pending());
        store.publish(&CandleUpdate::Closed(row(Interval::Hour, "XRPUSDT", start)));
        assert!(futures::poll!(&mut score).is_pending());
        store.publish(&CandleUpdate::Closed(row(Interval::Hour, "SOLUSDT", start)));
        assert_eq!(score.await, Some((102.0, 99.0)));
        assert_eq!(
            store
                .scoring_range("MISSING", start, end, end + 2_000)
                .await,
            None
        );
    }

    #[tokio::test]
    async fn alert_reads_committed_history_while_the_batch_writer_holds_a_transaction() {
        let path = std::env::temp_dir().join(format!(
            "playground-candles-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = Arc::new(CandleStore::open(&path).unwrap());
        let contract = sol_contract();
        let now = 42 * HOUR_MS + 10_000;
        store
            .save(
                &[row(Interval::Hour, &contract.id, 40 * HOUR_MS)],
                now,
                CandleSource::Rest,
            )
            .unwrap();
        save_live_close(&store, Interval::Hour, now, 89.0);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let writer = store.clone();
        let task = tokio::task::spawn_blocking(move || {
            let mut db = writer.db().unwrap();
            let tx = db.transaction().unwrap();
            tx.execute("DELETE FROM candle_1h", []).unwrap();
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            tx.rollback().unwrap();
        });
        ready.await.unwrap();
        let reader = store.clone();
        let check = tokio::task::spawn_blocking(move || reader.drawdown_triggered(&contract, now));
        let result = time::timeout(Duration::from_secs(1), check).await;
        release.send(()).unwrap();
        task.await.unwrap();
        assert!(result
            .expect("alert waited on batch writer")
            .unwrap()
            .unwrap());
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn alert_sees_minute_rollover_before_either_batch_is_flushed() {
        let contract = sol_contract();
        let minute = 40 * HOUR_MS + 25 * MINUTE_MS;
        let store = Arc::new(CandleStore::test_ready(&contract.id, minute - 1));
        assert!(store.drawdown_triggered(&contract, minute + 900).is_err());
        let (published, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let writer = store.clone();
        let task = tokio::spawn(async move {
            writer.publish(&CandleUpdate::Closed(row(
                Interval::Minute,
                "SOLUSDT",
                minute - MINUTE_MS,
            )));
            for (offset, close) in [(800, 92.0), (300, 99.0)] {
                let candle =
                    Candle::new(Interval::Minute, minute, 100.0, 100.0, close, close).unwrap();
                writer.publish(&CandleUpdate::Live(
                    Interval::Minute,
                    "SOLUSDT".into(),
                    LiveCandle {
                        candle,
                        observed_at: minute + offset,
                    },
                ));
            }
            published.send(()).unwrap();
            wait.await.unwrap();
        });
        ready.await.unwrap();
        assert!(store.drawdown_triggered(&contract, minute + 900).unwrap());
        release.send(()).unwrap();
        task.await.unwrap();
    }

    #[test]
    fn warmup_requires_24_closed_hours_60_closed_minutes_and_both_live_candles() {
        let store = CandleStore::open(Path::new(":memory:")).unwrap();
        let now = 48 * HOUR_MS + 12 * MINUTE_MS;
        let contract = |id: &str| Contract {
            id: id.into(),
            base: id.trim_end_matches("USDT").into(),
            quote: "USDT".into(),
            kind: "swap".into(),
            onboard_at: 0,
        };
        let contracts = [contract("SOLUSDT"), contract("ETHUSDT")];
        let (first_hour, _) = Interval::Hour.window(now);
        let (first_minute, _) = Interval::Minute.window(now);
        let bars: Vec<_> = Interval::ALL
            .into_iter()
            .flat_map(|interval| {
                let (start, end) = interval.window(now);
                (start..end)
                    .step_by(interval.ms() as usize)
                    .flat_map(move |at| {
                        [row(interval, "SOLUSDT", at), row(interval, "ETHUSDT", at)]
                    })
            })
            .filter(|(i, symbol, candle)| {
                (*i != Interval::Minute || symbol != "ETHUSDT" || candle.open_time != first_minute)
                    && (*i != Interval::Hour
                        || symbol != "SOLUSDT"
                        || candle.open_time != first_hour)
            })
            .collect();
        store.save(&bars, now, CandleSource::Rest).unwrap();
        assert_eq!(store.warmup(&contracts, now).unwrap().complete, 0);
        let live = |interval: Interval, symbol: &str| {
            (
                (interval, symbol.to_owned()),
                LiveCandle {
                    candle: row(interval, symbol, interval.boundary(now)).2,
                    observed_at: now,
                },
            )
        };
        store
            .save_live_candles(
                &LiveCandles::from([
                    live(Interval::Hour, "SOLUSDT"),
                    live(Interval::Hour, "ETHUSDT"),
                    live(Interval::Minute, "SOLUSDT"),
                ]),
                now,
            )
            .unwrap();
        assert_eq!(store.warmup(&contracts, now).unwrap().complete, 0);
        store
            .save(
                &[row(Interval::Hour, "SOLUSDT", first_hour)],
                now,
                CandleSource::Rest,
            )
            .unwrap();
        assert_eq!(store.warmup(&contracts, now).unwrap().complete, 1);
        store
            .save(
                &[row(Interval::Minute, "ETHUSDT", first_minute)],
                now,
                CandleSource::Rest,
            )
            .unwrap();
        assert_eq!(store.warmup(&contracts, now).unwrap().complete, 1);
        store
            .save_live_candles(&LiveCandles::from([live(Interval::Minute, "ETHUSDT")]), now)
            .unwrap();
        assert!(store.warmup(&contracts, now).unwrap().ready);
        assert!(!store.warmup(&[], now).unwrap().ready);
    }

    #[test]
    fn candle_stream_accepts_live_and_closed_usd_m_candles() {
        let event = |closed, interval, stream, time| {
            json!({
                "e":"kline","E":time+1,"s":"SOLUSDT","st":stream,
                "k":{"t":time,"i":interval,"x":closed,"o":"100","h":"102","l":"99","c":"101"}
            })
            .to_string()
        };
        assert_eq!(
            candle_update(&event(true, "1m", 1, MINUTE_MS)),
            Some(CandleUpdate::Closed(row(
                Interval::Minute,
                "SOLUSDT",
                MINUTE_MS
            )))
        );
        assert_eq!(
            candle_update(&event(true, "1h", 1, HOUR_MS)),
            Some(CandleUpdate::Closed(row(
                Interval::Hour,
                "SOLUSDT",
                HOUR_MS
            )))
        );
        assert!(matches!(candle_update(&event(false, "1h", 1, HOUR_MS)),
            Some(CandleUpdate::Live(Interval::Hour, _, LiveCandle { observed_at, .. })) if observed_at == HOUR_MS + 1));
        assert!(matches!(candle_update(&event(false, "1m", 1, MINUTE_MS)),
            Some(CandleUpdate::Live(Interval::Minute, _, LiveCandle { observed_at, .. })) if observed_at == MINUTE_MS + 1));
        assert_eq!(candle_update(&event(true, "15m", 1, MINUTE_MS)), None);
        assert_eq!(candle_update(&event(true, "1m", 2, MINUTE_MS)), None);
        assert_eq!(candle_update(&event(true, "1h", 1, MINUTE_MS)), None);
    }

    #[test]
    fn live_hour_updates_keep_the_latest_ohlc_and_remain_separate_from_closed_history() {
        let store = CandleStore::open(Path::new(":memory:")).unwrap();
        let current = 30 * HOUR_MS;
        let now = current + 15 * MINUTE_MS;
        let mut candle = row(Interval::Hour, "SOLUSDT", current).2;
        candle.high = 106.0;
        store
            .save_live_candles(
                &LiveCandles::from([(
                    (Interval::Hour, "SOLUSDT".into()),
                    LiveCandle {
                        candle,
                        observed_at: now,
                    },
                )]),
                now,
            )
            .unwrap();
        candle.high = 103.0;
        store
            .save_live_candles(
                &LiveCandles::from([(
                    (Interval::Hour, "SOLUSDT".into()),
                    LiveCandle {
                        candle,
                        observed_at: now - 1000,
                    },
                )]),
                now,
            )
            .unwrap();
        let high: f64 = store
            .db()
            .unwrap()
            .query_row(
                "SELECT high FROM candle_1h_live WHERE symbol = 'SOLUSDT'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(high, 106.0);
        assert!(store
            .has_live_candle(Interval::Hour, "SOLUSDT", now)
            .unwrap());
        assert!(!store
            .has_live_candle(Interval::Hour, "SOLUSDT", now + LIVE_CANDLE_MAX_AGE_MS + 1)
            .unwrap());
        assert!(!store
            .has_live_candle(Interval::Hour, "SOLUSDT", current + HOUR_MS)
            .unwrap());
        assert_eq!(
            store.hourly_range("SOLUSDT", current, current + HOUR_MS),
            None
        );
        store
            .save(
                &[(Interval::Hour, "SOLUSDT".into(), candle)],
                current + HOUR_MS,
                CandleSource::WebSocket,
            )
            .unwrap();
        assert_eq!(
            store.hourly_range("SOLUSDT", current, current + HOUR_MS),
            Some((103.0, 99.0))
        );
    }

    #[test]
    fn complete_old_minutes_supply_hours_and_websocket_close_supersedes_rest() {
        let path = std::env::temp_dir().join(format!(
            "playground-candles-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let store = CandleStore::open(&path).unwrap();
        let hour = 30 * HOUR_MS;
        let now = hour + HOUR_MS;
        let minutes: Vec<_> = (hour..now)
            .step_by(MINUTE_MS as usize)
            .map(|at| row(Interval::Minute, "SOLUSDT", at))
            .collect();
        store.save(&minutes, now, CandleSource::Rest).unwrap();
        store.load_hours(now).unwrap();
        assert_eq!(
            store.hourly_range("SOLUSDT", hour, now),
            Some((102.0, 99.0))
        );
        let mut corrected = row(Interval::Hour, "SOLUSDT", hour);
        corrected.2.high = 107.0;
        corrected.2.low = 96.0;
        store
            .save(&[corrected], now - 1, CandleSource::WebSocket)
            .unwrap();
        store
            .save(
                &[row(Interval::Hour, "SOLUSDT", hour)],
                now,
                CandleSource::Rest,
            )
            .unwrap();
        drop(store);

        let store = CandleStore::open(&path).unwrap();
        store.load_hours(now).unwrap();
        assert_eq!(
            store.hourly_range("SOLUSDT", hour, now),
            Some((107.0, 96.0))
        );
        assert!(store
            .missing(Interval::Hour, "SOLUSDT", hour, now)
            .unwrap()
            .is_empty());
        store.prune(hour + 25 * HOUR_MS).unwrap();
        for interval in Interval::ALL {
            assert_eq!(
                store.missing(interval, "SOLUSDT", hour, now).unwrap(),
                vec![(hour, now)]
            );
        }
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn cold_backfill_requests_25_hours_and_61_minutes_including_live_candles() {
        use axum::{extract::Query, routing::get, Json, Router};
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&requests);
        let app = Router::new().route(
            "/klines",
            get(
                move |Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["symbol"], "SOLUSDT");
                    let interval = match query["interval"].as_str() {
                        "1h" => Interval::Hour,
                        "1m" => Interval::Minute,
                        _ => panic!("unexpected interval"),
                    };
                    let from: i64 = query["startTime"].parse().unwrap();
                    let end: i64 = query["endTime"].parse::<i64>().unwrap() + 1;
                    let count: i64 = query["limit"].parse().unwrap();
                    assert_eq!(count, (end - 1 - from) / interval.ms() + 1);
                    received.lock().unwrap().push((interval, count, from, end));
                    Json(
                        (from..end)
                            .step_by(interval.ms() as usize)
                            .map(|at| {
                                json!([at, "100", "102", "99", "101", "0", at + interval.ms() - 1])
                            })
                            .collect::<Vec<_>>(),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let binance = Arc::new(Binance::with_test_rest_endpoint(&format!(
            "http://{}",
            listener.local_addr().unwrap()
        )));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Arc::new(CandleStore::open(Path::new(":memory:")).unwrap());
        let contracts = vec![Contract {
            id: "SOLUSDT".into(),
            base: "SOL".into(),
            quote: "USDT".into(),
            kind: "swap".into(),
            onboard_at: 0,
        }];
        backfill(binance, Arc::clone(&store), contracts)
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|&(interval, count, _, _)| (interval, count))
                .collect::<Vec<_>>(),
            vec![(Interval::Hour, 25), (Interval::Minute, 61)]
        );
        for &(interval, count, from, requested_end) in requests.iter() {
            let current = from + (count - 1) * interval.ms();
            let end = interval
                .boundary(requested_end - 1 - CLOSE_GRACE_MS)
                .min(current);
            assert!(store
                .missing(interval, "SOLUSDT", from, end)
                .unwrap()
                .is_empty());
            let now = now_ms();
            if current == interval.boundary(now) {
                assert!(store.has_live_candle(interval, "SOLUSDT", now).unwrap());
                assert_eq!(
                    store
                        .missing(interval, "SOLUSDT", current, current + interval.ms())
                        .unwrap(),
                    vec![(current, current + interval.ms())],
                );
            }
        }
        server.abort();
    }
}
