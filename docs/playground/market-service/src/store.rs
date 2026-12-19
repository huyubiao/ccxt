use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::notifications::{trade_notifications, TradeNotification};
use crate::now_ms;
use crate::strategy::{Rule, MARKET_SPIKE_ID as STRATEGY, MARKET_SPIKE_NAME, SPIKE_DEADLINE_MS};
use crate::trading::Trade;

const ACTIVE: &str = "json_extract(watch, '$.status') IN ('starting', 'watching')";
const VISIBLE: &str = "json_extract(watch, '$.deleted') IS NULL";
const LEASE_MS: i64 = 15_000;
const RETENTION_MS: i64 = 30 * 86_400_000;
pub(crate) const ALERT_HISTORY_LIMIT: i64 = 1_000;
const TRADE_OPERATION_MS: i64 = 60_000;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Copy)]
pub(crate) enum EntryStage {
    Pending,
    Claim,
    Submitting,
}

pub fn write_private_json(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let directory = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let saved = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(data)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if saved.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    saved
}

pub struct Store(Mutex<Connection>, PathBuf);

pub struct TradeOperation {
    store: Arc<Store>,
    trade_id: String,
    owner: String,
    renewal: JoinHandle<()>,
}

impl Drop for TradeOperation {
    fn drop(&mut self) {
        self.renewal.abort();
        if let Ok(db) = self.store.db() {
            let _ = db.execute("DELETE FROM trade_operation WHERE tradeId = ? AND owner = ?", [&self.trade_id, &self.owner]);
        }
    }
}

pub struct Delivery {
    pub id: String,
    pub event: TradeNotification,
    pub attempts: i64,
}

impl Store {
    pub fn open_default() -> Result<Self> {
        let path = std::env::var_os("PLAYGROUND_MONITOR_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".cache/market-monitor/monitor.sqlite"));
        Self::open(&path)
    }

    #[cfg(test)]
    pub fn open_memory() -> Result<Self> {
        Self::open(Path::new(":memory:"))
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.execute_batch(include_str!("store.sql"))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let has_table = |table| {
            tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?)",
                [table],
                |row| row.get::<_, bool>(0),
            )
        };
        if !has_table("auto_order_strategy_watch")? {
            tx.execute_batch("CREATE TABLE auto_order_strategy_watch (
                symbol TEXT NOT NULL, strategyId TEXT NOT NULL, watch TEXT NOT NULL, time INTEGER NOT NULL,
                PRIMARY KEY (symbol, strategyId)
            );")?;
            if has_table("auto_order_watch")? {
                tx.execute_batch("INSERT INTO auto_order_strategy_watch
                    SELECT old.symbol, json_extract(source.value, '$.id'),
                        json_object('symbol', old.symbol,
                            'strategy', json_object('id', json_extract(source.value, '$.id'), 'name', json_extract(source.value, '$.name')),
                            'time', json_extract(source.value, '$.time'),
                            'status', CASE WHEN json_extract(old.watch, '$.status') IN ('queued', 'starting', 'watching')
                                THEN 'stopped' ELSE json_extract(old.watch, '$.status') END,
                            'quote', json_extract(old.watch, '$.quote')),
                        json_extract(source.value, '$.time')
                    FROM auto_order_watch AS old, json_each(old.watch, '$.sources') AS source;")?;
            }
        }
        tx.execute("UPDATE monitor_alert SET delivery='disabled' WHERE delivery IN ('queued','sending')", [])?;
        tx.commit()?;
        Ok(Self(Mutex::new(db), path.to_owned()))
    }

    pub fn trading_account_path(&self) -> Option<PathBuf> {
        (self.1 != Path::new(":memory:")).then(|| self.1.with_extension("binance-account.json"))
    }

    pub(crate) fn minute_candle_path(&self) -> PathBuf {
        self.1.with_extension("candles.sqlite")
    }

    fn db(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.0
            .lock()
            .map_err(|_| "market monitor database lock poisoned".into())
    }

    pub(crate) fn spike_opening_paused_until(&self, symbol: &str, now: i64) -> Result<Option<i64>> {
        Ok(self.db()?.query_row(
            "SELECT until FROM monitor_opening_pause WHERE symbol = ? AND until > ?",
            params![symbol, now], |row| row.get(0),
        ).optional()?)
    }

    pub fn rule(&self) -> Result<Rule> {
        Ok(read_rule(&*self.db()?)?.unwrap_or_default())
    }

    pub fn save_rule(&self, rule: Rule) -> Result<()> {
        self.save_rule_guarded(rule, |_| Ok(()))
    }

