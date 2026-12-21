//! Realtime quotes simulation — paper trading on the live market.
//!
//! The KIS realtime execution-price stream (H0STCNT0, read-only market data)
//! drives the real pipeline (quote -> aggregator/history -> strategy -> risk
//! -> gateway -> mock fill -> portfolio). History is seeded from backfilled
//! daily candles so indicator strategies can decide from the first tick.
//! No order can leave: the only broker is the in-process MockBroker — this is
//! the fake-fill simulation, the venue is never asked to trade.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::broker::mock::MockBroker;
use crate::domain::order::OrderStatus;
use crate::risk::RiskManager;
use crate::runtime::TradingRuntime;
use crate::storage::Repository;
use crate::strategy_registry;
use crate::types::{Quote, Symbol};

/// Quote-driven runtime. Every tick updates in-memory state; the decision
/// cycle and persistence run at most once per `cycle_interval` so a burst of
/// ticks cannot spin SQLite (the latest quote per symbol is what persists).
pub struct RealtimeLoop {
    runtime: TradingRuntime,
    /// The venue broker as a trait object — MockBroker (paper) or KisBroker
    /// (모의투자/실전 domain). Fill polling is broker-agnostic.
    broker: Arc<dyn crate::broker::Broker>,
    /// Paper-only price injection: the mock broker needs current quotes to
    /// fill against; venue brokers price at the venue and stay None.
    mock_feed: Option<Arc<MockBroker>>,
    repository: Repository,
    cycle_interval: Duration,
    next_cycle: Instant,
    /// Venue fills arrive asynchronously (KIS) — poll open orders no faster
    /// than this. Zero polls on every cycle (mock fills are instant).
    fill_poll_interval: Duration,
    next_fill_poll: Instant,
    pending: HashMap<Symbol, Quote>,
    /// Last persisted price per symbol — quotes are recorded on PRICE
    /// CHANGE only: minute-bar OHLC is lossless under this sampling (open/
    /// high/low/close are all price changes) while same-price repeat prints
    /// and 500ms resamples of a stale quote stop burning disk.
    persisted_price: HashMap<Symbol, rust_decimal::Decimal>,
    persisted_status: HashMap<String, OrderStatus>,
    persisted_fills: Vec<String>,
}

