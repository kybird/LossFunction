//! Container entrypoint — health, status page, controls, demo loop.
//!
//! Paper by default; live without the double confirmation refuses to boot
//! (crash by design that the container restart policy then surfaces). The
//! KIS-backed brokers land with the KIS client cards — until then this
//! entrypoint supports the in-memory paper backend (optionally with the
//! synthetic demo market).

use std::sync::Arc;

use lossfunction::broker::mock::MockBroker;
use lossfunction::config::Settings;
use lossfunction::risk::{RiskLimits, RiskManager};
use lossfunction::runtime::demo::DemoLoop;
use lossfunction::runtime::realtime::RealtimeLoop;
use lossfunction::runtime::server::{AppState, SharedState};
use lossfunction::runtime::sim::SimLoop;
use lossfunction::storage::Repository;

/// One-shot backtest baseline: walk-forward every registered strategy over
/// stored candles and print each summary (also persisted as suggestions).
async fn optimize_all_strategies(settings: &Settings, symbols_csv: Option<String>) {
    use lossfunction::strategy_registry;
    use lossfunction::types::Symbol;

    let repository = Repository::open(&settings.database_path, None)
        .await
        .expect("open sqlite database");
    let symbols: Vec<Symbol> = match symbols_csv {
        Some(csv) => csv
            .split(',')
            .map(|code| code.trim())
            .filter(|code| !code.is_empty())
            .map(|code| Symbol::parse(code).expect("valid symbol code"))
            .collect(),
        None => repository
            .watchlist()
            .await
            .ok()
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| settings.watchlist.clone()),
    };
    println!(
        "optimize: {} strategies x {} symbols (walk-forward 70/30, survivors 3)",
        strategy_registry::registry().len(),
        symbols.len()
    );
    for spec in strategy_registry::registry() {
        match lossfunction::runtime::optimize_runner::run_optimize(
            &repository,
            &repository,
            spec.key,
            &symbols,
            5,
        )
        .await
        {
            Ok(summary) => println!("[{}] {}", spec.key, summary),
            Err(error) => println!("[{}] FAILED — {}", spec.key, error),
        }
    }
}

/// Per-symbol × per-strategy validation-return matrix (DEFAULT params only).
async fn matrix_per_symbol(settings: &Settings, symbols_csv: Option<String>) {
    use lossfunction::backtest::{load_bars_from_candles, BacktestConfig};
    use lossfunction::backtest_optimize::walk_forward;
    use lossfunction::strategy_registry;
    use lossfunction::types::Symbol;

    let repository = Repository::open(&settings.database_path, None)
        .await
        .expect("open sqlite database");
    let symbols: Vec<Symbol> = match symbols_csv {
        Some(csv) => csv
            .split(',')
            .map(|code| code.trim())
            .filter(|code| !code.is_empty())
            .map(|code| Symbol::parse(code).expect("valid symbol code"))
            .collect(),
        None => repository
            .watchlist()
            .await
            .ok()
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| settings.watchlist.clone()),
    };
    let strategies: Vec<_> = strategy_registry::registry();
    println!(
        "matrix: {} symbols x {} strategies (walk-forward 70/30, DEFAULT params only)",
        symbols.len(),
        strategies.len()
    );
    print!("{:<8}", "symbol");
    for spec in &strategies {
        print!("{:>12}", spec.key);
    }
    println!();
    for symbol in &symbols {
        let one = [symbol.clone()];
        let bars = match load_bars_from_candles(&repository, &one, 120).await {
            Ok(bars) => bars,
            Err(error) => {
                println!("{:<8} SKIP — {error}", symbol.as_str());
                continue;
            }
        };
        print!("{:<8}", symbol.as_str());
        for spec in &strategies {
            let cell = match walk_forward(&bars, spec.key, &one, BacktestConfig::default(), 0.7, 1)
                .await
            {
                Ok(outcomes) => {
                    let default = outcomes
                        .iter()
                        .find(|outcome| outcome.is_default)
                        .expect("default outcome present");
                    format!("{:>9.2}%", default.validation.return_pct)
                }
                Err(_) => "         —".to_string(),
            };
            print!("{cell:>12}");
        }
        println!();
    }
}

