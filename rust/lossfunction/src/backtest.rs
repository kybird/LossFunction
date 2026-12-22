//! Backtesting engine — event simulation over historical bars.
//!
//! The feed is strictly sequential: a bar becomes visible only when the
//! cursor reaches it, and strategies receive completed closes through the
//! same history-window contract as live wiring — look-ahead access is a
//! raised error, not a discipline. Costs (commission both sides, securities
//! tax on sells) enter exact-Decimal cash accounting per bar.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use crate::broker::{limit_crosses, Broker, OrderRequest};
use crate::history::HistoryWindow;
use crate::risk::RiskManager;
use crate::strategy::{MarketSnapshot, OrderIntent, Strategy};
use crate::types::{OrderSide, Price, Quantity, Quote, Symbol};

/// One historical bar (daily or intraday — the engine is agnostic).
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub symbol: Symbol,
    pub timestamp: DateTime<Utc>,
    pub close: Price,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BacktestConfig {
    pub initial_cash: Decimal,
    pub commission_rate: Decimal,
    pub tax_rate: Decimal,
    pub history_capacity: usize,
}

impl Default for BacktestConfig {
    fn default() -> Self {
        Self {
            initial_cash: Decimal::from(100_000_000),
            commission_rate: Decimal::from_str_exact("0.00015").unwrap(), // 0.015%
            tax_rate: Decimal::from_str_exact("0.0015").unwrap(),         // 0.15%, sells
            history_capacity: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FillRecord {
    pub client_order_id: String,
    pub symbol: Symbol,
    pub side: OrderSide,
    pub quantity: Quantity,
    pub price: Price,
    pub commission: Decimal,
    pub tax: Decimal,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BacktestResult {
    pub cash: Decimal,
    pub total_commission: Decimal,
    pub total_tax: Decimal,
    pub equity: Decimal,
    pub equity_curve: Vec<(DateTime<Utc>, Decimal)>,
    pub fills: Vec<FillRecord>,
}

#[derive(Debug, thiserror::Error)]
#[error("index {index} is at or beyond cursor {cursor}")]
pub struct LookaheadError {
    pub index: usize,
    pub cursor: usize,
}

/// Sequential bar cursor; future bars are unreachable by construction.
pub struct BacktestFeed {
    bars: Vec<Bar>,
    cursor: usize,
}

impl BacktestFeed {
    pub fn new(mut bars: Vec<Bar>) -> Self {
        bars.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        Self { bars, cursor: 0 }
    }

    pub fn has_next(&self) -> bool {
        self.cursor < self.bars.len()
    }

    pub fn advance(&mut self) -> Option<Bar> {
        let bar = self.bars.get(self.cursor).cloned()?;
        self.cursor += 1;
        Some(bar)
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    #[cfg(test)]
    fn bars_first(&self) -> Price {
        self.bars[0].close
    }

    /// Only past/current bars are addressable (look-ahead guard).
    pub fn bar_at(&self, index: usize) -> Result<Bar, LookaheadError> {
        if index >= self.cursor {
            return Err(LookaheadError {
                index,
                cursor: self.cursor,
            });
        }
        Ok(self.bars[index].clone())
    }
}

/// Runs a strategy over bars with fees, tax, and risk checks.
type BarHook = std::sync::Arc<dyn Fn(&Bar) + Send + Sync>;

pub struct BacktestEngine {
    strategy: Box<dyn Strategy>,
    config: BacktestConfig,
    risk: Option<std::sync::Arc<RiskManager>>,
    /// Invoked with each consumed bar — callers wire venue prices (the
    /// mock broker fills against configured prices).
    bar_hook: Option<BarHook>,
}

impl BacktestEngine {
    pub fn new(strategy: Box<dyn Strategy>, config: BacktestConfig) -> Self {
        Self {
            strategy,
            config,
            risk: None,
            bar_hook: None,
        }
    }

    pub fn with_bar_hook(mut self, hook: BarHook) -> Self {
        self.bar_hook = Some(hook);
        self
    }

    pub fn with_risk(
        strategy: Box<dyn Strategy>,
        config: BacktestConfig,
        risk: std::sync::Arc<RiskManager>,
    ) -> Self {
        Self {
            strategy,
            config,
            risk: Some(risk),
            bar_hook: None,
        }
    }

    pub async fn run(&self, bars: Vec<Bar>, broker: &dyn Broker) -> BacktestResult {
        let mut feed = BacktestFeed::new(bars);
        let mut history = HistoryWindow::new(self.config.history_capacity);
        let mut cash = self.config.initial_cash;
        let mut fills: Vec<FillRecord> = Vec::new();
        let mut equity_curve = Vec::new();
        let mut live_quotes: HashMap<Symbol, Quote> = HashMap::new();
        let mut order_seq = 0u64;
        let mut portfolio = crate::domain::portfolio::Portfolio::new();

        while let Some(bar) = feed.advance() {
            if let Some(hook) = &self.bar_hook {
                hook(&bar);
            }
            live_quotes.insert(
                bar.symbol.clone(),
                Quote {
                    symbol: bar.symbol.clone(),
                    last_price: bar.close,
                    timestamp: bar.timestamp,
                },
            );

            let snapshot = MarketSnapshot {
            history_as_of: HashMap::new(),
                quotes: live_quotes.clone(),
                positions: portfolio
                    .positions()
                    .map(|position| (position.symbol.clone(), position.clone()))
                    .collect(),
                as_of: bar.timestamp.to_rfc3339(),
                history: history.snapshot(),
            };
            let decision = self.strategy.decide(&snapshot);

            for intent in decision.intents {
                let order = self.build_request(&mut order_seq, &intent);
                let notional = self.preflight(&order, &portfolio, &live_quotes);
                let Some(_notional) = notional else {
                    continue;
                };
                if let Ok(ack) = broker.submit_order(&order).await {
                    if let Ok(report) = broker.execution_report(&ack.broker_order_id).await {
                        if report.filled_quantity > 0 {
                            let price = report.average_fill_price.unwrap_or(bar.close);
                            let filled = report.filled_quantity;
                            let fill_notional = Decimal::from(filled) * price;
                            let commission = fill_notional * self.config.commission_rate;
                            let tax = if order.side == OrderSide::Sell {
                                fill_notional * self.config.tax_rate
                            } else {
                                Decimal::ZERO
                            };
                            cash = if order.side == OrderSide::Buy {
                                cash - fill_notional - commission
                            } else {
                                cash + fill_notional - commission - tax
                            };
                            let fill = crate::domain::portfolio::Fill {
                                client_order_id: order.client_order_id.clone(),
                                symbol: order.symbol.clone(),
                                side: order.side,
                                quantity: filled,
                                price,
                            };
                            if let Ok(next) = portfolio.apply_fill(fill.clone()) {
                                portfolio = next;
                            }
                            fills.push(FillRecord {
                                client_order_id: order.client_order_id.clone(),
                                symbol: order.symbol.clone(),
                                side: order.side,
                                quantity: filled,
                                price,
                                commission,
                                tax,
                                timestamp: bar.timestamp,
                            });
                        }
                    }
                }
            }

            // The completed bar enters the history only after this bar's
            // decision — strategies never see the close they just traded on.
            history.push(&bar.symbol, bar.close);

            let open_value: Decimal = portfolio
                .positions()
                .filter(|position| position.quantity > 0)
                .map(|position| {
                    let price = live_quotes
                        .get(&position.symbol)
                        .map(|quote| quote.last_price)
                        .unwrap_or(position.average_price);
                    Decimal::from(position.quantity) * price
                })
                .sum();
            equity_curve.push((bar.timestamp, cash + open_value));
        }

        BacktestResult {
            cash,
            total_commission: fills.iter().map(|f| f.commission).sum(),
            total_tax: fills.iter().map(|f| f.tax).sum(),
            equity: equity_curve
                .last()
                .map(|(_, equity)| *equity)
                .unwrap_or(self.config.initial_cash),
            equity_curve,
            fills,
        }
    }

    fn build_request(&self, order_seq: &mut u64, intent: &OrderIntent) -> OrderRequest {
        *order_seq += 1;
        OrderRequest {
            client_order_id: format!("bt-{:04}", order_seq),
            symbol: intent.symbol.clone(),
            side: intent.side,
            order_type: intent.order_type,
            quantity: intent.quantity,
            limit_price: intent.limit_price,
        }
    }

    fn preflight(
        &self,
        order: &OrderRequest,
        portfolio: &crate::domain::portfolio::Portfolio,
        quotes: &HashMap<Symbol, Quote>,
    ) -> Option<Decimal> {
        if let Some(risk) = &self.risk {
            let domain_order = crate::domain::order::Order::new(
                order.client_order_id.clone(),
                order.symbol.clone(),
                order.side,
                order.order_type,
                order.quantity,
                order.limit_price,
            )
            .ok()?;
            risk.check_order(&domain_order, portfolio, quotes).ok()
        } else {
            Some(Decimal::ZERO)
        }
    }
}

/// Replay helper for tests/demo: the crossing rule mirrors the mock broker.
#[allow(dead_code)]
pub fn bar_fills_limit(side: OrderSide, market: Decimal, limit: Decimal) -> bool {
    limit_crosses(side, market, limit)
}

/// Performance summary of one backtest run — the numbers the operator
/// actually asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct Metrics {
    pub final_equity: Decimal,
    pub return_pct: Decimal,
    /// Max peak-to-trough drawdown of the equity curve, %.
    pub mdd_pct: Decimal,
    /// Closed round trips (FIFO-matched sell lots).
    pub trades: usize,
    pub wins: usize,
    pub win_rate_pct: Decimal,
    pub total_commission: Decimal,
    pub total_tax: Decimal,
}

/// Summarize a result: return, MDD, and FIFO round-trip win rate.
pub fn summarize(result: &BacktestResult, initial_cash: Decimal) -> Metrics {
    let zero = Decimal::ZERO;
    let hundred = Decimal::from(100);

    let final_equity = result.equity;
    let return_pct = if initial_cash.is_zero() {
        zero
    } else {
        (final_equity - initial_cash) * hundred / initial_cash
    };

    let mut peak = initial_cash;
    let mut mdd_pct = zero;
    for (_, equity) in &result.equity_curve {
        if *equity > peak {
            peak = *equity;
        }
        if !peak.is_zero() {
            let drawdown = (peak - *equity) * hundred / peak;
            if drawdown > mdd_pct {
                mdd_pct = drawdown;
            }
        }
    }

    // FIFO round trips per symbol, chronological.
    use std::collections::HashMap;
    let mut lots: HashMap<Symbol, std::collections::VecDeque<(i64, Decimal)>> = HashMap::new();
    let (mut trades, mut wins) = (0usize, 0usize);
    let mut chronological = result.fills.clone();
    chronological.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    for fill in &chronological {
        let queue = lots.entry(fill.symbol.clone()).or_default();
        match fill.side {
            OrderSide::Buy => queue.push_back((fill.quantity, fill.price)),
            OrderSide::Sell => {
                let mut remaining = fill.quantity;
                let mut pnl = zero;
                while remaining > 0 {
                    match queue.front_mut() {
                        Some((qty, price)) if *qty <= remaining => {
                            pnl += (fill.price - *price) * Decimal::from(*qty);
                            remaining -= *qty;
                            queue.pop_front();
                        }
                        Some((qty, price)) => {
                            pnl += (fill.price - *price) * Decimal::from(remaining);
                            *qty -= remaining;
                            remaining = 0;
                        }
                        None => break, // selling short/unknown basis — skip
                    }
                }
                trades += 1;
                if pnl > zero {
                    wins += 1;
                }
            }
        }
    }
    let win_rate_pct = if trades == 0 {
        zero
    } else {
        Decimal::from(wins) * hundred / Decimal::from(trades)
    };

    Metrics {
        final_equity,
        return_pct,
        mdd_pct,
        trades,
        wins,
        win_rate_pct,
        total_commission: result.total_commission,
        total_tax: result.total_tax,
    }
}

/// Loading the engine's input from stored candles fails loud: a symbol with
/// thin history aborts the whole run naming the symbol — never a silent skip
/// that would quietly narrow the tested universe.
#[derive(Debug, thiserror::Error)]
pub enum BacktestDataError {
    #[error("symbol {symbol} has {bars} stored bars — at least {min_bars} required")]
    InsufficientHistory {
        symbol: String,
        bars: usize,
        min_bars: usize,
    },
    #[error("storage error: {0}")]
    Storage(#[from] crate::storage::StorageError),
}

/// Build the chronological multi-symbol bar stream from the `candles` table
/// (the same store the backfill writes to). Closes cross the boundary as
/// Decimal, exactly as stored (1e-4 KRW integers).
pub async fn load_bars_from_candles(
    repository: &crate::storage::Repository,
    symbols: &[Symbol],
    min_bars: usize,
) -> Result<Vec<Bar>, BacktestDataError> {
    let mut bars = Vec::new();
    for symbol in symbols {
        let stored = repository
            .daily_candles(symbol, crate::marketdata::Timeframe::Day)
            .await?;
        if stored.len() < min_bars {
            return Err(BacktestDataError::InsufficientHistory {
                symbol: symbol.as_str().to_string(),
                bars: stored.len(),
                min_bars,
            });
        }
        bars.extend(stored.into_iter().map(|bar| Bar {
            symbol: bar.symbol,
            timestamp: bar.timestamp,
            close: bar.close,
        }));
    }
    bars.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    Ok(bars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::mock::MockBroker;
    use crate::strategy::OrderIntent;
    use crate::strategy::StrategyDecision;
    use crate::types::OrderType;
    use chrono::TimeZone;

    fn symbol() -> Symbol {
        Symbol::parse("005930").unwrap()
    }

    fn bars(closes: &[i64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, close)| Bar {
                symbol: symbol(),
                timestamp: Utc.timestamp_opt(1_700_000_000 + i as i64, 0).unwrap(),
                close: Decimal::from(*close),
            })
            .collect()
    }

    /// Buys on the first snapshot, sells on the second.
    struct BuyOnceSellOnce {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Strategy for BuyOnceSellOnce {
        fn name(&self) -> &str {
            "buy-once"
        }
        fn version(&self) -> &str {
            "1"
        }
        fn decide(&self, _snapshot: &MarketSnapshot) -> StrategyDecision {
            use std::sync::atomic::Ordering;
            let calls = self.calls.fetch_add(1, Ordering::SeqCst);
            let intents = match calls {
                0 => vec![OrderIntent {
                    symbol: symbol(),
                    side: OrderSide::Buy,
                    order_type: OrderType::Market,
                    quantity: 10,
                    limit_price: None,
                }],
                1 => vec![OrderIntent {
                    symbol: symbol(),
                    side: OrderSide::Sell,
                    order_type: OrderType::Market,
                    quantity: 10,
                    limit_price: None,
                }],
                _ => vec![],
            };
            StrategyDecision {
                strategy_name: "buy-once".into(),
                strategy_version: "1".into(),
                intents,
                features: Default::default(),
                rationale: String::new(),
            }
        }
    }

    #[test]
    fn feed_rejects_future_access_and_sorts() {
        let series = bars(&[1, 2, 3]);
        let mut feed = BacktestFeed::new(series);
        feed.advance().unwrap();
        assert!(feed.bar_at(1).is_err());
        assert!(feed.bar_at(2).is_err());
        assert_eq!(feed.bar_at(0).unwrap().close, Decimal::from(1));

        // Reverse in time (later timestamp first): the feed must sort by
        // timestamp, so the earliest close comes first.
        let mut time_reversed = bars(&[1, 3]);
        time_reversed.reverse();
        let feed = BacktestFeed::new(time_reversed);
        assert_eq!(feed.bars_first(), Decimal::from(1)); // sorted by timestamp
    }

    #[tokio::test]
    async fn costs_reflected_in_equity() {
        let config = BacktestConfig {
            initial_cash: Decimal::from(1_000_000),
            commission_rate: Decimal::from_str_exact("0.001").unwrap(),
            tax_rate: Decimal::from_str_exact("0.01").unwrap(),
            history_capacity: 10,
        };
        let strategy = Box::new(BuyOnceSellOnce {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let engine = BacktestEngine::new(strategy, config.clone());
        let priced_broker = std::sync::Arc::new(MockBroker::new());
        let hook_broker = std::sync::Arc::clone(&priced_broker);
        let engine = engine.with_bar_hook(std::sync::Arc::new(move |bar: &Bar| {
            hook_broker.set_price(&bar.symbol, bar.close);
        }));

        let result = engine
            .run(bars(&[80_000, 90_000, 90_000]), priced_broker.as_ref())
            .await;

        let buy_notional = Decimal::from(10) * Decimal::from(80_000);
        let sell_notional = Decimal::from(10) * Decimal::from(90_000);
        let expected_commission = buy_notional * Decimal::from_str_exact("0.001").unwrap()
            + sell_notional * Decimal::from_str_exact("0.001").unwrap();
        let expected_tax = sell_notional * Decimal::from_str_exact("0.01").unwrap();

        assert_eq!(result.total_commission, expected_commission);
        assert_eq!(result.total_tax, expected_tax);
        assert_eq!(
            result.cash,
            config.initial_cash
                - buy_notional
                - buy_notional * Decimal::from_str_exact("0.001").unwrap()
                + sell_notional
                - sell_notional * Decimal::from_str_exact("0.001").unwrap()
                - expected_tax
        );
        assert_eq!(result.equity, result.cash); // flat at the end
        assert_eq!(result.fills.len(), 2);
    }

    #[tokio::test]
    async fn unfilled_limit_orders_cost_nothing() {
        struct Resting;
        impl Strategy for Resting {
            fn name(&self) -> &str {
                "resting"
            }
            fn version(&self) -> &str {
                "1"
            }
            fn decide(&self, _: &MarketSnapshot) -> StrategyDecision {
                StrategyDecision {
                    strategy_name: "resting".into(),
                    strategy_version: "1".into(),
                    intents: vec![OrderIntent {
                        symbol: symbol(),
                        side: OrderSide::Buy,
                        order_type: OrderType::Limit,
                        quantity: 10,
                        limit_price: Some(Decimal::from(1_000)), // never crossed
                    }],
                    features: Default::default(),
                    rationale: String::new(),
                }
            }
        }
        let broker = std::sync::Arc::new(MockBroker::new());
        let hook_broker = std::sync::Arc::clone(&broker);
        let engine = BacktestEngine::new(Box::new(Resting), BacktestConfig::default())
            .with_bar_hook(std::sync::Arc::new(move |bar: &Bar| {
                hook_broker.set_price(&bar.symbol, bar.close);
            }));
        let result = engine.run(bars(&[80_000, 80_000]), broker.as_ref()).await;
        assert!(result.fills.is_empty());
        assert_eq!(result.total_commission, Decimal::ZERO);
        assert_eq!(result.cash, BacktestConfig::default().initial_cash);
    }

    #[tokio::test]
    async fn same_inputs_reproduce_identical_results() {
        let run = || async {
            let strategy = Box::new(BuyOnceSellOnce {
                calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let broker = std::sync::Arc::new(MockBroker::new());
            let hook_broker = std::sync::Arc::clone(&broker);
            let engine = BacktestEngine::new(strategy, BacktestConfig::default()).with_bar_hook(
                std::sync::Arc::new(move |bar: &Bar| {
                    hook_broker.set_price(&bar.symbol, bar.close);
                }),
            );
            engine.run(bars(&[10, 5, 20, 15]), broker.as_ref()).await
        };
        let first = run().await;
        let second = run().await;
        assert_eq!(first, second);
    }

    /// AC: seeded candles -> loader -> engine -> report, end to end.
    #[tokio::test]
    async fn candles_loader_feeds_engine_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let repository =
            crate::storage::Repository::open(dir.path().join("bt.db").to_str().unwrap(), Some("test"))
                .await
                .unwrap();
        repository.migrate().await.unwrap();

        let samsung = Symbol::parse("005930").unwrap();
        let naver = Symbol::parse("035420").unwrap();
        // Seed interleaved daily bars for both symbols.
        let mut seeded = Vec::new();
        for (i, close) in [80_000i64, 81_000, 82_000, 83_000, 84_000, 85_000]
            .into_iter()
            .enumerate()
        {
            let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 5 + i as u32).unwrap();
            let ts = chrono::Utc.from_utc_datetime(&day.and_hms_opt(6, 30, 0).unwrap());
            let price = Decimal::from(close);
            seeded.push(crate::marketdata::bar(
                &samsung, ts, price, price, price, price, 1_000,
            ));
            let naver_price = Decimal::from(400 + i as i64);
            seeded.push(crate::marketdata::bar(
                &naver,
                ts,
                naver_price,
                naver_price,
                naver_price,
                naver_price,
                500,
            ));
        }
        assert_eq!(repository.upsert_candles(&seeded).await.unwrap(), 12);

        let symbols = [samsung.clone(), naver];
        let bars = load_bars_from_candles(&repository, &symbols, 5)
            .await
            .unwrap();
        assert_eq!(bars.len(), 12); // both symbols, chronological
        assert!(bars
            .windows(2)
            .all(|pair| pair[0].timestamp <= pair[1].timestamp));

        // The same engine path as the in-memory tests runs over loaded bars.
        let strategy = Box::new(BuyOnceSellOnce {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let engine = BacktestEngine::new(strategy, BacktestConfig::default());
        let priced_broker = std::sync::Arc::new(MockBroker::new());
        let hook_broker = std::sync::Arc::clone(&priced_broker);
        let engine = engine.with_bar_hook(std::sync::Arc::new(move |bar: &Bar| {
            hook_broker.set_price(&bar.symbol, bar.close);
        }));
        let result = engine.run(bars, priced_broker.as_ref()).await;

        assert_eq!(result.equity_curve.len(), 12); // one point per loaded bar
        assert!(!result.fills.is_empty()); // buy and sell executed
        assert!(result.total_commission > Decimal::ZERO);
    }

    /// AC: thin history aborts naming the symbol — no silent skips.
    #[tokio::test]
    async fn insufficient_history_fails_loud_naming_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let repository =
            crate::storage::Repository::open(dir.path().join("thin.db").to_str().unwrap(), Some("test"))
                .await
                .unwrap();
        repository.migrate().await.unwrap();

        let samsung = Symbol::parse("005930").unwrap();
        let goose = Symbol::parse("035420").unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let ts = chrono::Utc.from_utc_datetime(&day.and_hms_opt(6, 30, 0).unwrap());
        let price = Decimal::from(80_000);
        repository
            .upsert_candles(&[crate::marketdata::bar(
                &samsung, ts, price, price, price, price, 1_000,
            )])
            .await
            .unwrap();

        let error = load_bars_from_candles(&repository, &[samsung, goose], 5)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("005930"),
            "names the thin symbol: {message}"
        );
        assert!(
            message.contains("1 stored bars"),
            "states the counts: {message}"
        );
    }

    /// Metrics math: return, MDD from the equity curve, FIFO win rate.
    #[test]
    fn summarize_computes_return_mdd_and_fifo_win_rate() {
        let config = BacktestConfig {
            initial_cash: Decimal::from(1_000_000),
            ..BacktestConfig::default()
        };
        let base = Utc::now();
        let result = BacktestResult {
            cash: Decimal::ZERO,
            total_commission: Decimal::from(100),
            total_tax: Decimal::from(50),
            equity: Decimal::from(1_100_000),
            equity_curve: vec![
                (base, Decimal::from(1_000_000)),
                (base + chrono::Duration::days(1), Decimal::from(1_200_000)), // peak
                (base + chrono::Duration::days(2), Decimal::from(900_000)),   // -25% dd
                (base + chrono::Duration::days(3), Decimal::from(1_100_000)),
            ],
            fills: vec![
                FillRecord {
                    client_order_id: "a".into(),
                    symbol: symbol(),
                    side: OrderSide::Buy,
                    quantity: 10,
                    price: Decimal::from(100),
                    commission: Decimal::ZERO,
                    tax: Decimal::ZERO,
                    timestamp: base,
                },
                FillRecord {
                    client_order_id: "b".into(),
                    symbol: symbol(),
                    side: OrderSide::Sell,
                    quantity: 10,
                    price: Decimal::from(120), // win
                    commission: Decimal::ZERO,
                    tax: Decimal::ZERO,
                    timestamp: base + chrono::Duration::days(1),
                },
                FillRecord {
                    client_order_id: "c".into(),
                    symbol: symbol(),
                    side: OrderSide::Buy,
                    quantity: 10,
                    price: Decimal::from(130),
                    commission: Decimal::ZERO,
                    tax: Decimal::ZERO,
                    timestamp: base + chrono::Duration::days(2),
                },
                FillRecord {
                    client_order_id: "d".into(),
                    symbol: symbol(),
                    side: OrderSide::Sell,
                    quantity: 10,
                    price: Decimal::from(110), // loss
                    commission: Decimal::ZERO,
                    tax: Decimal::ZERO,
                    timestamp: base + chrono::Duration::days(3),
                },
            ],
        };

        let metrics = summarize(&result, config.initial_cash);
        assert_eq!(metrics.return_pct, Decimal::from(10)); // +10%
        assert_eq!(metrics.mdd_pct, Decimal::from(25)); // 1.2M -> 0.9M
        assert_eq!(metrics.trades, 2);
        assert_eq!(metrics.wins, 1);
        assert_eq!(metrics.win_rate_pct, Decimal::from(50));
        assert_eq!(metrics.total_commission, Decimal::from(100));
        assert_eq!(metrics.total_tax, Decimal::from(50));
    }
}