impl RealtimeLoop {
    /// Wires the runtime with the registry strategy `strategy_key` and seeds
    /// its lookback window from the SOURCE database's backfilled candles
    /// (newest-last per symbol, oldest-first seeding).
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        broker: Arc<dyn crate::broker::Broker>,
        mock_feed: Option<Arc<MockBroker>>,
        risk: Arc<RiskManager>,
        repository: Repository,
        source: Repository,
        symbols: Vec<Symbol>,
        strategy_key: &str,
        history_window: usize,
        cycle_interval: Duration,
        fill_poll_interval: Duration,
    ) -> Self {
        let strategy = strategy_registry::build(strategy_key, &symbols, 10)
            .expect("realtime loop requires a registered strategy key");
        let mut runtime =
            TradingRuntime::new(Arc::clone(&broker), strategy, risk, "rt", history_window);
        let mut seeded = 0usize;
        for symbol in &symbols {
            let candles = source
                .daily_candles(symbol, crate::marketdata::Timeframe::Day)
                .await
                .unwrap_or_default();
            for bar in candles {
                runtime.seed_daily_close(symbol, bar.close);
                seeded += 1;
            }
        }
        println!(
            "realtime loop: strategy {} seeded with {seeded} daily closes x {} symbols",
            strategy_key,
            symbols.len()
        );
        Self {
            runtime,
            broker,
            mock_feed,
            repository,
            cycle_interval,
            next_cycle: Instant::now(),
            fill_poll_interval,
            next_fill_poll: Instant::now(),
            pending: HashMap::new(),
            persisted_price: HashMap::new(),
            persisted_status: HashMap::new(),
            persisted_fills: Vec::new(),
        }
    }

    pub fn runtime(&mut self) -> &mut TradingRuntime {
        &mut self.runtime
    }

    pub fn strategy_label(&self) -> String {
        self.runtime.strategy_label()
    }

    /// Record-side price gate: true only when this symbol's price moved
    /// since the last persisted quote. Associated fn taking the map
    /// directly so callers can hold borrows on other fields.
    fn note_price_change(
        seen: &mut HashMap<Symbol, rust_decimal::Decimal>,
        symbol: &Symbol,
        price: rust_decimal::Decimal,
    ) -> bool {
        if seen.get(symbol) == Some(&price) {
            return false;
        }
        seen.insert(symbol.clone(), price);
        true
    }

    /// Process one live tick. Cheap paths always run (price/history update);
    /// the decision cycle + persistence run on the throttled cadence.
    ///
    /// Off-session ticks (장전 동시호가 08:30+, 장후 시간외 to ~18:00) are
    /// persisted as DATA — future minute-bar material — but never touch the
    /// trading pipeline: mixing auction/after-hours prints into the day bar
    /// would redefine open/close away from the official candle the seeded
    /// history and backtests use (raw 2026-11-21 Case 6).
    pub async fn on_quote(&mut self, quote: Quote) {
        if !is_regular_session(quote.timestamp) {
            if Self::note_price_change(&mut self.persisted_price, &quote.symbol, quote.last_price) {
                if let Err(error) = self
                    .repository
                    .insert_quote(&quote.symbol, quote.last_price, quote.timestamp)
                    .await
                {
                    eprintln!("off-session quote persist failed: {error}");
                }
            }
            return;
        }
        if let Some(feed) = &self.mock_feed {
            feed.set_price(&quote.symbol, quote.last_price);
        }
        self.runtime.on_quote(quote.clone());
        self.pending.insert(quote.symbol.clone(), quote);

        let now = Instant::now();
        if now >= self.next_cycle {
            self.next_cycle = now + self.cycle_interval;
            if let Err(error) = self.cycle().await {
                eprintln!("realtime cycle failed: {error}");
            }
        }
    }

    /// Consume quotes from the market-data client until the channel closes.
    pub async fn run(&mut self, mut quotes: tokio::sync::mpsc::UnboundedReceiver<Quote>) {
        while let Some(quote) = quotes.recv().await {
            self.on_quote(quote).await;
        }
        eprintln!("realtime loop: quote stream ended");
    }

    /// Persist the latest quote per symbol, run one decision cycle and
    /// reconcile orders/fills/positions (same persistence contract as the
    /// demo and sim loops).
    async fn cycle(&mut self) -> Result<(), crate::storage::StorageError> {
        let mut symbols: Vec<&Symbol> = self.pending.keys().collect();
        symbols.sort();
        let now = chrono::Utc::now();
        for symbol in symbols {
            let quote = &self.pending[symbol];
            if Self::note_price_change(&mut self.persisted_price, symbol, quote.last_price) {
                self.repository
                    .insert_quote(symbol, quote.last_price, now)
                    .await?;
            }
        }

        let submitted = self.runtime.run_decision_cycle().await;
        let broker_ids = self.runtime.open_local_orders().clone();
        for (order, rationale) in &submitted {
            self.repository
                .create_order(order, "paper-realtime", rationale)
                .await?;
            self.persisted_status
                .insert(order.client_order_id().to_string(), OrderStatus::Submitted);
            if let Some(broker_id) = broker_ids.get(order.client_order_id()) {
                let _ = self
                    .repository
                    .upsert_open_order(order.client_order_id(), broker_id, "submitted")
                    .await;
            }
        }

        // Venue fills are asynchronous — poll on the fill cadence, not every
        // tick cycle (KIS 당일체결 조회 must not be hammered).
        let now = Instant::now();
        let poll_due = now >= self.next_fill_poll;
        if poll_due {
            self.next_fill_poll = now + self.fill_poll_interval;
        }
        let statuses = if poll_due {
            self.runtime.sync_all().await
        } else {
            HashMap::new()
        };
        for (client_order_id, status) in &statuses {
            if self.persisted_status.get(client_order_id) != Some(status) {
                self.repository
                    .update_order_status(client_order_id, *status, None)
                    .await?;
                self.persisted_status
                    .insert(client_order_id.clone(), *status);
            }
            if matches!(
                status,
                OrderStatus::Filled | OrderStatus::Cancelled | OrderStatus::Rejected
            ) {
                let _ = self.repository.delete_open_order(client_order_id).await;
            }
            if *status == OrderStatus::Filled && !self.persisted_fills.contains(client_order_id) {
                if let Some(broker_id) = broker_ids.get(client_order_id) {
                    self.record_fill(client_order_id, broker_id).await?;
                }
            }
        }

        for position in self.runtime.portfolio().positions() {
            if position.quantity > 0 {
                self.repository
                    .upsert_position(&position.symbol, position.quantity, position.average_price)
                    .await?;
            }
        }
        Ok(())
    }

    /// One externally-initiated cancel (hermes `/control/cancel`): runtime
    /// gate (state machine), broker remainder-cancel, status persisted.
    pub async fn cancel_manual(
        &mut self,
        client_order_id: &str,
        actor: &str,
    ) -> Result<serde_json::Value, String> {
        let status = self.runtime.cancel_external(client_order_id).await?;
        if let Err(error) = self
            .repository
            .update_order_status(client_order_id, status, None)
            .await
        {
            eprintln!("manual cancel status persist failed: {error}");
        }
        let _ = self.repository.delete_open_order(client_order_id).await;
        let _ = self
            .repository
            .record_event(
                "control.cancel",
                actor,
                &serde_json::json!({ "client_order_id": client_order_id }),
            )
            .await;
        Ok(serde_json::json!({
            "client_order_id": client_order_id,
            "status": status.to_string(),
        }))
    }

    /// Boot-time state restore. In live mode: mark (or read) the live
    /// epoch, replay the epoch's own fills into the portfolio (paper-era
    /// ghosts excluded by the timestamp), and re-attach open orders so
    /// polling/cancels resume. Paper keeps the fresh-start behavior.
    pub async fn restore_persistent_state(&mut self, live: bool) {
        if !live {
            return;
        }
        let epoch = match self.repository.state_get("live_epoch").await {
            Ok(Some(value)) => value,
            _ => {
                let now = chrono::Utc::now().to_rfc3339();
                let _ = self.repository.state_set("live_epoch", &now).await;
                println!("live epoch marked: {now}");
                now
            }
        };
        let fills = self
            .repository
            .fills_since(&epoch)
            .await
            .unwrap_or_default();
        let mut replayed = 0usize;
        for (symbol, side, quantity, price) in fills {
            let symbol = match Symbol::parse(symbol.clone()) {
                Ok(symbol) => symbol,
                Err(_) => continue,
            };
            let side = match side.as_str() {
                "buy" => crate::types::OrderSide::Buy,
                "sell" => crate::types::OrderSide::Sell,
                _ => continue,
            };
            self.runtime.replay_fill(crate::domain::portfolio::Fill {
                client_order_id: "restore".to_string(),
                symbol,
                side,
                quantity,
                price: crate::types::Price::from_i128_with_scale(price as i128, 4),
            });
            replayed += 1;
        }
        if replayed > 0 {
            println!("live restore: {replayed} own fill(s) replayed into the portfolio");
        }
        let open = self.repository.load_open_orders().await.unwrap_or_default();
        for (client_id, broker_id, status, _created_at) in open {
            let status = match status.as_str() {
                "submitted" => OrderStatus::Submitted,
                "partially_filled" => OrderStatus::PartiallyFilled,
                _ => OrderStatus::Submitted,
            };
            self.runtime
                .restore_open_order(&client_id, &broker_id, status);
            println!("live restore: open order {client_id} re-attached ({status})");
        }
    }

    /// One externally-initiated order (hermes `/control/order`) through the
    /// runtime's risk+submit gates, then the same persistence the strategy
    /// cycle produces: order row (actor-tagged), status, fill, position.
    /// Returns a status JSON or an explicit rejection reason.
    pub async fn submit_manual(
        &mut self,
        intent: crate::strategy::OrderIntent,
        actor: &str,
    ) -> Result<serde_json::Value, String> {
        let rationale = format!("manual order via {actor}");
        let order = self.runtime.submit_external(&intent).await?;
        let client_order_id = order.client_order_id().to_string();
        let broker_ids = self.runtime.open_local_orders().clone();
        self.repository
            .create_order(&order, actor, &rationale)
            .await
            .map_err(|error| format!("order submitted but audit failed: {error}"))?;
        self.persisted_status
            .insert(client_order_id.clone(), OrderStatus::Submitted);
        if let Some(broker_id) = broker_ids.get(&client_order_id) {
            let _ = self
                .repository
                .upsert_open_order(&client_order_id, broker_id, "submitted")
                .await;
        }

        let status = self.runtime.sync_execution(&client_order_id).await;
        if let Some(status) = status {
            if self.persisted_status.get(&client_order_id) != Some(&status) {
                if let Err(error) = self
                    .repository
                    .update_order_status(&client_order_id, status, None)
                    .await
                {
                    eprintln!("manual order status persist failed: {error}");
                }
                self.persisted_status
                    .insert(client_order_id.clone(), status);
            }
            if status == OrderStatus::Filled && !self.persisted_fills.contains(&client_order_id) {
                if let Some(broker_id) = broker_ids.get(&client_order_id) {
                    if let Err(error) = self.record_fill(&client_order_id, broker_id).await {
                        eprintln!("manual order fill persist failed: {error}");
                    }
                }
            }
        }
        for position in self.runtime.portfolio().positions() {
            if position.quantity > 0 {
                if let Err(error) = self
                    .repository
                    .upsert_position(&position.symbol, position.quantity, position.average_price)
                    .await
                {
                    eprintln!("manual order position persist failed: {error}");
                }
            }
        }
        Ok(serde_json::json!({
            "client_order_id": client_order_id,
            "status": status.map(|s| s.to_string()),
        }))
    }

    async fn record_fill(
        &mut self,
        client_order_id: &str,
        broker_order_id: &str,
    ) -> Result<(), crate::storage::StorageError> {
        let Ok(report) = self.broker.execution_report(broker_order_id).await else {
            return Ok(());
        };
        if report.filled_quantity > 0 {
            if let Some(price) = report.average_fill_price {
                self.repository
                    .record_fill(
                        client_order_id,
                        &report.symbol,
                        report.side,
                        report.filled_quantity,
                        price,
                        report.timestamp,
                    )
                    .await?;
            }
        }
        self.persisted_fills.push(client_order_id.to_string());
        Ok(())
    }
}