async fn backfill_minute_bars(settings: &Settings, days: i64) {
    use lossfunction::kis::auth::{kis_base_url, token_store_path, KisAuth};
    use lossfunction::kis::chart::KisChartSource;
    use lossfunction::kis::rest::KisRestClient;

    if settings.kis_app_key.expose().is_empty() || settings.kis_app_secret.expose().is_empty() {
        eprintln!("backfill needs KIS_APP_KEY / KIS_APP_SECRET in the environment");
        std::process::exit(2);
    }
    let environment = match settings.kis_environment {
        lossfunction::config::KisEnvironment::Real => "real",
        lossfunction::config::KisEnvironment::Mock => "mock",
    };
    let base_url = kis_base_url(environment).to_string();
    let http = reqwest::Client::new();
    let auth = KisAuth::new(
        base_url.clone(),
        settings.kis_app_key.expose().to_string(),
        settings.kis_app_secret.expose().to_string(),
        http.clone(),
    )
    .with_token_store(token_store_path(&settings.database_path, environment));
    let rest = KisRestClient::new(
        auth,
        &settings.kis_account_number,
        environment,
        base_url,
        http,
        "backfill-minutes",
    )
    .expect("valid account number for the chart client");
    let source = KisChartSource::new(rest);
    let repository = Repository::open(&settings.database_path, None)
        .await
        .expect("open sqlite database");
    repository.migrate().await.expect("run migrations");
    repository
        .seed_watchlist(&settings.watchlist)
        .await
        .expect("seed watchlist");

    println!(
        "backfill-minutes: {} symbols x {}d -> {} (domain: {})",
        settings.watchlist.len(),
        days,
        settings.database_path,
        environment
    );
    let today_kst = chrono::Utc::now().date_naive() - chrono::Duration::hours(9);
    let mut failures = 0usize;
    for symbol in &settings.watchlist {
        for offset in 0..days {
            let date = today_kst - chrono::Duration::days(offset);
            match source.minute_bars(symbol, date).await {
                Ok(mut bars) => {
                    // Look-ahead guard: for today, drop any minute that has
                    // not fully closed yet (a forming bar is not a bar).
                    if date == today_kst {
                        let now = chrono::Utc::now();
                        bars.retain(|bar| bar.timestamp + chrono::Duration::minutes(1) <= now);
                    }
                    if bars.is_empty() {
                        println!("  {}: {} (non-trading day)", symbol.as_str(), date);
                        continue;
                    }
                    let written = repository.upsert_candles(&bars).await.unwrap_or(0);
                    println!(
                        "  {}: {} bars ({} written) for {}",
                        symbol.as_str(),
                        bars.len(),
                        written,
                        date
                    );
                }
                Err(error) => {
                    failures += 1;
                    eprintln!("  {}: {} FAILED: {}", symbol.as_str(), date, error);
                }
            }
        }
    }
    if failures > 0 {
        std::process::exit(1);
    }
}