    pub(crate) fn save_rule_guarded(&self, rule: Rule, validate: impl FnOnce(Option<Rule>) -> Result<()>) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = read_rule(&tx)?;
        validate(previous)?;
        Self::write_rule(&tx, previous, rule)?;
        tx.commit()?;
        Ok(())
    }

    fn write_rule(tx: &Connection, previous: Option<Rule>, rule: Rule) -> Result<()> {
        if previous != Some(rule) {
            Self::interrupt_pending_evaluations(tx)?;
        }
        tx.execute("INSERT INTO monitor_rule VALUES (1, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [serde_json::to_string(&rule)?])?;
        if !rule.enabled {
            tx.execute("INSERT INTO auto_order_strategy_stop VALUES (?, 1) ON CONFLICT(strategyId) DO UPDATE SET version = version + 1", [STRATEGY])?;
            tx.execute(&format!("UPDATE auto_order_strategy_watch SET watch = json_set(watch, '$.status', 'stopped') WHERE strategyId = ? AND {ACTIVE}"), [STRATEGY])?;
            tx.execute(
                "DELETE FROM auto_order_signal WHERE json_extract(signal, '$.strategy.id') = ?",
                [STRATEGY],
            )?;
        }
        Ok(())
    }

    pub(crate) fn save_trading_account(
        &self, config: &impl serde::Serialize, logout: bool, validate: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if logout && read_rule(&tx)?.is_some_and(|rule| rule.enabled) {
            return Err("策略正在运行，请先停止策略再登出币安账号。".into());
        }
        if !Self::read_active_trades(&tx)?.is_empty() {
            return Err("还有进行中的策略交易，结束后才能登录或登出币安账号。".into());
        }
        validate()?;
        Self::disable_auto_trade_in(&tx).map_err(|_| "无法关闭旧账号的自动下单设置。")?;
        if let Some(path) = self.trading_account_path() {
            write_private_json(&path, config).map_err(|_| "无法保存币安账号设置。")?;
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn disable_auto_trade(&self) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::disable_auto_trade_in(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn disable_auto_trade_in(db: &Connection) -> Result<()> {
        let changed = db.execute("UPDATE monitor_rule SET value = json_set(value, '$.continuation.autoTrade', json('false'))
            WHERE key = 1 AND json_extract(value, '$.continuation.autoTrade') = 1", [])?;
        if changed > 0 {
            Self::interrupt_pending_evaluations(db)?;
        }
        Ok(())
    }

    fn interrupt_pending_evaluations(db: &Connection) -> Result<()> {
        db.execute("UPDATE monitor_alert SET event = CASE json_extract(event, '$.continuation.status')
                WHEN 'pending' THEN json_set(event, '$.continuation.status', 'interrupted')
                ELSE json_set(event, '$.continuation.invalidated', json('true')) END
            WHERE json_extract(event, '$.continuation.status') IN ('pending', 'submitting')", [])?;
        db.execute("UPDATE monitor_alert SET event = CASE json_extract(event, '$.openingOrder.status')
                WHEN 'pending' THEN json_set(event, '$.openingOrder.status', 'interrupted')
                ELSE json_set(event, '$.openingOrder.invalidated', json('true')) END
            WHERE json_extract(event, '$.openingOrder.status') IN ('pending', 'submitting')", [])?;
        Ok(())
    }

    pub fn stop_version(&self) -> Result<i64> {
        Ok(self
            .db()?
            .query_row(
                "SELECT version FROM auto_order_strategy_stop WHERE strategyId = ?",
                [STRATEGY],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub fn heartbeat(&self, owner: &str, state: &str, now: i64) -> Result<bool> {
        Self::renew_monitor(&*self.db()?, owner, state, now)
    }

    pub(crate) fn claim_monitor_on_startup(&self, owner: &str, now: i64) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::renew_monitor(&tx, owner, "idle", now)? {
            return Ok(false);
        }
        if let Some(rule) = read_rule(&tx)?.filter(|rule| rule.enabled) {
            Self::write_rule(&tx, Some(rule), Rule { enabled: false, ..rule })?;
        }
        tx.commit()?;
        Ok(true)
    }

    fn renew_monitor(db: &Connection, owner: &str, state: &str, now: i64) -> Result<bool> {
        Ok(db.execute(
            "UPDATE monitor_worker SET owner = ?, heartbeat = ?, state = ?
            WHERE key = 1 AND (owner = ? OR owner IS NULL OR heartbeat <= ?)",
            params![owner, now, state, owner, now - LEASE_MS],
        )? == 1)
    }

    pub fn release(&self, owner: &str) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_worker SET owner = NULL, heartbeat = 0 WHERE owner = ?",
            [owner],
        )?;
        Ok(())
    }

    pub fn reset_watches(&self, owner: &str) -> Result<()> {
        self.db()?.execute(&format!("UPDATE auto_order_strategy_watch SET watch = json_set(watch, '$.status', 'stopped')
            WHERE {ACTIVE} AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?)"), [owner])?;
        Ok(())
    }

    pub fn interrupt_spikes(&self, owner: &str) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_spike SET status = 'interrupted' WHERE status = 'pending'
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?)",
            [owner],
        )?;
        Ok(())
    }

    pub fn status(&self, now: i64) -> Result<Value> {
        let db = self.db()?;
        let rule = read_rule(&db)?;
        let worker: String = db.query_row("SELECT CASE WHEN owner IS NOT NULL AND heartbeat > ? THEN state ELSE 'offline' END FROM monitor_worker WHERE key = 1", [now - LEASE_MS], |row| row.get(0))?;
        let offline = worker == "offline";
        let records = query_json(&db, "SELECT json_object('id',id,'event',json(event),'confirmedAt',confirmedAt,'delivery',delivery,
            'attempts',attempts,'lastAttempt',lastAttempt,'lastResult',lastResult)
            FROM monitor_alert AS alert WHERE NOT EXISTS (SELECT 1 FROM monitor_deleted_spike WHERE symbol = json_extract(alert.event, '$.symbol')
                AND time = json_extract(alert.event, '$.time') AND threshold = json_extract(alert.event, '$.threshold'))
            ORDER BY confirmedAt DESC, id DESC LIMIT ?", [ALERT_HISTORY_LIMIT])?;
        let spikes = query_json(&db, "SELECT json_set(event, '$.status', CASE WHEN ? AND status = 'pending' THEN 'interrupted' ELSE status END)
            FROM monitor_spike AS spike WHERE NOT EXISTS (SELECT 1 FROM monitor_deleted_spike WHERE id = spike.id)
            ORDER BY time DESC, id DESC LIMIT ?", params![offline, ALERT_HISTORY_LIMIT])?;
        let watches = query_json(&db, &format!("SELECT CASE WHEN ? AND {ACTIVE} THEN json_set(watch,'$.status','stopped') ELSE watch END
            FROM auto_order_strategy_watch WHERE {VISIBLE} ORDER BY CASE WHEN {ACTIVE} THEN 0 ELSE 1 END, time DESC
            LIMIT max(100, (SELECT COUNT(*) FROM auto_order_strategy_watch WHERE {VISIBLE} AND {ACTIVE}))"), [offline])?;
        let requests = query_json(&db, "SELECT json_object('id',id,'strategyId',strategyId,'symbol',symbol,'side',side,'amount',amount,'time',time)
            FROM (SELECT *,row_number() OVER (PARTITION BY strategyId ORDER BY time DESC,id DESC) AS rank FROM auto_order_request)
            WHERE rank <= 100 ORDER BY time DESC, id DESC", [])?;
        Ok(
            json!({"configured": rule.is_some(), "rule": rule.unwrap_or_default(), "worker": worker,
            "records": records, "spikes": spikes, "autoOrders": watches, "autoOrderRequests": requests}),
        )
    }

    pub fn record_spike(&self, event: &Value) -> Result<()> {
        self.db()?.execute("INSERT INTO monitor_spike VALUES (?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET event = excluded.event, status = excluded.status",
            params![spike_id(event), event.to_string(), event["time"].as_i64(), event["status"].as_str()])?;
        Ok(())
    }

    pub fn delete_spikes(&self, spikes: &[Value]) -> Result<()> {
        let entries: Vec<_> = spikes
            .iter()
            .map(|spike| {
                json!([
                    spike_id(spike),
                    spike["symbol"],
                    spike["time"],
                    spike["threshold"]
                ])
            })
            .collect();
        self.db()?.execute("INSERT OR IGNORE INTO monitor_deleted_spike (id, symbol, time, threshold)
            SELECT json_extract(value, '$[0]'),json_extract(value, '$[1]'),json_extract(value, '$[2]'),json_extract(value, '$[3]') FROM json_each(?)",
            [serde_json::to_string(&entries)?])?;
        Ok(())
    }

    pub fn delete_watches(&self, watches: &[Value]) -> Result<()> {
        self.db()?.execute("UPDATE auto_order_strategy_watch SET watch = json_set(watch, '$.deleted', 1)
            WHERE (symbol,strategyId,time) IN (SELECT json_extract(value,'$.symbol'),json_extract(value,'$.strategy.id'),
                json_extract(value,'$.time') FROM json_each(?))", [serde_json::to_string(watches)?])?;
        Ok(())
    }

    pub fn confirm(
        &self,
        id: &str,
        event: &Value,
        rule: Rule,
        owner: &str,
        version: i64,
        now: i64,
    ) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_rule(&tx)? != Some(rule) {
            return Ok(false);
        }
        let signal = json!({"strategy": {"id": STRATEGY, "name": MARKET_SPIKE_NAME}, "symbol": event["symbol"], "time": event["time"]});
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO monitor_alert (id,event,confirmedAt,delivery,nextAttempt)
            SELECT ?,?,?,'disabled',? WHERE EXISTS (SELECT 1 FROM monitor_worker WHERE key=1 AND owner=?)
            AND COALESCE((SELECT version FROM auto_order_strategy_stop WHERE strategyId=?),0)=?",
            params![
                id,
                event.to_string(),
                now,
                now,
                owner,
                STRATEGY,
                version
            ],
        )? == 1;
        if inserted {
            if let (Some(symbol), Some(_)) = (event["symbol"].as_str(), event["roundId"].as_str()) {
                tx.execute("INSERT OR REPLACE INTO monitor_round(symbol,event,confirmedAt) VALUES (?,?,?)",
                    params![symbol, event.to_string(), now])?;
            }
            if event["openingOrder"]["status"] == "drawdown-paused" {
                tx.execute("INSERT INTO monitor_opening_pause (symbol, until) VALUES (?, ?)
                    ON CONFLICT(symbol) DO UPDATE SET until = excluded.until
                    WHERE excluded.until > monitor_opening_pause.until",
                    params![event["symbol"].as_str(), event["openingOrder"]["pausedUntil"].as_i64()])?;
            }
            tx.execute(
                "INSERT INTO auto_order_signal VALUES (?,?)",
                params![id, signal.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn signals(&self) -> Result<Vec<Value>> {
        query_json(&*self.db()?, "SELECT json_object('id',id,'signal',json(signal)) FROM auto_order_signal ORDER BY rowid LIMIT 100", [])
    }

    pub fn finish_signal(&self, id: &str, owner: &str) -> Result<()> {
        self.db()?.execute("DELETE FROM auto_order_signal WHERE id=? AND EXISTS (SELECT 1 FROM monitor_worker WHERE key=1 AND owner=?)", [id,owner])?;
        Ok(())
    }

    pub fn save_watch(&self, watch: &Value, owner: &str, version: i64) -> Result<()> {
        self.db()?.execute("INSERT INTO auto_order_strategy_watch (symbol,strategyId,watch,time)
            SELECT ?,?,?,? WHERE EXISTS (SELECT 1 FROM monitor_worker WHERE key=1 AND owner=?)
            AND COALESCE((SELECT version FROM auto_order_strategy_stop WHERE strategyId=?),0)=?
            ON CONFLICT(symbol,strategyId) DO UPDATE SET watch = CASE
              WHEN auto_order_strategy_watch.time=excluded.time AND json_extract(auto_order_strategy_watch.watch,'$.deleted')=1
              THEN json_set(excluded.watch,'$.deleted',1) ELSE excluded.watch END,time=excluded.time
            WHERE auto_order_strategy_watch.time <= excluded.time", params![watch["symbol"].as_str(), STRATEGY, watch.to_string(), watch["time"].as_i64(), owner, STRATEGY, version])?;
        Ok(())
    }

    pub fn save_context(&self, id: &str, context: &Value) -> Result<()> {
        self.db()?.execute(
            "UPDATE monitor_alert SET event=json_set(event,'$.context',json(?)) WHERE id=?",
            params![context.to_string(), id],
        )?;
        Ok(())
    }

    pub fn round_alert(&self, round_id: &str, before: Option<i64>) -> Result<Option<Value>> {
        let sql = if before.is_some() {
            "SELECT event FROM monitor_alert WHERE json_extract(event,'$.roundId')=?1
                AND json_extract(event,'$.time') < ?2 ORDER BY json_extract(event,'$.time') DESC LIMIT 1"
        } else {
            "SELECT event FROM monitor_alert WHERE json_extract(event,'$.roundId')=?1
                AND ?2 IS NULL ORDER BY json_extract(event,'$.time') ASC LIMIT 1"
        };
        let value: Option<String> = self.db()?.query_row(sql, params![round_id, before], |row| row.get(0)).optional()?;
        value.map(|value| serde_json::from_str(&value).map_err(Into::into)).transpose()
    }

    pub fn save_round_market_state(
        &self, round_id: &str, first_trigger_time: i64, state: &Value, issue: &Value,
    ) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event=json_set(event,'$.marketState',json(?3),'$.marketStateIssue',json(?4))
            WHERE json_extract(event,'$.roundId')=?1 AND json_extract(event,'$.time')=?2
            AND json_type(event,'$.marketState') IS NULL",
            params![round_id, first_trigger_time, state.to_string(), issue.to_string()])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn save_spike_protection_error(&self, id: &str, owner: &str, error: &str) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.protectionError', ?1)
            WHERE id = ?2 AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?3)",
            params![error, id, owner])?;
        Ok(())
    }

    pub(crate) fn allow_spike_order(
        &self, id: &str, owner: &str, version: i64, rule: Rule, now: i64, stage: EntryStage,
    ) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !rule.enabled || !rule.continuation.auto_trade || read_rule(&tx)? != Some(rule) {
            return Ok(false);
        }
        let status = if matches!(stage, EntryStage::Submitting) { "submitting" } else { "pending" };
        let allowed: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM monitor_alert WHERE id = ?
            AND json_extract(event, '$.openingOrder.status') = ?
            AND json_type(event, '$.openingOrder.invalidated') IS NULL
            AND json_extract(event, '$.time') > ?
            AND json_type(event, '$.observationMinutes') IS NULL
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ? AND heartbeat > ?)
            AND COALESCE((SELECT version FROM auto_order_strategy_stop WHERE strategyId = ?), 0) = ?)",
            params![id, status, now - SPIKE_DEADLINE_MS, owner, now - LEASE_MS, STRATEGY, version], |row| row.get(0))?;
        if allowed && matches!(stage, EntryStage::Claim) {
            tx.execute("UPDATE monitor_alert SET event = json_set(event, '$.openingOrder.status', 'submitting') WHERE id = ?", [id])?;
        }
        tx.commit()?;
        Ok(allowed)
    }

    pub fn finish_spike_opening(&self, id: &str, result: &Value) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.openingOrder', json(?))
            WHERE id = ? AND json_extract(event, '$.openingOrder.status') IN ('pending', 'submitting')",
            params![result.to_string(), id])?;
        Ok(())
    }

    pub(crate) fn allow_spike_increase(
        &self, id: &str, owner: &str, version: i64, rule: Rule, now: i64, stage: EntryStage,
    ) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !rule.enabled || !rule.continuation.auto_trade || read_rule(&tx)? != Some(rule) {
            return Ok(false);
        }
        let status = if matches!(stage, EntryStage::Submitting) { "submitting" } else { "pending" };
        let allowed: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM monitor_alert AS first WHERE id = ?
            AND json_extract(event, '$.continuation.status') = ?
            AND json_type(event, '$.continuation.invalidated') IS NULL
            AND json_extract(event, '$.time') > ?
            AND json_type(event, '$.observationMinutes') IS NULL
            AND json_extract(event, '$.level') BETWEEN 1 AND 4
            AND NOT EXISTS (SELECT 1 FROM monitor_alert AS later
                WHERE json_extract(later.event, '$.roundId') = json_extract(first.event, '$.roundId')
                AND json_extract(later.event, '$.level') > 4)
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ? AND heartbeat > ?)
            AND COALESCE((SELECT version FROM auto_order_strategy_stop WHERE strategyId = ?), 0) = ?)",
            params![id, status, now - SPIKE_DEADLINE_MS, owner, now - LEASE_MS, STRATEGY, version], |row| row.get(0))?;
        if allowed && matches!(stage, EntryStage::Claim) {
            tx.execute("UPDATE monitor_alert SET event = json_set(event, '$.continuation.status', 'submitting') WHERE id = ?", [id])?;
        }
        tx.commit()?;
        Ok(allowed)
    }

    pub fn interrupt_spike_openings(&self, owner: &str) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.openingOrder.status',
            CASE json_extract(event, '$.openingOrder.status') WHEN 'submitting' THEN 'unknown' ELSE 'interrupted' END)
            WHERE json_extract(event, '$.openingOrder.status') IN ('pending', 'submitting')
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?)", [owner])?;
        Ok(())
    }

    pub fn finish_spike_evaluation(&self, id: &str, result: &Value) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.continuation', json(?))
            WHERE id = ? AND json_extract(event, '$.continuation.status') IN ('pending', 'submitting')",
            params![result.to_string(), id])?;
        Ok(())
    }

    pub fn save_spike_metrics(&self, id: &str, owner: &str, metrics: &Value, score: Option<&Value>) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = CASE WHEN ?4 IS NULL
            THEN json_set(event, '$.continuation.metrics', json(?3))
            ELSE json_set(event, '$.continuation.metrics', json(?3), '$.continuation.score', json(?4)) END
            WHERE id = ?1 AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?2)",
            params![id, owner, metrics.to_string(), score.map(Value::to_string)])?;
        Ok(())
    }

    pub fn fail_spike_evaluation(&self, id: &str, owner: &str, error: &str) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.continuation.status', 'failed',
            '$.continuation.error', ?3) WHERE id = ?1 AND json_extract(event, '$.continuation.status') = 'pending'
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?2)", params![id, owner, error])?;
        Ok(())
    }

    pub fn interrupt_spike_evaluations(&self, owner: &str, recover_submitting: bool) -> Result<()> {
        self.db()?.execute("UPDATE monitor_alert SET event = json_set(event, '$.continuation.status',
            CASE json_extract(event, '$.continuation.status') WHEN 'submitting' THEN 'unknown' ELSE 'interrupted' END)
            WHERE (json_extract(event, '$.continuation.status') = 'pending'
                OR (? AND json_extract(event, '$.continuation.status') = 'submitting'))
            AND EXISTS (SELECT 1 FROM monitor_worker WHERE key = 1 AND owner = ?)", params![recover_submitting, owner])?;
        Ok(())
    }

    pub fn claim_delivery(&self, now: i64) -> Result<Option<Delivery>> {
        let mut db = self.db()?;
        if !read_rule(&db)?.is_some_and(|rule| rule.notify) {
            return Ok(None);
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE trade_notification SET delivery='unknown' WHERE delivery='sending' AND lastAttempt<=?", [now - 60_000])?;
        // A fill can precede the first score. Leave only that round queued during its
        // existing lookup window, without spending a delivery attempt or blocking other rounds.
        let row = tx.query_row("UPDATE trade_notification SET delivery='sending',attempts=attempts+1,lastAttempt=?1
            WHERE id=(SELECT n.id FROM trade_notification n WHERE n.delivery='queued' AND n.nextAttempt<=?1
                AND NOT EXISTS (SELECT 1 FROM monitor_alert a
                    WHERE json_extract(a.event,'$.roundId')=json_extract(n.event,'$.round_id')
                    AND json_extract(a.event,'$.time')>?2
                    AND json_type(a.event,'$.observationMinutes') IS NULL
                    AND json_extract(a.event,'$.continuation.status')='pending'
                    AND json_extract(a.event,'$.continuation.score.total') IS NULL)
                ORDER BY n.nextAttempt,n.rowid LIMIT 1)
            AND EXISTS (SELECT 1 FROM monitor_rule WHERE key=1 AND json_extract(value,'$.notify')=1)
            RETURNING id,event,attempts", [now, now - crate::spike_trade::MARKET_STATE_TIMEOUT_MS], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
            }).optional()?;
        tx.commit()?;
        row.map(|(id, event, attempts)| {
            Ok(Delivery {
                id,
                event: serde_json::from_str(&event)?,
                attempts,
            })
        })
        .transpose()
    }

    pub fn finish_delivery(&self, id: &str, attempts: i64, status: &str, now: i64) -> Result<()> {
        let retry = matches!(status, "failed" | "rate-limited" | "config-unavailable") && attempts < 3;
        self.db()?.execute("UPDATE trade_notification SET delivery=?,nextAttempt=? WHERE id=? AND attempts=? AND delivery='sending'",
            params![if retry {"queued"} else {status}, now + attempts * 60_000, id, attempts])?;
        Ok(())
    }

    /// Store the trade and its new notifications together, including when a fill is recovered later.
    pub(crate) fn save_managed_trade(&self, trade: &Trade) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if trade.strategy.id == STRATEGY && read_rule(&tx)?.is_some_and(|rule| rule.notify) {
            let previous: Option<String> = tx.query_row("SELECT data FROM trade WHERE id=?", [&trade.id], |row| row.get(0)).optional()?;
            if let Some(previous) = previous {
                let previous = serde_json::from_str(&previous)?;
                for (event, due) in trade_notifications(&previous, trade, now_ms()) {
                    tx.execute("INSERT OR IGNORE INTO trade_notification (id,event,delivery,nextAttempt) VALUES (?,?,'queued',?)",
                        params![event.id(), serde_json::to_string(&event)?, due])?;
                }
            }
        }
        Self::write_trade(&tx, &trade.to_value())?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn save_trade(&self, trade: &Value) -> Result<()> {
        Self::write_trade(&*self.db()?, trade)
    }

    /// Serializes exchange changes even when the standalone monitor and web app share a database.
    pub fn begin_trade_operation(self: &Arc<Self>, trade_id: &str) -> Result<Option<TradeOperation>> {
        let owner = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let acquired = self.db()?.execute("INSERT INTO trade_operation VALUES (?, ?, ?)
            ON CONFLICT(tradeId) DO UPDATE SET owner = excluded.owner, expiresAt = excluded.expiresAt
            WHERE trade_operation.expiresAt <= ?", params![trade_id, owner, now + TRADE_OPERATION_MS, now])? == 1;
        if !acquired {
            return Ok(None);
        }
        let renewal = {
            let store = Arc::downgrade(self);
            let trade_id = trade_id.to_owned();
            let owner = owner.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    let Some(store) = store.upgrade() else { break; };
                    let updated = store.db().and_then(|db| Ok(db.execute(
                        "UPDATE trade_operation SET expiresAt = ? WHERE tradeId = ? AND owner = ?",
                        params![now_ms() + TRADE_OPERATION_MS, trade_id, owner],
                    )?));
                    if matches!(updated, Ok(0)) { break; }
                }
            })
        };
        Ok(Some(TradeOperation { store: Arc::clone(self), trade_id: trade_id.to_owned(), owner, renewal }))
    }

    pub fn reserve_trade(&self, trade: &Value, check: impl FnOnce(&[Value]) -> Result<()>) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check(&Self::read_active_trades(&tx)?)?;
        Self::write_trade(&tx, trade)?;
        tx.commit()?;
        Ok(())
    }

    fn write_trade(db: &Connection, trade: &Value) -> Result<()> {
        let id = trade["id"].as_str().ok_or("trade id missing")?;
        let symbol = trade["symbol"].as_str().ok_or("trade symbol missing")?;
        let status = trade["status"].as_str().ok_or("trade status missing")?;
        let opened_at = trade["openedAt"].as_i64().ok_or("trade time missing")?;
        db.execute(
            "INSERT INTO trade VALUES (?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET
                symbol = excluded.symbol, status = excluded.status, data = excluded.data",
            params![id, symbol, status, opened_at, serde_json::to_string(trade)?],
        )?;
        Ok(())
    }

    /// Trades whose position may still exist on the exchange.
    pub fn active_symbols(&self) -> Result<std::collections::HashSet<String>> {
        let db = self.db()?;
        let mut stmt = db.prepare("SELECT DISTINCT symbol FROM trade WHERE status IN ('opening','open','closing')")?;
        let symbols = stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(symbols)
    }

    pub fn alert_rounds(&self) -> Result<Vec<Value>> {
        query_json(&*self.db()?, "SELECT json_object('event',json(event),'confirmedAt',confirmedAt) FROM monitor_round", [])
    }

    pub fn active_trades(&self) -> Result<Vec<Value>> {
        Self::read_active_trades(&*self.db()?)
    }

    fn read_active_trades(db: &Connection) -> Result<Vec<Value>> {
        query_json(
            db,
            "SELECT data FROM trade WHERE status IN ('opening', 'open', 'closing') ORDER BY openedAt",
            [],
        )
    }

    pub fn trade(&self, id: &str) -> Result<Option<Value>> {
        Ok(query_json(&*self.db()?, "SELECT data FROM trade WHERE id = ?", [id])?
            .into_iter()
            .next())
    }

    pub fn recent_trades(&self, limit: i64) -> Result<Vec<Value>> {
        Self::trade_rows(&*self.db()?, limit, 0)
    }

    fn trade_rows(db: &Connection, limit: i64, offset: i64) -> Result<Vec<Value>> {
        query_json(db,
            "SELECT data FROM trade ORDER BY CASE WHEN status IN ('opening', 'open', 'closing') THEN 0 ELSE 1 END,
                openedAt DESC, id DESC LIMIT ? OFFSET ?",
            params![limit, offset],
        )
    }

    pub(crate) fn trade_page(&self, limit: i64, offset: i64) -> Result<(Vec<Value>, i64)> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        let count = tx.query_row("SELECT count(*) FROM trade", [], |row| row.get(0))?;
        let rows = Self::trade_rows(&tx, limit, offset)?;
        tx.commit()?;
        Ok((rows, count))
    }

    /// Remove completed trades as one batch. A missing ID is safe to retry.
    pub fn delete_finished_trades(&self, ids: &[String]) -> Result<bool> {
        let ids = serde_json::to_string(ids)?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let blocked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM trade WHERE id IN (SELECT value FROM json_each(?))
                AND (status NOT IN ('closed', 'failed') OR EXISTS (
                    SELECT 1 FROM trade_operation WHERE tradeId = trade.id AND expiresAt > ?)))",
            params![ids, now_ms()],
            |row| row.get(0),
        )?;
        if blocked {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM trade WHERE id IN (SELECT value FROM json_each(?)) AND status IN ('closed', 'failed')",
            [&ids],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn prune(&self, now: i64) -> Result<()> {
        let db = self.db()?;
        let cutoff = now - RETENTION_MS;
        db.execute(
            "DELETE FROM monitor_alert WHERE confirmedAt < ? AND delivery != 'sending'",
            [cutoff],
        )?;
        db.execute("DELETE FROM monitor_spike WHERE time < ?", [cutoff])?;
        db.execute("DELETE FROM monitor_deleted_spike AS deleted WHERE time < ? AND NOT EXISTS (SELECT 1 FROM monitor_alert
            WHERE json_extract(event,'$.symbol')=deleted.symbol AND json_extract(event,'$.time')=deleted.time
            AND json_extract(event,'$.threshold')=deleted.threshold)", [cutoff])?;
        db.execute(
            &format!("DELETE FROM auto_order_strategy_watch WHERE time < ? AND NOT ({ACTIVE})"),
            [cutoff],
        )?;
        db.execute("DELETE FROM auto_order_request WHERE time < ?", [cutoff])?;
        db.execute("DELETE FROM auto_order_signal WHERE NOT EXISTS (SELECT 1 FROM monitor_alert WHERE id=auto_order_signal.id)", [])?;
        db.execute("DELETE FROM trade_operation WHERE expiresAt <= ?", [now])?;
        db.execute("DELETE FROM trade_notification WHERE nextAttempt < ?", [cutoff])?;
        db.execute("DELETE FROM monitor_opening_pause WHERE until <= ?", [now])?;
        Ok(())
    }
}