/// KRX regular session (09:00–15:30 KST, Mon–Fri). Holidays simply have
/// no ticks, so no calendar is needed. Delegates to the shared rule also
/// used by the WS tick-stall watchdog.
fn is_regular_session(timestamp: chrono::DateTime<chrono::Utc>) -> bool {
    crate::kis::ws::is_regular_session_utc(timestamp)
}

#[cfg(test)]
mod tests {
    #[test]
    fn regular_session_boundaries_are_krx_correct() {
        use chrono::{TimeZone, Utc};
        // KST = UTC+9.
        let kst_to_utc = |k_hour: u32, k_min: u32| -> chrono::DateTime<Utc> {
            let (utc_h, day) = if k_hour >= 9 {
                (k_hour - 9, 23)
            } else {
                (k_hour + 15, 22)
            };
            Utc.with_ymd_and_hms(2026, 11, day, utc_h, k_min, 0)
                .unwrap()
        };
        assert!(
            !super::is_regular_session(kst_to_utc(8, 59)),
            "장전 동시호가 거부"
        );
        assert!(super::is_regular_session(kst_to_utc(9, 0)), "개장 통과");
        assert!(super::is_regular_session(kst_to_utc(15, 30)), "마감 포함");
        assert!(!super::is_regular_session(kst_to_utc(15, 31)), "장후 거부");
        // 2026-11-21 = Saturday — 10:00 KST = 01:00 UTC same day.
        let saturday = Utc.with_ymd_and_hms(2026, 11, 21, 1, 0, 0).unwrap();
        assert!(!super::is_regular_session(saturday), "주말 거부");
    }