async fn backfill_daily_bars(settings: &Settings, years: i64) {
    use lossfunction::kis::auth::{kis_base_url, token_store_path, KisAuth};
    use lossfunction::kis::chart::KisChartSource;
    use lossfunction::kis::rest::KisRestClient;
    use lossfunction::marketdata::backfill_daily;

    if settings.kis_app_key.expose().is_empty() || settings.kis_app_secret.expose().is_empty() {
        eprintln!("backfill needs KIS_APP_KEY / KIS_APP_SECRET in the environment");
        std::process::exit(2);
    }
    let environment = match settings.kis_environment {
        lossfunction::config::KisEnvironment::Real => "real",
        lossfunction::config::KisEnvironment::Mock => "mock",
    };
    let base_url = kis_base_url(environment).to_string();
    let http = reqwest::Client::new();
    let auth = KisAuth::new(
        base_url.clone(),
        settings.kis_app_key.expose().to_string(),
        settings.kis_app_secret.expose().to_string(),
        http.clone(),
    )
    .with_token_store(token_store_path(&settings.database_path, environment));
    let rest = KisRestClient::new(
        auth,
        &settings.kis_account_number,
        environment,
        base_url,
        http,
        "backfill",
    )
    .expect("valid account number for the chart client");
    let source = KisChartSource::new(rest);
    let repository = Repository::open(&settings.database_path, None)
        .await
        .expect("open sqlite database");
    repository.migrate().await.expect("run migrations");
    repository
        .seed_watchlist(&settings.watchlist)
        .await
        .expect("seed watchlist");
    repository.migrate().await.expect("run migrations");

    let to = chrono::Utc::now();
    let from = to - chrono::Duration::days(365 * years);
    println!(
        "backfill: {} symbols x {}y -> {} (domain: {})",
        settings.watchlist.len(),
        years,
        settings.database_path,
        environment
    );
    let mut outcomes = backfill_daily(&source, &repository, &settings.watchlist, from, to).await;

    // KIS serves short-term 500s under load (raw 2026-09-20 Case 9 — cleared
    // after a 90s pause). Retry server-side failures once; the token is
    // cached in-process, so no tokenP re-issue (once-a-day principle).
    let server_failed: Vec<lossfunction::types::Symbol> = outcomes
        .iter()
        .filter(|(_, outcome)| {
            matches!(
                outcome,
                Err(lossfunction::marketdata::MarketDataError::Source(message))
                    if message.contains("server error")
            )
        })
        .map(|(symbol, _)| symbol.clone())
        .collect();
    if !server_failed.is_empty() {
        println!(
            "  {} symbol(s) hit KIS server 500s — retrying once after 90s (token reused)",
            server_failed.len()
        );
        tokio::time::sleep(std::time::Duration::from_secs(90)).await;
        for (symbol, outcome) in
            backfill_daily(&source, &repository, &server_failed, from, to).await
        {
            if let Some(slot) = outcomes
                .iter_mut()
                .find(|(existing, _)| existing == &symbol)
            {
                slot.1 = outcome;
            }
        }
    }

    let mut failures = 0usize;
    for (symbol, outcome) in &outcomes {
        match outcome {
            Ok(count) => println!("  {symbol}: {count} bars stored"),
            Err(error) => {
                failures += 1;
                println!("  {symbol}: FAILED — {error}");
            }
        }
    }
    let total: u64 = outcomes
        .iter()
        .filter_map(|(_, o)| o.as_ref().ok().copied())
        .sum();
    println!(
        "done: {total} bars, {failures}/{} symbols failed",
        outcomes.len()
    );
    if failures > 0 {
        std::process::exit(1);
    }
}

