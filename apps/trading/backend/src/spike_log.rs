use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Instant;

use chrono::{DateTime, FixedOffset, SecondsFormat};
use serde::Serialize;
use serde_json::{json, Value};

use crate::now_ms;

static LOG: OnceLock<Sender<Message>> = OnceLock::new();
static QUEUED_TRACES: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicUsize = AtomicUsize::new(0);
const TRACE_QUEUE_LIMIT: usize = 4_096;

enum Message {
    Record(Record, bool),
    Flush(tokio::sync::oneshot::Sender<()>),
}

pub(crate) fn start() -> io::Result<PathBuf> {
    let name = std::env::var_os("PLAYGROUND_SPIKE_LOG")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "logs/market-spike.log".into());
    let path = crate::app_root().join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new().name("market-spike-log".into()).spawn(move || {
        if let Err(error) = write_records(file, receive) {
            eprintln!("写入异动策略日志失败：{error}");
        }
    })?;
    let _ = LOG.set(send);
    system("service", "started", Value::Null);
    Ok(path)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    timestamp_ms: i64,
    event: &'static str,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    timing: Option<AlertTiming>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Value::is_null")]
    details: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlertTiming {
    trigger_at_ms: i64,
    elapsed_since_trigger_ms: i64,
}

impl AlertTiming {
    fn new(trigger: i64, now: i64) -> Self {
        Self {
            trigger_at_ms: trigger,
            elapsed_since_trigger_ms: now.saturating_sub(trigger),
        }
    }
}

fn write_records(mut file: File, receive: Receiver<Message>) -> io::Result<()> {
    for message in receive {
        let (record, trace) = match message {
            Message::Record(record, trace) => (record, trace),
            Message::Flush(done) => {
                file.sync_data()?;
                let _ = done.send(());
                continue;
            }
        };
        if trace {
            QUEUED_TRACES.fetch_sub(1, Ordering::Relaxed);
        }
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            write_record(&mut file, &Record {
                event: "log_queue", status: "dropped".into(), details: json!({"count":dropped}),
                timestamp_ms: record.timestamp_ms, symbol: None, timing: None, duration_ms: None,
            })?;
        }
        write_record(&mut file, &record)?;
    }
    Ok(())
}

fn write_record(file: &mut impl Write, record: &Record) -> io::Result<()> {
    let timestamp = DateTime::from_timestamp_millis(record.timestamp_ms).map(|time| {
        time.with_timezone(&FixedOffset::east_opt(28_800).unwrap())
            .to_rfc3339_opts(SecondsFormat::Millis, false)
    });
    #[derive(Serialize)]
    struct Line<'a> {
        timestamp: Option<String>,
        pid: u32,
        #[serde(flatten)]
        record: &'a Record,
    }
    let mut line = serde_json::to_vec(&Line { timestamp, pid: std::process::id(), record })?;
    line.push(b'\n');
    file.write_all(&line)
}

