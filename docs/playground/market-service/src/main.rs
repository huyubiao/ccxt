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
use std::sync::Arc;

use tokio::net::TcpListener;

pub(crate) use clock::now_ms;

const HTTP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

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
