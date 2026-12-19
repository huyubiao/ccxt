mod binance;
mod candles;
mod clock;
mod holders;
mod liquidation;
mod markets;
mod monitor;
mod notifications;
mod research;
mod routes;
mod spike_log;
mod spike_trade;
mod store;
mod strategy;
mod tokenomics;
mod trading;
mod volume;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::net::TcpListener;

pub(crate) use clock::now_ms;

const HTTP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

fn state_root(cwd: &Path) -> PathBuf {
    if cwd.ends_with("apps/trading/backend") || cwd.ends_with("apps/trading/frontend") {
        cwd.parent().unwrap().to_owned()
    } else if cwd.join("apps/trading/backend/Cargo.toml").is_file() {
        cwd.join("apps/trading")
    } else {
        cwd.to_owned()
    }
}

fn app_root() -> &'static Path {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| state_root(&std::env::current_dir().expect("无法确定交易服务工作目录")))
}

#[cfg(test)]
#[test]
fn trading_paths_reuse_existing_state_from_all_launch_directories() {
    let repo = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let app = repo.join("apps/trading");
    let backend = app.join("backend");
    std::fs::create_dir_all(&backend).unwrap();
    std::fs::write(backend.join("Cargo.toml"), "").unwrap();
    let relative = "data/monitor.sqlite";
    let position = serde_json::json!({"id":"open", "symbol":"BTCUSDT", "openedAt":1,
        "status":"open", "amount":0.125, "orders":[{"kind":"stop-loss","status":"placed"}]});
    let rule = strategy::Rule { enabled: true, up: 3.1, ..Default::default() };
    {
        let original = store::Store::open_at(&app, None).unwrap();
        original.save_rule(rule).unwrap();
        original.save_trade(&position).unwrap();
    }
    assert!(app.join(relative).is_file());
    for cwd in [&repo, &app, &backend, &app.join("frontend")] {
        let root = state_root(cwd);
        assert_eq!(root, app);
        let reopened = store::Store::open_at(&root, None).unwrap();
        assert_eq!(reopened.active_trades().unwrap(), vec![position.clone()]);
        assert_eq!(reopened.rule().unwrap(), rule);
        assert_eq!(reopened.trading_account_path(), Some(app.join("config/binance-account.json")));
        assert_eq!(reopened.minute_candle_path(), app.join("data/monitor.candles.sqlite"));
    }
    for path in [PathBuf::from("demo/other.sqlite"), app.join("demo/other.sqlite")] {
        let custom = store::Store::open_at(&app, Some(path)).unwrap();
        assert_eq!(custom.trading_account_path(), Some(app.join("demo/other.binance-account.json")));
        assert_eq!(custom.minute_candle_path(), app.join("demo/other.candles.sqlite"));
        assert!(custom.active_trades().unwrap().is_empty());
    }
    assert!(store::Store::open_at(&app, Some(":memory:".into())).unwrap().trading_account_path().is_none());
    std::fs::remove_dir_all(repo).unwrap();
}

#[tokio::main]
async fn main() -> store::Result<()> {
    let address = std::env::var("PLAYGROUND_MARKET_SERVICE_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3101".to_owned());
    let listener = TcpListener::bind(address).await?;
    let address = listener.local_addr()?;
    let local_settings = std::env::var("PLAYGROUND_LOCAL_SETTINGS").as_deref() == Ok("1");
    let token = if local_settings {
        if !address.ip().is_loopback() {
            return Err(
                "The market monitor requires a loopback bind in local settings mode".into(),
            );
        }
        let token = std::env::var("PLAYGROUND_MARKET_SERVICE_TOKEN").unwrap_or_default();
        if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("PLAYGROUND_MARKET_SERVICE_TOKEN must contain 64 hexadecimal characters in local settings mode".into());
        }
        Some(Arc::<str>::from(token))
    } else {
        None
    };
    let binance = Arc::new(binance::Binance::new());
    if local_settings {
        match spike_log::start() {
            Ok(path) => eprintln!("异动策略日志：{}", path.display()),
            Err(error) => eprintln!("无法打开异动策略日志：{error}"),
        }
        clock::calibrate(&binance).await;
    }
    let notifier = Arc::new(notifications::Notifier::new(local_settings)?);
    let store = local_settings
        .then(store::Store::open_default)
        .transpose()?
        .map(Arc::new);
    // Order execution needs the local database and the token-protected routes.
    let trader = store.as_ref().map(|store| {
        let settings = store.trading_account_path().map_or_else(trading::Settings::from_env, |path| {
            trading::Settings::load(&path)
        });
        match &settings.problem {
            Some(problem) => eprintln!("下单未开启：{problem}"),
            None => eprintln!("下单模式：{:?}，单笔上限 {} USDT", settings.mode, settings.max_notional),
        }
        Arc::new(trading::Trader::new(
            settings,
            Arc::clone(store),
            Arc::clone(&binance),
        ))
    });
    let (candle_warmup, readiness) = tokio::sync::watch::channel(candles::CandleWarmup::default());
    let app = routes::router(binance.clone(), store.clone(), notifier.clone(), trader.clone(), token, readiness)?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let candle_store = store.as_ref().and_then(|store| {
        let path = store.minute_candle_path();
        match candles::CandleStore::open(&path) {
            Ok(candles) => Some(Arc::new(candles)),
            Err(error) => {
                eprintln!("Unable to open Binance minute candle database at {}: {error}", path.display());
                None
            }
        }
    });
    let candle_worker = candle_store.as_ref().map(|store| tokio::spawn(
        candles::supervise(Arc::clone(&binance), Arc::clone(store), candle_warmup, stopped.clone()),
    ));
    let notifications = store.as_ref().map(|store| tokio::spawn(
        notifications::supervise(Arc::clone(store), notifier, stopped.clone()),
    ));
    let trading = trader.as_ref().map(|trader| tokio::spawn(trading::supervise(Arc::clone(trader), stopped.clone())));
    let worker = if let Some((store, trader)) = store.zip(trader) {
        let owner = uuid::Uuid::new_v4().to_string();
        store.claim_monitor_on_startup(&owner, now_ms())?;
        let evaluator = Arc::new(spike_trade::Evaluator {
            store: Arc::clone(&store), binance: Arc::new(binance::Binance::new()), trader,
            candles: candle_store, stop: stopped.clone(), slots: tokio::sync::Semaphore::new(2),
        });
        Some(tokio::spawn(monitor::supervise(
            store,
            Arc::clone(&binance),
            evaluator,
            owner,
            stopped,
        )))
    } else { None };
    writeln!(
        std::io::stdout(),
        "PLAYGROUND_MARKET_SERVICE_ADDRESS={address}"
    )?;
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    let _ = stop.send(true);
    if let Some(worker) = worker {
        worker.await?;
    }
    if let Some(trading) = trading {
        trading.await?;
    }
    if let Some(notifications) = notifications {
        notifications.await?;
    }
    if let Some(worker) = candle_worker {
        worker.await?;
    }
    spike_log::flush().await;
    served?;
    Ok(())
}