#[tokio::main]
async fn main() {
    // Container HEALTHCHECK probe: exit 0 when the local endpoint answers.
    if std::env::args().any(|arg| arg == "--healthcheck") {
        let port: u16 = std::env::var("HEALTH_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(8080);
        let url = format!("http://127.0.0.1:{port}/healthz");
        match reqwest::get(url).await {
            Ok(response) if response.status().is_success() => std::process::exit(0),
            _ => std::process::exit(1),
        }
    }

    let settings = Settings::load().unwrap_or_else(|error| {
        eprintln!("settings refused to load: {error}");
        std::process::exit(2);
    });

    // Read-only daily-bar backfill from the KIS chart API into candles.
    // Quotation endpoints only — no order can leave through this path.
    // `--backfill-daily [years]` (default 5).
    if let Some(position) = std::env::args().position(|arg| arg == "--backfill-daily") {
        let years: i64 = std::env::args()
            .nth(position + 1)
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        backfill_daily_bars(&settings, years).await;
        return;
    }

    // Read-only minute-bar backfill (FHKST03010230) into candles timeframe
    // min1. KIS retains minute bars ~1 year; a day that returns nothing is
    // a non-trading day, not an error. `--backfill-minutes [days]` (default 1).
    if let Some(position) = std::env::args().position(|arg| arg == "--backfill-minutes") {
        let days: i64 = std::env::args()
            .nth(position + 1)
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        backfill_minute_bars(&settings, days).await;
        return;
    }

    // Headless walk-forward over every registered strategy — the backtest
    // half of the backtest → paper → live ladder. `--optimize-all [symbols]`
    // (comma-separated codes; default: the stored watchlist).
    if let Some(position) = std::env::args().position(|arg| arg == "--optimize-all") {
        let symbols_csv = std::env::args()
            .nth(position + 1)
            .filter(|value| !value.starts_with('-'));
        optimize_all_strategies(&settings, symbols_csv).await;
        return;
    }

    // Per-symbol strategy fit matrix: every registered strategy's DEFAULT
    // parameters, walk-forward validation return, one symbol at a time.
    // No per-symbol param selection — that would be a multiple-comparison
    // explosion (raw 2026-11-21 Case 3); patterns, not per-symbol winners.
    // `--matrix-per-symbol [symbols]` (default: stored watchlist).
    if let Some(position) = std::env::args().position(|arg| arg == "--matrix-per-symbol") {
        let symbols_csv = std::env::args()
            .nth(position + 1)
            .filter(|value| !value.starts_with('-'));
        matrix_per_symbol(&settings, symbols_csv).await;
        return;
    }
    let port: u16 = std::env::var("HEALTH_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8080);

    // Broker assembly: the settings selector is the single authority (it
    // enforces the paper->mock-domain and live->confirmed gates again here —
    // defense in depth). Sim/demo loops stay on the in-process mock.
    let (assembled_kis, assembled_kind) =
        lossfunction::runtime::assembly::assemble_broker(&settings).unwrap_or_else(|error| {
            eprintln!("broker assembly refused: {error:?}");
            std::process::exit(2);
        });
    // Trading state persists per realm (memory/mock/real) — decided by the
    // assembly, so a mode switch can never surface another mode's positions.
    let realm = assembled_kind.realm();
    let broker_label = match assembled_kind {
        lossfunction::runtime::assembly::AssembledBroker::Memory => "MockBroker".to_string(),
        lossfunction::runtime::assembly::AssembledBroker::Kis { environment } => format!(
            "KisBroker({})",
            match environment {
                lossfunction::config::KisEnvironment::Real => "real",
                lossfunction::config::KisEnvironment::Mock => "mock",
            }
        ),
    };
    let (broker, mock_handle): (
        Arc<dyn lossfunction::broker::Broker>,
        Option<Arc<MockBroker>>,
    ) = match assembled_kis {
        None => {
            let mock = Arc::new(MockBroker::new());
            (
                Arc::clone(&mock) as Arc<dyn lossfunction::broker::Broker>,
                Some(mock),
            )
        }
        Some(kis) => (kis, None),
    };
    // Venue fills are asynchronous — poll open orders at a venue-friendly
    // cadence; the in-process mock fills instantly.
    let fill_poll_interval = if mock_handle.is_some() {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(2)
    };

    let simulation = std::env::var("SIMULATION")
        .map(|value| value == "true")
        .unwrap_or(false);
    let mut risk_limits = RiskLimits::from(settings.risk);
    // Replay feeds historical timestamps; the production 30s staleness gate
    // would reject every simulated order as stale market data.
    if simulation {
        risk_limits.stale_quote_max_age = chrono::TimeDelta::weeks(520);
    }
    let risk = Arc::new(RiskManager::new(risk_limits));
    // Live restarts ARMED by default (2026-12-21: a redeploy silently
    // reset the in-memory switch and re-enabled real trading). The owner
    // releases to trade — paper keeps the fresh unarmed start.
    if settings.trading_mode == lossfunction::config::TradingMode::Live {
        risk.activate_kill_switch("live restart: armed by default — owner releases to trade");
        println!("live mode: kill switch ARMED at boot (owner releases to trade)");
    }
    let repository = Repository::open(&settings.database_path, Some(realm))
        .await
        .expect("open sqlite database");

    let backfill_creds = if settings.kis_app_key.expose().is_empty()
        || settings.kis_app_secret.expose().is_empty()
    {
        None
    } else {
        let environment = match settings.kis_environment {
            lossfunction::config::KisEnvironment::Real => "real",
            lossfunction::config::KisEnvironment::Mock => "mock",
        };
        Some(lossfunction::runtime::backfill::BackfillCredentials {
            environment: environment.to_string(),
            app_key: settings.kis_app_key.expose().to_string(),
            app_secret: settings.kis_app_secret.expose().to_string(),
            account: settings.kis_account_number.clone(),
            base_url_override: None,
            token_store_path: Some(lossfunction::kis::auth::token_store_path(
                &settings.database_path,
                environment,
            )),
        })
    };
    // Simulation replay: real stored candles through the live pipeline with
    // the mock broker only — paper trading on real data, no venue contact.
    let simulation = std::env::var("SIMULATION")
        .map(|value| value == "true")
        .unwrap_or(false);
    let sim_strategy = std::env::var("SIM_STRATEGY").unwrap_or_else(|_| "sma-cross".to_string());

    // Candle source for lab controls (backtest/optimize): the backfilled
    // real bars live in SIM_SOURCE during simulation sessions; otherwise
    // the main database is the source.
    let source_path =
        std::env::var("SIM_SOURCE").unwrap_or_else(|_| settings.database_path.clone());
    let source = Repository::open(&source_path, None)
        .await
        .expect("open simulation source database");
    source.migrate().await.expect("migrate simulation source");

    let mut tasks = Vec::new();
    let mut ws_liveness: Option<Arc<lossfunction::kis::ws::WsLiveness>> = None;
    let mut order_loop_handle: Option<Arc<tokio::sync::Mutex<RealtimeLoop>>> = None;
    let strategy_label = if simulation {
        let Some(mock) = mock_handle.clone() else {
            eprintln!("SIMULATION replay requires PAPER_BACKEND=memory (synthetic fills)");
            std::process::exit(2);
        };
        let sim = SimLoop::new(
            mock,
            Arc::clone(&risk),
            repository.clone(),
            source.clone(),
            settings.watchlist.clone(),
            &sim_strategy,
            std::time::Duration::from_millis(300),
        )
        .await;
        let label = sim.strategy_label();
        println!(
            "simulation replay enabled: {} bars x {} (strategy {}, mock fills only)",
            0,
            settings.watchlist.len(),
            sim_strategy
        );
        tasks.push(tokio::spawn(sim_run(sim)));
        label
    } else if settings.quotes_source == lossfunction::config::QuotesSource::Kis {
        // Realtime fake-fill simulation: KIS realtime quotes (read-only
        // market data) drive the mock broker — no order can leave.
        let environment = match settings.kis_environment {
            lossfunction::config::KisEnvironment::Real => "real",
            lossfunction::config::KisEnvironment::Mock => "mock",
        };
        let http = reqwest::Client::new();
        let rest_base = lossfunction::kis::auth::kis_base_url(environment).to_string();
        let ws_url = lossfunction::kis::auth::kis_ws_url(environment).to_string();
        let provider = {
            let http = http.clone();
            let rest_base = rest_base.clone();
            let app_key = settings.kis_app_key.expose().to_string();
            let app_secret = settings.kis_app_secret.expose().to_string();
            Arc::new(move || {
                let http = http.clone();
                let rest_base = rest_base.clone();
                let app_key = app_key.clone();
                let app_secret = app_secret.clone();
                Box::pin(async move {
                    lossfunction::kis::ws::fetch_approval_key(
                        &http,
                        &rest_base,
                        &app_key,
                        &app_secret,
                    )
                    .await
                })
                    as lossfunction::kis::ws::BoxFuture<'static, Result<String, String>>
            }) as lossfunction::kis::ws::ApprovalKeyProvider
        };
        let (quote_tx, quote_rx) = tokio::sync::mpsc::unbounded_channel();
        let on_quote = {
            let quote_tx = quote_tx.clone();
            // First tick per symbol — the "data is actually flowing" signal.
            let seen: std::sync::Mutex<std::collections::HashSet<String>> =
                std::sync::Mutex::new(std::collections::HashSet::new());
            Arc::new(move |quote: &lossfunction::types::Quote| {
                if seen
                    .lock()
                    .unwrap()
                    .insert(quote.symbol.as_str().to_string())
                {
                    println!(
                        "first live tick: {} @ {}",
                        quote.symbol.as_str(),
                        quote.last_price.round_dp(0)
                    );
                }
                // Receiver gone = loop task ended; drop the tick.
                let _ = quote_tx.send(quote.clone());
            }) as lossfunction::kis::ws::QuoteCallback
        };
        let stale_secs: u64 = std::env::var("REALTIME_WS_STALE_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(600);
        let tick_stall_secs: u64 = std::env::var("REALTIME_TICK_STALL_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(180);
        let client = Arc::new(
            lossfunction::kis::ws::KisMarketDataClient::new(
                provider,
                ws_url,
                Arc::new(lossfunction::kis::ws::TungsteniteFactory),
                on_quote,
            )
            .with_stale_after(std::time::Duration::from_secs(stale_secs))
            .with_tick_stall_after(std::time::Duration::from_secs(tick_stall_secs)),
        );
        ws_liveness = Some(client.liveness());
        for symbol in &settings.watchlist {
            client.subscribe(symbol).await;
        }
        let strategy_key =
            std::env::var("REALTIME_STRATEGY").unwrap_or_else(|_| "sma-cross".to_string());
        // Boot self-heal (2026-12-22 incident): data freshness is a boot
        // invariant, not a manual chore. When the stored daily bars are
        // older than the decision gate allows, backfill just the missing
        // window before seeding — batch drift can never silently mute (or
        // worse, arm) the strategy on old data. Failure is loud and the
        // stale-history gate keeps decisions off.
        {
            let stale_after = chrono::TimeDelta::seconds(settings.risk.stale_history_seconds as i64);
            let newest = repository
                .latest_candle_dates()
                .await
                .ok()
                .and_then(|dates| dates.iter().map(|(_, ts)| ts.clone()).max())
                .and_then(|ts| {
                    chrono::DateTime::parse_from_rfc3339(&ts)
                        .ok()
                        .map(|at| at.with_timezone(&chrono::Utc))
                });
            let needs_heal = match &newest {
                Some(at) => chrono::Utc::now() - *at > stale_after,
                None => !settings.watchlist.is_empty(),
            };
            if needs_heal {
                match (&backfill_creds, &newest) {
                    (Some(credentials), at) => {
                        let from = at
                            .map(|newest| newest - chrono::Duration::days(5))
                            .unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(365));
                        println!(
                            "boot self-heal: stored daily bars end at {:?} — backfilling the gap",
                            at
                        );
                        match lossfunction::runtime::backfill::run_backfill_between(
                            credentials,
                            &repository,
                            &settings.watchlist,
                            from,
                            chrono::Utc::now(),
                        )
                        .await
                        {
                            Ok(report) => println!("boot self-heal: {report}"),
                            Err(report) => eprintln!(
                                "boot self-heal FAILED ({report}) — stale-history gate stays ON"
                            ),
                        }
                    }
                    (None, _) => eprintln!(
                        "boot self-heal skipped: no backfill credentials — stale-history gate will mute strategy decisions"
                    ),
                }
            }
        }
        let mode_label = format!("{}-realtime", settings.trading_mode.to_string());
        let realtime = RealtimeLoop::new(
            Arc::clone(&broker),
            mock_handle.clone(),
            Arc::clone(&risk),
            repository.clone(),
            repository.clone(),
            settings.watchlist.clone(),
            &strategy_key,
            settings.history_window_bars,
            std::time::Duration::from_millis(500),
            fill_poll_interval,
            &mode_label,
        )
        .await;
        let label = realtime.strategy_label();
        let is_live = settings.trading_mode == lossfunction::config::TradingMode::Live;
        let mut realtime = realtime;
        if let Err(reason) = realtime.restore_persistent_state(is_live).await {
            eprintln!("live boot grounding failed: {reason}");
            std::process::exit(2);
        }
        // Shared with the HTTP layer so /control/order (hermes) submits
        // through the same risk-gated loop — ticks and manual orders
        // serialize on one mutex.
        let realtime = Arc::new(tokio::sync::Mutex::new(realtime));
        order_loop_handle = Some(Arc::clone(&realtime));
        tasks.push(tokio::spawn(async move {
            client.run().await;
        }));
        tasks.push(tokio::spawn(realtime_run(realtime, quote_rx)));
        println!(
            "realtime quotes enabled: KIS H0STCNT0 x {} symbols (strategy {}, mock fills only); watchdogs: silence={}s tick-stall={}s (regular session)",
            settings.watchlist.len(),
            strategy_key,
            stale_secs,
            tick_stall_secs
            );
        label
    } else if demo_enabled() || settings.quotes_source == lossfunction::config::QuotesSource::Demo {
        let Some(mock) = mock_handle.clone() else {
            eprintln!("DEMO_LOOP requires PAPER_BACKEND=memory (synthetic fills)");
            std::process::exit(2);
        };
        let demo = DemoLoop::new(
            mock,
            Arc::clone(&risk),
            repository.clone(),
            7,
            settings.watchlist.clone(),
        );
        let label = demo.strategy_label();
        tasks.push(tokio::spawn(demo_run(demo)));
        println!("demo loop enabled (synthetic paper market)");
        label
    } else {
        "—".to_string()
    };

    let state: SharedState = Arc::new(AppState {
        trading_mode: settings.trading_mode.to_string(),
        broker: broker_label.clone(),
        realm: realm.to_string(),
        database_path: settings.database_path.clone(),
        risk: Arc::clone(&risk),
        repository: repository.clone(),
        started: std::time::Instant::now(),
        backfill: std::sync::Arc::new(std::sync::Mutex::new(
            lossfunction::runtime::backfill::BackfillStatus::Idle,
        )),
        backfill_creds,
        watchlist: settings.watchlist.clone(),
        strategy_label,
        backtest: std::sync::Arc::new(std::sync::Mutex::new(
            lossfunction::runtime::backfill::BackfillStatus::Idle,
        )),
        screen: std::sync::Arc::new(std::sync::Mutex::new(
            lossfunction::runtime::backfill::BackfillStatus::Idle,
        )),
        optimize: std::sync::Arc::new(std::sync::Mutex::new(
            lossfunction::runtime::backfill::BackfillStatus::Idle,
        )),
        candle_source: if simulation {
            source
        } else {
            repository.clone()
        },
        ws: ws_liveness.clone(),
        order_loop: order_loop_handle,
    });

    // Judgment-event broadcasts: boot identity and armed state reach the
    // watch immediately (a restart is itself a signal worth judging).
    {
        let _ = state
            .repository
            .record_event(
                "signal.runtime_started",
                "runtime",
                &serde_json::json!({
                    "mode": settings.trading_mode.to_string(),
                    "broker": state.broker,
                    "realm": state.realm,
                    "halted_at_boot": state.risk.kill_switch_active(),
                }),
            )
            .await;
    }

    // Derived-signal evaluator: standing conditions (stalled orders, WS
    // drops, silent sessions) become signal.* events — clocks live in code,
    // judgment stays with the agent.
    {
        let repository = repository.clone();
        let ws = ws_liveness.clone();
        tokio::spawn(async move {
            let mut signaled = std::collections::HashSet::new();
            loop {
                let _ = lossfunction::runtime::signals::evaluate(
                    &repository,
                    ws.as_ref(),
                    &mut signaled,
                    chrono::Utc::now(),
                )
                .await;
                tokio::time::sleep(std::time::Duration::from_secs(
                    lossfunction::runtime::signals::EVALUATE_INTERVAL_SECS,
                ))
                .await;
            }
        });
    }

    let app = lossfunction::runtime::server::router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("bind health port");
    println!(
        "runtime starting: mode={} broker={} realm={} http=0.0.0.0:{port} (/, /healthz, controls)",
        settings.trading_mode, broker_label, realm
    );
    axum::serve(listener, app).await.expect("http server");
}

fn demo_enabled() -> bool {
    matches!(
        std::env::var("DEMO_LOOP")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

async fn sim_run(mut sim: SimLoop) {
    loop {
        if let Err(error) = sim.tick().await {
            eprintln!("sim replay tick failed: {error}");
        }
        if sim.replayed() >= sim.total_bars() {
            println!("sim replay finished ({} bars)", sim.total_bars());
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

async fn demo_run(mut demo: DemoLoop) {
    demo.run().await;
}

async fn realtime_run(
    realtime: Arc<tokio::sync::Mutex<RealtimeLoop>>,
    mut quotes: tokio::sync::mpsc::UnboundedReceiver<lossfunction::types::Quote>,
) {
    while let Some(quote) = quotes.recv().await {
        realtime.lock().await.on_quote(quote).await;
    }
    eprintln!("realtime loop: quote stream ended");
}