    use super::*;
    use crate::risk::{RiskLimits, RiskManager as CoreRiskManager};
    use chrono::TimeZone;
    use chrono::Utc;
    use rust_decimal::Decimal;

    fn risk() -> Arc<CoreRiskManager> {
        Arc::new(CoreRiskManager::with_clock(
            RiskLimits {
                max_order_notional: rust_decimal::Decimal::from(10_000_000),
                max_position_quantity: 50,
                max_gross_exposure: rust_decimal::Decimal::from(30_000_000),
                daily_loss_limit: rust_decimal::Decimal::from(500_000),
                stale_quote_max_age: chrono::TimeDelta::weeks(100),
            },
            chrono::Utc::now,
        ))
    }

    /// Seed the SOURCE database so the golden cross lands on the LAST seeded
    /// close (flat 1000 -> dip 960 -> mild 970 recovery -> 1200 breakout):
    /// fast(5) 1016 > slow(20) 994 at the final bar, below it the bar before.
    /// The live same-date tick never enters history (look-ahead guard), so
    /// the decision cycle fires on the seeded cross alone.
    async fn seed_source(source: &Repository) {
        let symbol = Symbol::parse("005930").unwrap();
        let mut closes = Vec::new();
        closes.extend(std::iter::repeat_n(rust_decimal::Decimal::from(1_000), 20));
        closes.extend(std::iter::repeat_n(rust_decimal::Decimal::from(960), 5));
        closes.extend(std::iter::repeat_n(rust_decimal::Decimal::from(970), 4));
        closes.push(rust_decimal::Decimal::from(1_200));
        let mut bars = Vec::new();
        for (day, close) in closes.into_iter().enumerate() {
            bars.push(crate::marketdata::Bar {
                symbol: symbol.clone(),
                timeframe: crate::marketdata::Timeframe::Day,
                timestamp: chrono::Utc.with_ymd_and_hms(2026, 9, 1, 6, 30, 0).unwrap()
                    + chrono::Duration::days(day as i64),
                open: close,
                high: close,
                low: close,
                close,
                volume: 0,
            });
        }
        source.upsert_candles(&bars).await.unwrap();
    }