fn send(trace: bool, make_record: impl FnOnce() -> Record) {
    let Some(log) = LOG.get() else { return; };
    // Alert snapshots share the writer with the timing traces and bypass the trace limit.
    if trace && QUEUED_TRACES.fetch_add(1, Ordering::Relaxed) >= TRACE_QUEUE_LIMIT {
        QUEUED_TRACES.fetch_sub(1, Ordering::Relaxed);
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if log.send(Message::Record(make_record(), trace)).is_err() && trace {
        QUEUED_TRACES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) async fn flush() {
    if let Some(log) = LOG.get() {
        let (done, flushed) = tokio::sync::oneshot::channel();
        if log.send(Message::Flush(done)).is_ok() {
            let _ = flushed.await;
        }
    }
}

pub(crate) fn system(event: &'static str, status: &str, details: Value) {
    send(true, || Record {
        timestamp_ms: now_ms(), event, status: status.to_owned(), symbol: None,
        timing: None, duration_ms: None, details,
    });
}

#[derive(Clone, Copy)]
pub(crate) struct SpikeTrace<'a> {
    symbol: &'a str,
    pub(crate) trigger: Option<i64>,
}

impl<'a> SpikeTrace<'a> {
    pub(crate) fn new(symbol: &'a str, trigger: impl Into<Option<i64>>) -> Self {
        Self { symbol, trigger: trigger.into() }
    }

    pub(crate) fn event(self, event: &'static str, status: &str, details: Value) {
        self.record(event, status, None, details, true);
    }

    pub(crate) fn snapshot(self, event: &'static str, status: &str, details: Value) {
        self.record(event, status, None, details, false);
    }

    fn record(self, event: &'static str, status: &str, duration_ms: Option<u64>, details: Value, trace: bool) {
        if let Some(trigger) = self.trigger {
            send(trace, || {
                let now = now_ms();
                Record {
                    timestamp_ms: now, event, status: status.to_owned(), symbol: Some(self.symbol.to_owned()),
                    timing: Some(AlertTiming::new(trigger, now)), duration_ms, details,
                }
            });
        }
    }

    pub(crate) fn stage(self, event: &'static str) -> Stage<'a> {
        self.stage_with_details(event, Value::Null)
    }

    pub(crate) fn stage_with_details(self, event: &'static str, details: Value) -> Stage<'a> {
        let start = Instant::now();
        self.event(event, "started", details.clone());
        Stage { trace: self, event, start, details, finished: false }
    }

    pub(crate) async fn measure<T>(self, event: &'static str, job: impl Future<Output = T>) -> T {
        let stage = self.stage(event);
        let result = job.await;
        stage.finish("completed", Value::Null);
        result
    }

    pub(crate) async fn measure_result<T, E>(
        self, event: &'static str, job: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let stage = self.stage(event);
        let result = job.await;
        stage.finish(if result.is_ok() { "completed" } else { "failed" }, Value::Null);
        result
    }

    pub(crate) async fn measure_timeout<T>(
        self, event: &'static str, deadline: tokio::time::Instant, job: impl Future<Output = T>,
    ) -> Result<T, tokio::time::error::Elapsed> {
        let stage = self.stage(event);
        let result = tokio::time::timeout_at(deadline, job).await;
        stage.finish(if result.is_ok() { "completed" } else { "timed-out" }, Value::Null);
        result
    }
}

pub(crate) struct Stage<'a> {
    trace: SpikeTrace<'a>,
    event: &'static str,
    start: Instant,
    details: Value,
    finished: bool,
}

impl Stage<'_> {
    pub(crate) fn finish(mut self, status: &str, details: Value) {
        self.finished = true;
        self.record(status, details);
    }

    pub(crate) fn finish_snapshot(mut self, status: &str, details: Value) {
        self.finished = true;
        self.trace.record(self.event, status, Some(self.start.elapsed().as_millis() as u64), details, false);
    }

    fn record(&self, status: &str, details: Value) {
        let details = if details.is_null() { self.details.clone() } else { details };
        self.trace.record(self.event, status, Some(self.start.elapsed().as_millis() as u64), details, true);
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.record("cancelled", Value::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_time_since_alert_and_appends_one_json_line_per_event() {
        let trigger = 1_700_000_000_000;
        let mut log = Vec::new();
        for (status, elapsed) in [("started", 5_125), ("completed", 8_004)] {
            write_record(&mut log, &Record {
                timestamp_ms: trigger + elapsed, event: "wait_order_rate_limit", status: status.into(),
                symbol: Some("BTCUSDT".into()), timing: Some(AlertTiming::new(trigger, trigger + elapsed)),
                duration_ms: None, details: Value::Null,
            }).unwrap();
        }
        write_record(&mut log, &Record {
            timestamp_ms: trigger, event: "service", status: "started".into(),
            symbol: None, timing: None, duration_ms: None, details: Value::Null,
        }).unwrap();
        let rows: Vec<Value> = std::str::from_utf8(&log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows[0]["timestamp"], "2023-11-15T06:13:25.125+08:00");
        assert_eq!(rows[1]["triggerAtMs"], trigger);
        assert_eq!(rows[1]["elapsedSinceTriggerMs"], 8_004);
        assert!(rows[1].get("deadlineAtMs").is_none());
        assert!(rows[1].get("remainingMs").is_none());
        assert!(rows[2].get("triggerAtMs").is_none());
    }
}