fn read_rule(db: &Connection) -> Result<Option<Rule>> {
    let saved: Option<String> = db
        .query_row("SELECT value FROM monitor_rule WHERE key = 1", [], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(saved) = saved else {
        return Ok(None);
    };
    let mut saved: Value = serde_json::from_str(&saved)?;
    // Older rules that only monitored downward moves had no upward threshold.
    if let Some(settings) = saved.as_object_mut() {
        let up = settings.entry("up").or_insert(Value::Null);
        if up.is_null() {
            *up = json!(Rule::default().up);
        }
    }
    let rule = Rule::from_settings(saved)?;
    Ok(Some(rule.restore_saved()))
}

fn query_json(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut query = db.prepare_cached(sql)?;
    let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

pub fn spike_id(event: &Value) -> String {
    format!(
        "{}:{}:{}",
        event["symbol"].as_str().unwrap_or_default(),
        event["time"].as_i64().unwrap_or_default(),
        event["threshold"].as_f64().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trade_pages_cover_all_rows_even_with_equal_open_times() {
        let store = Store::open_memory().unwrap();
        for id in 0..105 {
            store.save_trade(&json!({
                "id":format!("t{id:03}"),"symbol":"TESTUSDT",
                "status": if id == 0 { "open" } else { "closed" }, "openedAt":1
            })).unwrap();
        }
        let (mut first, total) = store.trade_page(100, 0).unwrap();
        let (last, _) = store.trade_page(100, 100).unwrap();
        assert_eq!(total, 105);
        assert_eq!(first[0]["id"], "t000");
        assert_eq!(last.len(), 5);
        first.extend(last);
        assert_eq!(first, store.recent_trades(105).unwrap());
        assert_eq!(first.iter().map(|row| row["id"].as_str().unwrap()).collect::<std::collections::HashSet<_>>().len(), 105);
    }

    #[test]
    fn deletes_finished_trades_atomically_and_accepts_a_retry() {
        let store = Store::open_memory().unwrap();
        for phase in ["opening", "open", "closing", "closed", "failed"] {
            store.save_trade(&json!({
                "id": phase, "symbol": "BTCUSDT", "status": phase, "openedAt": 1
            })).unwrap();
        }
        assert!(!store.delete_finished_trades(&["closed".into(), "open".into()]).unwrap());
        assert!(store.trade("closed").unwrap().is_some());
        let selection = ["failed".into(), "closed".into()];
        assert!(store.delete_finished_trades(&selection).unwrap());
        assert!(store.delete_finished_trades(&selection).unwrap());
        assert!(store.trade("closed").unwrap().is_none());
        assert!(store.trade("failed").unwrap().is_none());
        assert_eq!(store.recent_trades(100).unwrap().len(), 3);
        assert_eq!(store.active_trades().unwrap().len(), 3);
    }

    #[test]
    fn reads_legacy_rule_with_current_alert_limits() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let legacy = json!({"enabled":true,"notify":false,"up":130,"seconds":30,"turnoverMultiple":120,
            "continuation":{"lookbackHours":24,"maxRangePercent":10,"initialNotional":25,"maxRoundNotional":20}});
        store.db().unwrap().execute("INSERT INTO monitor_rule VALUES (1, ?)", [legacy.to_string()]).unwrap();
        let restored = store.rule().unwrap();
        assert_eq!(restored.up, 100.0);
        assert_eq!(restored.continuation.lookback_hours, 24);
        assert_eq!(restored.continuation.initial_notional, 25.0);
        assert!(restored.is_valid());
        let status = store.status(1_000).unwrap();
        assert!(status["rule"].get("turnoverMultiple").is_none());
        assert!(status["rule"]["continuation"].get("maxRangePercent").is_none());
        assert_eq!(status["rule"]["continuation"]["maxRoundNotional"], 25.0);
    }

    #[test]
    fn old_down_only_rule_defaults_to_five_percent_up() {
        let store = Store::open_memory().unwrap();
        let legacy = json!({"enabled":true,"notify":false,"up":null,"down":-9,"seconds":40,"turnoverMultiple":3});
        store.db().unwrap().execute("INSERT INTO monitor_rule VALUES (1, ?)", [legacy.to_string()]).unwrap();
        let old = store.rule().unwrap();
        assert!(old.enabled);
        assert_eq!(old.up, 5.0);
        assert_eq!(old.seconds, 40);
        assert!(old.is_valid());
        let current = &store.status(1000).unwrap()["rule"];
        assert!(current.get("down").is_none());
        assert_eq!(current["observation"], json!({"minutes":15,"upPercent":3.0}));
        assert!(!old.continuation.auto_trade);
        assert_eq!(old.continuation.lookback_hours, 12);
        assert!(current["continuation"].get("turnoverMultiple").is_none());
        assert_eq!(old.continuation.stop_loss_percent, 1.0);
        assert_eq!(old.continuation.take_profit_percent, 1.0);
        assert_eq!(old.continuation.initial_notional, 5.0);
    }

    #[test]
    fn first_round_market_state_is_immutable_and_upgrades_are_selected_by_time() {
        let store = Store::open_memory().unwrap();
        for (id, time, level) in [("first", 1000, 3), ("upgrade", 2000, 5), ("later", 3000, 6)] {
            let event = json!({"roundId":"round","time":time,"level":level});
            store.db().unwrap().execute(
                "INSERT INTO monitor_alert(id,event,confirmedAt,delivery,nextAttempt) VALUES(?,?,0,'disabled',0)",
                params![id,event.to_string()]).unwrap();
        }
        let state = json!({"points":25,"kind":"uptrend","start":0,"end":900});
        store.save_round_market_state("round", 1000, &state, &Value::Null).unwrap();
        store.save_round_market_state("round", 1000, &Value::Null, &Value::Null).unwrap();
        assert_eq!(store.round_alert("round", None).unwrap().unwrap()["marketState"], state);
        let previous = store.round_alert("round", Some(3000)).unwrap().unwrap();
        assert_eq!(previous["level"], 5);
        assert!(previous.get("marketState").is_none());
        assert_eq!(store.round_alert("round", Some(2000)).unwrap().unwrap()["level"], 3);
        assert!(store.round_alert("round", Some(1000)).unwrap().is_none());
    }

    #[test]
    fn unavailable_market_state_is_cached_without_substituting_an_upgrade_for_a_missing_first_alert() {
        let store = Store::open_memory().unwrap();
        for (id, round, time) in [("first", "round", 1000), ("upgrade", "other", 2000)] {
            let event = json!({"roundId":round,"time":time});
            store.db().unwrap().execute(
                "INSERT INTO monitor_alert(id,event,confirmedAt,delivery,nextAttempt) VALUES(?,?,0,'disabled',0)",
                params![id,event.to_string()]).unwrap();
        }
        let issue = json!({"reason":"incomplete-klines","details":{"expectedRows":499,"receivedRows":497}});
        store.save_round_market_state("round", 1000, &Value::Null, &issue).unwrap();
        store.save_round_market_state("round", 1000, &json!({"points":35}), &Value::Null).unwrap();
        let first = store.round_alert("round", None).unwrap().unwrap();
        assert_eq!(first.get("marketState"), Some(&Value::Null));
        assert_eq!(first["marketStateIssue"], issue);
        store.save_round_market_state("other", 1000, &json!({"points":35}), &Value::Null).unwrap();
        assert!(store.round_alert("other", None).unwrap().unwrap().get("marketState").is_none());
    }

    #[test]
    fn preserves_upward_settings_when_replacing_a_legacy_rule() {
        let store = Store::open_memory().unwrap();
        let legacy = json!({
            "enabled": false, "notify": false, "up": 6.5, "down": -9, "seconds": 30,
            "turnoverMultiple": 3, "observation": {"minutes": 22, "upPercent": 3.25, "downPercent": 7}
        });
        store.db().unwrap().execute("INSERT INTO monitor_rule VALUES (1, ?)", [legacy.to_string()]).unwrap();
        let rule = Rule {
            up: 6.5,
            observation: crate::strategy::ObservationRule { minutes: 22, up_percent: 3.25 },
            ..Rule::default()
        };
        assert_eq!(store.rule().unwrap(), rule);
        store.save_rule(rule).unwrap();
        assert_eq!(store.rule().unwrap(), rule);
        assert_eq!(store.status(1_000).unwrap()["rule"]["observation"], json!({"minutes":22,"upPercent":3.25}));
    }

    #[test]
    fn simultaneous_symbols_cannot_both_reserve_the_last_account_slot() {
        let path = std::env::temp_dir().join(format!("playground-reserve-{}.sqlite", uuid::Uuid::new_v4()));
        let first = Store::open(&path).unwrap();
        let second = Store::open(&path).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let reserve = |store: &Store, symbol: &str| {
            assert!(store.active_trades().unwrap().is_empty());
            barrier.wait();
            let trade = json!({"id":symbol,"symbol":symbol,"status":"opening","openedAt":1});
            store.reserve_trade(&trade, |active| {
                if !active.is_empty() { return Err("account full".into()); }
                Ok(())
            }).map_err(|error| error.to_string())
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| reserve(&first, "BTCUSDT"));
            let b = reserve(&second, "ETHUSDT");
            let mut results = [a.join().unwrap(), b];
            results.sort();
            assert_eq!(results, [Ok(()), Err("account full".to_owned())]);
        });
        assert_eq!(first.active_trades().unwrap().len(), 1);
        drop(first);
        drop(second);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_rejected_reservation_does_not_create_an_opening_trade() {
        let store = Store::open_memory().unwrap();
        let first = json!({"id":"first","symbol":"BTCUSDT","status":"opening","openedAt":1});
        store.reserve_trade(&first, |active| {
            assert!(active.is_empty());
            Ok(())
        }).unwrap();
        let second = json!({"id":"second","symbol":"BTCUSDT","status":"opening","openedAt":2});
        assert!(store.reserve_trade(&second, |active| {
            assert_eq!(active, &[first]);
            Err("already opening".into())
        }).is_err());
        assert!(store.trade("second").unwrap().is_none());
    }

    #[tokio::test]
    async fn an_operation_lease_prevents_another_connection_from_changing_or_deleting_the_trade() {
        let path = std::env::temp_dir().join(format!("playground-lease-{}.sqlite", uuid::Uuid::new_v4()));
        let first = Arc::new(Store::open(&path).unwrap());
        let second = Arc::new(Store::open(&path).unwrap());
        first.save_trade(&json!({"id":"first","symbol":"BTCUSDT","status":"closed","openedAt":1})).unwrap();
        let lease = first.begin_trade_operation("first").unwrap().unwrap();
        assert!(second.begin_trade_operation("first").unwrap().is_none());
        assert!(!second.delete_finished_trades(&["first".into()]).unwrap());
        drop(lease);
        assert!(second.begin_trade_operation("first").unwrap().is_some());
        assert!(second.delete_finished_trades(&["first".into()]).unwrap());
        drop(first);
        drop(second);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn competing_startups_only_the_lease_holder_can_disable_the_rule() {
        let path = std::env::temp_dir().join(format!("playground-startup-{}.sqlite", uuid::Uuid::new_v4()));
        let first = Store::open(&path).unwrap();
        let second = Store::open(&path).unwrap();
        let rule = Rule { enabled: true, ..Rule::default() };
        first.save_rule(rule).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let now = now_ms();
        let winner = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                first.claim_monitor_on_startup("first", now).unwrap()
            });
            barrier.wait();
            let b = second.claim_monitor_on_startup("second", now).unwrap();
            assert_ne!(a.join().unwrap(), b);
            if b { "second" } else { "first" }
        });
        assert!(!first.rule().unwrap().enabled);
        assert_eq!(first.stop_version().unwrap(), 1);
        first.save_rule(rule).unwrap();
        assert!(!second.claim_monitor_on_startup("late", now + 1).unwrap());
        assert!(first.heartbeat(winner, "connected", now + 2).unwrap());
        assert_eq!(second.rule().unwrap(), rule);
        assert_eq!(second.stop_version().unwrap(), 1);
        assert!(second.claim_monitor_on_startup("takeover", now + LEASE_MS + 2).unwrap());
        assert_eq!(first.stop_version().unwrap(), 2);
        drop(first);
        drop(second);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn drawdown_pause_survives_restart_and_expires_at_the_latest_deadline() {
        let path = std::env::temp_dir().join(format!("playground-drawdown-{}.sqlite", uuid::Uuid::new_v4()));
        let now = now_ms();
        let until = now + crate::strategy::DRAWDOWN_PAUSE_MS;
        let store = Store::open(&path).unwrap();
        let rule = Rule { enabled: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        store.heartbeat("owner", "connected", now).unwrap();
        let event = |deadline| json!({"symbol":"SOLUSDT","time":now,
            "openingOrder":{"status":"drawdown-paused","pausedUntil":deadline}});
        assert!(store.confirm("first", &event(until - 1_000), rule, "owner", 0, now).unwrap());
        assert!(store.confirm("second", &event(until), rule, "owner", 0, now).unwrap());
        assert!(!store.confirm("second", &event(until + 1_000), rule, "owner", 0, now).unwrap());
        assert!(!store.confirm("interrupted", &event(until + 1_000), rule, "other", 0, now).unwrap());
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.spike_opening_paused_until("SOLUSDT", until - 1).unwrap(), Some(until));
        assert_eq!(store.spike_opening_paused_until("SOLUSDT", until).unwrap(), None);
        assert_eq!(store.spike_opening_paused_until("XRPUSDT", now).unwrap(), None);
        store.prune(until).unwrap();
        assert_eq!(store.spike_opening_paused_until("SOLUSDT", until - 1).unwrap(), None);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_first_alert_cannot_claim_or_submit_at_its_deadline() {
        let store = Store::open_memory().unwrap();
        let mut rule = Rule { enabled: true, ..Rule::default() };
        rule.continuation.auto_trade = true;
        store.save_rule(rule).unwrap();
        let now = now_ms();
        store.heartbeat("owner", "connected", now).unwrap();
        for (id, age, expected) in [("fresh", SPIKE_DEADLINE_MS - 1, true), ("expired", SPIKE_DEADLINE_MS, false)] {
            let pending = json!({"symbol":"BTCUSDT","time":now - age,
                "openingOrder":{"status":"pending"},"continuation":{"status":"pending"}});
            assert!(store.confirm(id, &pending, rule, "owner", 0, now).unwrap());
            store.finish_spike_evaluation(id, &json!({"status":"timed-out"})).unwrap();
            assert_eq!(store.allow_spike_order(id, "owner", 0, rule, now, EntryStage::Claim).unwrap(), expected);
            assert_eq!(store.allow_spike_order(id, "owner", 0, rule, now, EntryStage::Submitting).unwrap(), expected);
            assert!(!store.allow_spike_order(id, "owner", 0, rule, now + 1, EntryStage::Submitting).unwrap());
        }
    }

    #[test]
    fn a_signal_can_be_claimed_once_and_disarming_interrupts_unclaimed_signals() {
        let store = Store::open_memory().unwrap();
        let mut rule = Rule { enabled: true, ..Rule::default() };
        rule.continuation.auto_trade = true;
        store.save_rule(rule).unwrap();
        store.heartbeat("owner", "connected", 5_000).unwrap();
        let pending = json!({"symbol":"BTCUSDT","time":5000,"threshold":5,"change":5,"openingOrder":{"status":"pending"},"continuation":{"status":"pending"}});
        assert!(store.confirm("first", &pending, rule, "owner", 0, 5_000).unwrap());
        assert!(!store.allow_spike_order("first", "other", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(store.allow_spike_order("first", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(!store.allow_spike_order("first", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(store.confirm("second", &pending, rule, "owner", 0, 5_000).unwrap());
        let mut upgrade = pending.clone();
        upgrade["observationMinutes"] = json!(15);
        assert!(store.confirm("upgrade", &upgrade, rule, "owner", 0, 5_000).unwrap());
        assert!(!store.allow_spike_order("upgrade", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        store.disable_auto_trade().unwrap();
        store.save_rule(rule).unwrap();
        assert!(!store.allow_spike_order("second", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(!store.allow_spike_order("first", "owner", 0, rule, 5_000, EntryStage::Submitting).unwrap());
        store.interrupt_spike_openings("owner").unwrap();
        let status = store.status(5_000).unwrap();
        let records = status["records"].as_array().unwrap();
        let opening = |id| &records.iter().find(|row| row["id"] == id).unwrap()["event"]["openingOrder"];
        assert_eq!(opening("second")["status"], "interrupted");
        assert_eq!(opening("first")["status"], "unknown");
    }

    #[test]
    fn a_scored_increase_only_claims_the_first_alert_once_and_checks_all_levels() {
        let store = Store::open_memory().unwrap();
        let mut rule = Rule { enabled: true, ..Rule::default() };
        rule.continuation.auto_trade = true;
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        let pending = |round: &str, level, time| json!({"symbol":"BTCUSDT","roundId":round,"level":level,
            "time":time,"continuation":{"status":"pending"}});
        assert!(store.confirm("first", &pending("allowed", 4, 5_000), rule, "owner", 0, 5_000).unwrap());
        assert!(store.allow_spike_increase("first", "owner", 0, rule, 5_000, EntryStage::Pending).unwrap());
        assert!(store.allow_spike_increase("first", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(!store.allow_spike_increase("first", "owner", 0, rule, 5_000, EntryStage::Claim).unwrap());
        assert!(store.allow_spike_increase("first", "owner", 0, rule, 5_000, EntryStage::Submitting).unwrap());
        assert!(!store.allow_spike_increase("first", "owner", 0, rule, 5_000 + SPIKE_DEADLINE_MS, EntryStage::Submitting).unwrap());
        store.disable_auto_trade().unwrap();
        store.save_rule(rule).unwrap();
        assert!(!store.allow_spike_increase("first", "owner", 0, rule, 5_000, EntryStage::Submitting).unwrap());

        assert!(store.confirm("claimed", &pending("in-flight", 3, 5_001), rule, "owner", 0, 5_001).unwrap());
        assert!(store.allow_spike_increase("claimed", "owner", 0, rule, 5_001, EntryStage::Claim).unwrap());
        let mut high = pending("in-flight", 5, 5_002);
        high["observationMinutes"] = json!(15);
        assert!(store.confirm("higher", &high, rule, "owner", 0, 5_002).unwrap());
        assert!(!store.allow_spike_increase("claimed", "owner", 0, rule, 5_003, EntryStage::Submitting).unwrap());

        assert!(store.confirm("early", &pending("blocked", 1, 5_001), rule, "owner", 0, 5_001).unwrap());
        let mut upgrade = pending("blocked", 5, 5_002);
        upgrade["observationMinutes"] = json!(15);
        assert!(store.confirm("high", &upgrade, rule, "owner", 0, 5_002).unwrap());
        upgrade["level"] = json!(4);
        upgrade["time"] = json!(5_003);
        assert!(store.confirm("downgrade", &upgrade, rule, "owner", 0, 5_003).unwrap());
        for id in ["early", "high", "downgrade"] {
            assert!(!store.allow_spike_increase(id, "owner", 0, rule, 5_003, EntryStage::Claim).unwrap());
        }
    }

    #[test]
    fn protection_errors_and_alert_scores_persist_independently() {
        let store = Store::open_memory().unwrap();
        let rule = Rule { enabled: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        let pending = json!({"symbol":"BTCUSDT","time":5000,"threshold":5,
            "continuation":{"status":"pending"}});
        assert!(store.confirm("first", &pending, rule, "owner", 0, 5_000).unwrap());
        store.save_spike_protection_error("first", "owner", "更新止损超时").unwrap();
        store.save_spike_protection_error("first", "another owner", "旧后台错误").unwrap();
        let score = json!({"status":"evaluated","score":{"total":95}});
        store.finish_spike_evaluation("first", &score).unwrap();
        let status = store.status(5_000).unwrap();
        let saved = &status["records"][0]["event"];
        assert_eq!(saved["continuation"], score);
        assert_eq!(saved["protectionError"], "更新止损超时");
    }    #[test]
    fn evaluation_metrics_survive_an_interruption_or_failed_outcome() {
        let store = Store::open_memory().unwrap();
        let rule = Rule { enabled: true, ..Rule::default() };
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        let pending = json!({"symbol":"BTCUSDT","time":5000,"threshold":5,
            "continuation":{"status":"pending"}});
        let metrics = json!({"marketState":{"status":"ready","data":{"points":95}}});
        for (id, outcome) in [("interrupted", "interrupted"), ("failed", "failed")] {
            assert!(store.confirm(id, &pending, rule, "owner", 0, 5_000).unwrap());
            store.save_spike_metrics(id, "owner", &metrics, Some(&json!({"total":65}))).unwrap();
            if outcome == "interrupted" {
                store.interrupt_spike_evaluations("owner", false).unwrap();
            } else {
                store.fail_spike_evaluation(id, "owner", "failed to read account state").unwrap();
            }
        }
        let status = store.status(5_000).unwrap();
        for row in status["records"].as_array().unwrap() {
            assert_eq!(row["event"]["continuation"]["status"], row["id"]);
            assert_eq!(row["event"]["continuation"]["metrics"], metrics);
            assert_eq!(row["event"]["continuation"]["score"]["total"], 65);
        }
    }

    #[test]
    fn disable_discards_signals_and_prevents_a_stale_worker_from_reopening_a_watch() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let mut rule = Rule {
            enabled: true,
            ..Rule::default()
        };
        let event = json!({"symbol":"BTCUSDT","time":5000,"threshold":-5,"change":-5});
        store.save_rule(rule).unwrap();
        assert!(store.heartbeat("owner", "connected", 5_000).unwrap());
        assert!(!store.heartbeat("another owner", "idle", 5_001).unwrap());
        assert!(store
            .confirm("confirmed", &event, rule, "owner", 0, 5_000)
            .unwrap());
        assert_eq!(store.signals().unwrap().len(), 1);
        rule.enabled = false;
        store.save_rule(rule).unwrap();
        assert_eq!(store.stop_version().unwrap(), 1);
        assert!(store.signals().unwrap().is_empty());
        let watch = json!({"symbol":"BTCUSDT","time":5000,"status":"starting"});
        store.save_watch(&watch, "owner", 0).unwrap();
        assert_eq!(store.status(5_000).unwrap()["autoOrders"], json!([]));
        store.delete_spikes(&[event]).unwrap();
        assert_eq!(store.status(5_000).unwrap()["records"], json!([]));
    }
}