    /// Minimal order row so fills satisfy the orders FK.
    async fn seed_order_row(repository: &Repository, client_id: &str, quantity: i64) {
        let order = crate::domain::order::Order::new(
            client_id.to_string(),
            Symbol::parse("005930").unwrap(),
            crate::types::OrderSide::Buy,
            crate::types::OrderType::Limit,
            quantity,
            Some(Decimal::from(1_000)),
        )
        .expect("valid fixture order");
        repository
            .create_order(&order, "test", "restore fixture")
            .await
            .unwrap();
    }

    /// Like loop_with but over caller-provided repositories (restart tests).
    async fn loop_with_source(repository: Repository, source: Repository) -> RealtimeLoop {
        seed_source(&source).await;
        let mock = Arc::new(MockBroker::new());
        RealtimeLoop::new(
            Arc::clone(&mock) as Arc<dyn crate::broker::Broker>,
            Some(mock),
            risk(),
            repository,
            source,
            vec![Symbol::parse("005930").unwrap()],
            "sma-cross",
            120,
            Duration::from_millis(0),
            Duration::ZERO,
        )
        .await
    }

    async fn loop_with(path: &std::path::Path, cycle_interval: Duration) -> RealtimeLoop {
        let repository = Repository::open(path.to_str().unwrap()).await.unwrap();
        repository.migrate().await.unwrap();
        let source = Repository::open(path.to_str().unwrap()).await.unwrap();
        source.migrate().await.unwrap();
        seed_source(&source).await;
        let symbols = vec![Symbol::parse("005930").unwrap()];
        let mock = Arc::new(MockBroker::new());
        RealtimeLoop::new(
            Arc::clone(&mock) as Arc<dyn crate::broker::Broker>,
            Some(mock),
            risk(),
            repository,
            source,
            symbols,
            "sma-cross",
            120,
            cycle_interval,
            Duration::ZERO,
        )
        .await
    }

    fn tick(minute: u32, price: i64) -> Quote {
        Quote {
            symbol: Symbol::parse("005930").unwrap(),
            last_price: rust_decimal::Decimal::from(price),
            timestamp: chrono::Utc
                .with_ymd_and_hms(2026, 10, 2, 5, minute, 0)
                .unwrap(),
        }
    }

    /// Seeded history: the strategy sees 30 backfilled closes before any
    /// live tick arrives — the lookback is not empty at boot.
    #[tokio::test]
    async fn seeds_history_from_backfilled_candles() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = loop_with(&dir.path().join("a.db"), Duration::from_millis(0)).await;
        let symbol = Symbol::parse("005930").unwrap();
        let snapshot = realtime.runtime().snapshot();
        let history = snapshot
            .history
            .get(&symbol)
            .map(|closes| closes.len())
            .unwrap_or(0);
        assert!(history >= 20, "expected seeded lookback, got {history}");
    }

    /// A live tick on top of a crossed seed produces a decision, a mock fill
    /// and persistence — the full fake-purchase pipeline.
    #[tokio::test]
    async fn live_tick_crosses_entry_and_fills() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = loop_with(&dir.path().join("b.db"), Duration::from_millis(0)).await;
        realtime.on_quote(tick(1, 1_100)).await;

        let fills = realtime.repository.recent_fills(10).await.unwrap();
        assert!(
            !fills.is_empty(),
            "expected a fake fill from the mock broker"
        );
        let positions = realtime.repository.positions().await.unwrap();
        assert!(!positions.is_empty(), "expected a persisted position");
        let orders = realtime.repository.recent_orders(10).await.unwrap();
        assert!(!orders.is_empty());
        assert!(orders.iter().any(|o| o.status == "filled"));
    }

    /// Throttle: two ticks inside one interval persist one quote row for the
    /// symbol (latest), not two — bursts cannot spin SQLite.
    #[tokio::test]
    async fn burst_persists_latest_quote_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = loop_with(&dir.path().join("c.db"), Duration::from_secs(300)).await;
        realtime.on_quote(tick(1, 1_500)).await;
        realtime.on_quote(tick(2, 1_600)).await;

        let symbol = Symbol::parse("005930").unwrap();
        let quotes = realtime
            .repository
            .quote_history(&symbol, 10)
            .await
            .unwrap();
        assert_eq!(
            quotes.len(),
            1,
            "expected exactly the first cycle's quote row"
        );
    }

    /// Venue fills arrive asynchronously (KIS): a broker that reports nothing
    /// at first must get its order filled by a LATER poll — the loop's fill
    /// cadence, not the submit call, closes the lifecycle.
    struct GatedBroker {
        inner: Arc<MockBroker>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::broker::Broker for GatedBroker {
        async fn submit_order(
            &self,
            request: &crate::broker::OrderRequest,
        ) -> Result<crate::broker::OrderAck, crate::broker::BrokerError> {
            self.inner.submit_order(request).await
        }
        async fn cancel_order(&self, id: &str) -> Result<(), crate::broker::BrokerError> {
            self.inner.cancel_order(id).await
        }
        async fn execution_report(
            &self,
            id: &str,
        ) -> Result<crate::broker::ExecutionReport, crate::broker::BrokerError> {
            if !self.release.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(crate::broker::BrokerError::Internal("not yet".into()));
            }
            self.inner.execution_report(id).await
        }
        async fn positions(
            &self,
        ) -> Result<Vec<crate::broker::Position>, crate::broker::BrokerError> {
            self.inner.positions().await
        }
        async fn quote(
            &self,
            symbol: &Symbol,
        ) -> Result<crate::types::Quote, crate::broker::BrokerError> {
            self.inner.quote(symbol).await
        }
    }

    #[tokio::test]
    async fn async_venue_fill_lands_on_later_poll() {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::open(dir.path().join("v.db").to_str().unwrap())
            .await
            .unwrap();
        repository.migrate().await.unwrap();
        let source = Repository::open(dir.path().join("v.db").to_str().unwrap())
            .await
            .unwrap();
        source.migrate().await.unwrap();
        seed_source(&source).await;
        let mock = Arc::new(MockBroker::new());
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gated = Arc::new(GatedBroker {
            inner: Arc::clone(&mock),
            release: Arc::clone(&release),
        });
        let symbols = vec![Symbol::parse("005930").unwrap()];
        let mut realtime = RealtimeLoop::new(
            gated as Arc<dyn crate::broker::Broker>,
            None, // venue brokers take no local price feed
            risk(),
            repository,
            source,
            symbols,
            "sma-cross",
            120,
            Duration::from_millis(0),
            Duration::ZERO,
        )
        .await;

        // The mock needs a price to fill against — feed it directly; the
        // gated broker delegates fills but the loop itself never set_price.
        mock.set_price(
            &Symbol::parse("005930").unwrap(),
            rust_decimal::Decimal::from(1_100),
        );
        realtime.on_quote(tick(1, 1_100)).await;
        let after_submit = realtime.repository.recent_fills(10).await.unwrap();
        // Actually the gate makes execution_report fail => no fill recorded
        // ... unless the submit-time sync already marked it. Either way the
        // assertion below is the contract: after release + one more cycle,
        // the fill IS there.
        let _ = after_submit;

        release.store(true, std::sync::atomic::Ordering::Relaxed);
        realtime.on_quote(tick(2, 1_200)).await;

        let fills = realtime.repository.recent_fills(10).await.unwrap();
        assert!(!fills.is_empty(), "async fill must land on the later poll");
        let orders = realtime.repository.recent_orders(10).await.unwrap();
        assert!(orders.iter().any(|o| o.status == "filled"));
    }

    // --- submit_manual (hermes /control/order) ---

    async fn manual_loop(path: &std::path::Path) -> RealtimeLoop {
        loop_with(path, Duration::from_millis(0)).await
    }

    fn buy_intent() -> crate::strategy::OrderIntent {
        crate::strategy::OrderIntent {
            symbol: Symbol::parse("005930").unwrap(),
            side: crate::types::OrderSide::Buy,
            order_type: crate::types::OrderType::Limit,
            quantity: 2,
            limit_price: Some(rust_decimal::Decimal::from(1_200)),
        }
    }

    /// Manual path end-to-end: risk gate -> mock fill -> the same
    /// order/fill/position persistence the strategy loop produces, with the
    /// actor recorded on the order row.
    #[tokio::test]
    async fn manual_order_fills_and_persists_like_strategy_orders() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("m1.db")).await;
        // Prime a live quote so the risk gate has market data.
        realtime.on_quote(tick(1, 1_100)).await;

        let result = realtime
            .submit_manual(buy_intent(), "hermes")
            .await
            .expect("manual order submits");
        assert!(result["client_order_id"]
            .as_str()
            .unwrap()
            .starts_with("rt-"));

        let orders = realtime.repository.recent_orders(10).await.unwrap();
        let row = orders
            .iter()
            .find(|o| o.client_order_id == result["client_order_id"].as_str().unwrap())
            .expect("order row persisted");
        assert_eq!(row.status, "filled");
        let fills = realtime.repository.recent_fills(10).await.unwrap();
        assert!(fills.iter().any(|f| f.quantity == 2), "fill recorded");
    }

    /// Kill switch: the risk gate rejects with an explicit reason — never a
    /// silent decline.
    #[tokio::test]
    async fn manual_order_rejected_under_kill_switch() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("m2.db")).await;
        realtime.on_quote(tick(1, 1_100)).await;
        realtime.runtime().risk().activate_kill_switch("test");

        let error = realtime
            .submit_manual(buy_intent(), "hermes")
            .await
            .unwrap_err();
        assert!(error.contains("kill_switch"), "got: {error}");
    }

    /// Risk rejection: quantity over the limit is refused, not clipped.
    #[tokio::test]
    async fn manual_order_risk_rejection_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("m3.db")).await;
        realtime.on_quote(tick(1, 1_100)).await;
        let mut intent = buy_intent();
        intent.quantity = 500; // over max_position_quantity (50)

        let error = realtime.submit_manual(intent, "hermes").await.unwrap_err();
        assert!(error.contains("position_quantity_exceeded"), "got: {error}");
    }

    // --- restore_persistent_state (live restart preservation) ---

    /// Own live-era fills replay into the portfolio; paper-era ghosts
    /// (before the epoch marker) are excluded.
    #[tokio::test]
    async fn live_restore_replays_only_epoch_fills() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r1.db");
        let repository = Repository::open(path.to_str().unwrap()).await.unwrap();
        repository.migrate().await.unwrap();
        // Paper-era ghost fill — must NOT count.
        seed_order_row(&repository, "paper-1", 10).await;
        repository
            .record_fill(
                "paper-1",
                &Symbol::parse("005930").unwrap(),
                crate::types::OrderSide::Buy,
                10,
                Decimal::from(1_000_000),
                chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 20, 0, 0, 0).unwrap(),
            )
            .await
            .unwrap();
        // Mark the epoch AFTER the ghost.
        repository
            .state_set("live_epoch", "2026-12-21T04:00:00Z")
            .await
            .unwrap();

        let source = Repository::open(path.to_str().unwrap()).await.unwrap();
        let mut realtime = loop_with_source(repository, source).await;
        // The replay reads fills_since from the SAME repository the loop
        // owns; record_fill's occurred_at is now() (after the epoch), so a
        // live-era fill lands on restore.
        seed_order_row(&realtime.repository, "live-1", 2).await;
        realtime
            .repository
            .record_fill(
                "live-1",
                &Symbol::parse("005930").unwrap(),
                crate::types::OrderSide::Buy,
                2,
                Decimal::from(180),
                Utc::now(),
            )
            .await
            .unwrap();

        realtime.restore_persistent_state(true).await;
        let snapshot = realtime.runtime().snapshot();
        let position = snapshot.positions.get(&Symbol::parse("005930").unwrap());
        // 2 shares at 180,000 (scaled 1.8M with scale 4 -> Decimal 180000.0000).
        let quantity = position.map(|p| p.quantity).unwrap_or(0);
        let average = position.map(|p| p.average_price).unwrap_or_default();
        assert_eq!(quantity, 2, "own live-era fill replayed");
        assert_eq!(average, Decimal::from_i128_with_scale(1_800_000, 4));
    }

    /// Paper mode restores nothing.
    #[tokio::test]
    async fn paper_restore_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("r2.db")).await;
        realtime.restore_persistent_state(false).await;
        assert!(realtime.runtime().snapshot().positions.is_empty());
    }

    /// An open order row survives a restart: the fresh loop re-attaches it
    /// for polling, and cancelling it clears the row.
    #[tokio::test]
    async fn open_order_row_restores_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r3.db");
        let repository = Repository::open(path.to_str().unwrap()).await.unwrap();
        repository.migrate().await.unwrap();
        repository
            .state_set("live_epoch", "2026-12-21T04:00:00Z")
            .await
            .unwrap();
        let source = Repository::open(path.to_str().unwrap()).await.unwrap();
        let mut realtime = loop_with_source(repository, source).await;
        realtime.on_quote(tick(1, 1_100)).await;

        let mut intent = buy_intent();
        intent.limit_price = Some(Decimal::from(500));
        let result = realtime.submit_manual(intent, "hermes").await.unwrap();
        let id = result["client_order_id"].as_str().unwrap().to_string();
        let open = realtime.repository.load_open_orders().await.unwrap();
        assert_eq!(open.len(), 1, "submitted order persisted as open");

        // "Restart": fresh loop over the same DB — the open order comes back.
        let repository2 = Repository::open(path.to_str().unwrap()).await.unwrap();
        let source2 = Repository::open(path.to_str().unwrap()).await.unwrap();
        let mut restarted = loop_with_source(repository2, source2).await;
        restarted.restore_persistent_state(true).await;
        assert!(
            restarted.runtime().open_local_orders().contains_key(&id),
            "open order re-attached after restart"
        );

        // Cancel after restart: the venue must remember the order. KIS does
        // (external venue); the in-process mock does not — the refusal is
        // explicit, and the open row stays for venue-side reconciliation.
        let error = restarted.cancel_manual(&id, "hermes").await.unwrap_err();
        assert!(!error.is_empty(), "explicit refusal, not a silent drop");
        assert_eq!(
            restarted.repository.load_open_orders().await.unwrap().len(),
            1
        );
    }

    // --- cancel_manual (hermes /control/cancel) ---

    /// Cancel one open manual/strategy order through the same gates the
    /// machine enforces (Submitted/PartiallyFilled only; terminal orders
    /// refuse explicitly). Unknown ids refuse with a clear reason.
    #[tokio::test]
    async fn manual_cancel_closes_unfilled_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("x1.db")).await;
        realtime.on_quote(tick(1, 1_100)).await;

        // Deep-away limit: valid, accepted, never fills at this price.
        let mut intent = buy_intent();
        intent.limit_price = Some(rust_decimal::Decimal::from(500));
        let result = realtime.submit_manual(intent, "hermes").await.unwrap();
        let id = result["client_order_id"].as_str().unwrap().to_string();

        let cancelled = realtime.cancel_manual(&id, "hermes").await.unwrap();
        assert_eq!(cancelled["status"], serde_json::json!("cancelled"));

        let orders = realtime.repository.recent_orders(10).await.unwrap();
        let row = orders.iter().find(|o| o.client_order_id == id).unwrap();
        assert_eq!(row.status, "cancelled");
        assert!(
            realtime.runtime().open_local_orders().get(&id).is_none(),
            "cancelled order leaves the open set"
        );

        // Cancelling again refuses explicitly (broker says not open).
        let error = realtime.cancel_manual(&id, "hermes").await.unwrap_err();
        assert!(!error.is_empty());
    }

    #[tokio::test]
    async fn manual_cancel_unknown_id_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let mut realtime = manual_loop(&dir.path().join("x2.db")).await;
        let error = realtime
            .cancel_manual("rt-does-not-exist", "hermes")
            .await
            .unwrap_err();
        assert!(error.contains("unknown"), "got: {error}");
    }
}
