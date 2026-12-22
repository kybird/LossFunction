//! Persistence layer — SQLite (WAL) repository with audit-in-write-path.
//!
//! Conventions ported from the reference implementation:
//! - money crosses the boundary as Decimal, stored as INTEGER 1e-4 KRW;
//! - timestamps are app-supplied UTC ISO-8601 text (no DB clock defaults);
//! - every trading-state write records an audit row in the same transaction;
//! - numbered migrations tracked in `schema_migrations` (idempotent).
//!
//! Realm separation (2026-12-22): market data (quotes/candles/watchlist/
//! strategy_suggestions) lives in the shared database at `DATABASE_PATH`;
//! trading state (orders/fills/positions/audit_log/runtime_state/open_orders)
//! lives in a per-realm database (`<stem>-trading-<realm>.db`, realm =
//! memory|mock|real, selected at broker assembly). The audit log follows the
//! trading track because WAL mode gives no atomicity across ATTACHed files —
//! audit-in-write-path requires the audit table to share the trading
//! database. Market-only consumers open with `None` and fail loudly on any
//! trading operation.

mod migrations;
mod money;

pub use money::{int_to_money, money_to_int};

use chrono::{DateTime, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use crate::domain::order::{Order, OrderStatus};
use crate::types::{OrderSide, OrderType, Price, Quantity, Symbol};

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid symbol in row: {0}")]
    BadSymbol(String),
    #[error("storage failure: {0}")]
    Internal(String),
}

/// Clone is cheap — the pools are reference-counted; spawned background
/// tasks (e.g. backfill) take their own handle.
#[derive(Clone)]
pub struct Repository {
    /// Shared market-data pool (quotes, candles, watchlist, suggestions).
    market: SqlitePool,
    /// Per-realm trading pool (orders, fills, positions, audit, runtime
    /// state). None for market-only consumers — trading methods refuse.
    trading: Option<SqlitePool>,
}

/// `<database_path>` + realm → the sibling trading database path:
/// `data/lossfunction.db` + `real` → `data/lossfunction-trading-real.db`.
/// String surgery (not `Path`) so separators stay exactly as given — the
/// deploy target is Linux while dev tests run on Windows.
pub fn trading_db_path(database_path: &str, realm: &str) -> String {
    let separator = database_path
        .rfind('/')
        .map(|slash| (slash, '/'))
        .or_else(|| database_path.rfind('\\').map(|backslash| (backslash, '\\')));
    let (dir, file) = match separator {
        Some((at, _)) => database_path.split_at(at + 1),
        None => ("", database_path),
    };
    let stem_end = file.rfind('.').unwrap_or(file.len());
    let extension = file.rfind('.').map(|dot| &file[dot..]);
    match extension {
        Some(ext) => format!("{dir}{}-trading-{realm}{ext}", &file[..stem_end]),
        None => format!("{dir}{file}-trading-{realm}.db"),
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// Escape LIKE metacharacters so a filter term never widens into a pattern
/// ("we%ird" must not match everything).
fn escape_like(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Stored timestamps are app-supplied RFC3339 — a row that is not (corrupt
/// or foreign data) surfaces as a storage error, never a panic: reads must
/// not kill the process that owns the database.
fn parse_ts(raw: &str) -> Result<DateTime<Utc>, StorageError> {
    DateTime::parse_from_rfc3339(raw)
        .map_err(|error| {
            StorageError::Internal(format!("invalid stored timestamp {raw:?}: {error}"))
        })
        .map(|parsed| parsed.with_timezone(&Utc))
}

impl Repository {
    /// Open (creating if needed) the shared market database in WAL mode and,
    /// when `realm` is given, its sibling trading database. `None` opens a
    /// market-only repository (backfill/optimize tools) — trading methods
    /// then fail loudly instead of silently landing in a junk file.
    pub async fn open(path: &str, realm: Option<&str>) -> Result<Self, StorageError> {
        async fn open_pool(path: &str) -> Result<SqlitePool, StorageError> {
            if let Some(parent) = std::path::Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| StorageError::Internal(error.to_string()))?;
                }
            }
            let options = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_millis(5_000))
                .foreign_keys(true);
            Ok(SqlitePool::connect_with(options).await?)
        }

        let market = open_pool(path).await?;
        migrations::apply(&market, migrations::Track::Market)
            .await
            .map_err(StorageError::Db)?;
        let trading = match realm {
            Some(realm) => {
                let pool = open_pool(&trading_db_path(path, realm)).await?;
                migrations::apply(&pool, migrations::Track::Trading)
                    .await
                    .map_err(StorageError::Db)?;
                Some(pool)
            }
            None => None,
        };
        Ok(Self { market, trading })
    }

    pub async fn close(self) {
        self.market.close().await;
        if let Some(trading) = self.trading {
            trading.close().await;
        }
    }

    /// Re-run pending migrations on both tracks (idempotent no-op after
    /// `open` already applied them).
    pub async fn migrate(&self) -> Result<Vec<i64>, StorageError> {
        let mut applied = migrations::apply(&self.market, migrations::Track::Market)
            .await
            .map_err(StorageError::Db)?;
        if let Some(trading) = &self.trading {
            applied.extend(
                migrations::apply(trading, migrations::Track::Trading)
                    .await
                    .map_err(StorageError::Db)?,
            );
        }
        Ok(applied)
    }

    /// The trading pool — market-only repositories refuse loudly.
    fn trading(&self) -> Result<&SqlitePool, StorageError> {
        self.trading.as_ref().ok_or_else(|| {
            StorageError::Internal(
                "trading store not opened — this repository is market-only (no realm); \
                 trading operations require Repository::open(path, Some(realm))"
                    .to_string(),
            )
        })
    }

    async fn write(&self) -> Result<Transaction<'_, Sqlite>, StorageError> {
        Ok(self.trading()?.begin().await?)
    }

    // ── quotes ─────────────────────────────────────────────────────

    pub async fn insert_quote(
        &self,
        symbol: &Symbol,
        price: Price,
        quoted_at: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO quotes (symbol, price, quoted_at, received_at) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(symbol.as_str())
        .bind(money_to_int(price))
        .bind(quoted_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
        .bind(now_iso())
        .execute(&self.market)
        .await?;
        Ok(())
    }

    /// Latest stored price per symbol (mark-to-market display).
    pub async fn latest_quotes(&self) -> Result<Vec<(Symbol, Price)>, StorageError> {
        let rows = sqlx::query(
            "SELECT symbol, price FROM quotes \
             WHERE id IN (SELECT MAX(id) FROM quotes GROUP BY symbol)",
        )
        .fetch_all(&self.market)
        .await?;
        rows.iter()
            .map(|row| {
                let symbol: &str = row.try_get("symbol")?;
                Ok((
                    Symbol::parse(symbol)
                        .map_err(|_| StorageError::BadSymbol(symbol.to_string()))?,
                    int_to_money(row.try_get::<i64, _>("price")?),
                ))
            })
            .collect()
    }

    // ── market data candles ────────────────────────────────────────

    /// Upsert completed OHLCV bars; idempotent on (symbol, timeframe, ts) —
    /// a backfill re-run corrects rows in place instead of duplicating them.
    /// Prices cross the money boundary (1e-4 KRW integers) like every other
    /// write. Returns the number of rows written (inserts + updates).
    pub async fn upsert_candles(
        &self,
        bars: &[crate::marketdata::Bar],
    ) -> Result<u64, StorageError> {
        let mut tx = self.market.begin().await?;
        let mut written = 0u64;
        for bar in bars {
            let result = sqlx::query(
                "INSERT INTO candles (symbol, timeframe, ts, open, high, low, close, volume) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (symbol, timeframe, ts) DO UPDATE SET \
                     open = excluded.open, high = excluded.high, \
                     low = excluded.low, close = excluded.close, \
                     volume = excluded.volume",
            )
            .bind(bar.symbol.as_str())
            .bind(bar.timeframe.as_str())
            .bind(
                bar.timestamp
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            )
            .bind(money_to_int(bar.open))
            .bind(money_to_int(bar.high))
            .bind(money_to_int(bar.low))
            .bind(money_to_int(bar.close))
            .bind(bar.volume)
            .execute(&mut *tx)
            .await?;
            written += result.rows_affected();
        }
        tx.commit().await?;
        Ok(written)
    }

    /// Newest candle timestamp per symbol, symbol-ascending — the status
    /// page's data-freshness display.
    pub async fn latest_candle_dates(&self) -> Result<Vec<(String, String)>, StorageError> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT symbol, MAX(ts) FROM candles GROUP BY symbol ORDER BY symbol")
                .fetch_all(&self.market)
                .await?;
        Ok(rows)
    }

    // ── watchlist (persistent, editable) ───────────────────────────

    /// Current watchlist, position-ordered.
    pub async fn watchlist(&self) -> Result<Vec<Symbol>, StorageError> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT symbol FROM watchlist ORDER BY position, symbol")
                .fetch_all(&self.market)
                .await?;
        rows.into_iter()
            .map(|raw| Symbol::parse(&raw).map_err(|_| StorageError::BadSymbol(raw.clone())))
            .collect()
    }

    /// Insert if absent; false when it was already there (dup is a no-op).
    pub async fn add_to_watchlist(
        &self,
        symbol: &Symbol,
        source: &str,
    ) -> Result<bool, StorageError> {
        let inserted = sqlx::query(
            "INSERT INTO watchlist (symbol, position, added_at, source)              VALUES (?1, (SELECT COALESCE(MAX(position), 0) + 1 FROM watchlist), ?2, ?3)              ON CONFLICT (symbol) DO NOTHING RETURNING symbol",
        )
        .bind(symbol.as_str())
        .bind(now_iso())
        .bind(source)
        .fetch_optional(&self.market)
        .await?;
        Ok(inserted.is_some())
    }

    /// Delete if present; false when it was not.
    pub async fn remove_from_watchlist(&self, symbol: &Symbol) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM watchlist WHERE symbol = ?1")
            .bind(symbol.as_str())
            .execute(&self.market)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// First-boot seeding: only when the table is empty.
    pub async fn seed_watchlist(&self, symbols: &[Symbol]) -> Result<(), StorageError> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM watchlist")
            .fetch_one(&self.market)
            .await?;
        if count > 0 {
            return Ok(());
        }
        for symbol in symbols {
            self.add_to_watchlist(symbol, "settings-seed").await?;
        }
        Ok(())
    }

    /// Upsert the suggested default for one strategy (walk-forward winner).
    pub async fn upsert_strategy_suggestion(
        &self,
        strategy_key: &str,
        params_label: &str,
        improvement: &str,
        metrics_json: &serde_json::Value,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO strategy_suggestions (strategy_key, params_label, improvement, metrics_json, updated_at)              VALUES (?1, ?2, ?3, ?4, ?5)              ON CONFLICT (strategy_key) DO UPDATE SET                  params_label = excluded.params_label,                  improvement = excluded.improvement,                  metrics_json = excluded.metrics_json,                  updated_at = excluded.updated_at",
        )
        .bind(strategy_key)
        .bind(params_label)
        .bind(improvement)
        .bind(metrics_json.to_string())
        .bind(now_iso())
        .execute(&self.market)
        .await?;
        Ok(())
    }

    /// (strategy_key, params_label, improvement) for the strategy table.
    pub async fn strategy_suggestions(
        &self,
    ) -> Result<Vec<(String, String, String)>, StorageError> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT strategy_key, params_label, improvement FROM strategy_suggestions",
        )
        .fetch_all(&self.market)
        .await?;
        Ok(rows)
    }

    /// Total stored candle rows — backfill sanity check.
    pub async fn candle_count(&self) -> Result<i64, StorageError> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM candles")
            .fetch_one(&self.market)
            .await?;
        Ok(count)
    }

    /// Stored bars for one symbol/timeframe, oldest first.
    pub async fn daily_candles(
        &self,
        symbol: &Symbol,
        timeframe: crate::marketdata::Timeframe,
    ) -> Result<Vec<crate::marketdata::Bar>, StorageError> {
        let rows = sqlx::query(
            "SELECT symbol, ts, open, high, low, close, volume FROM candles \
             WHERE symbol = ?1 AND timeframe = ?2 ORDER BY ts ASC",
        )
        .bind(symbol.as_str())
        .bind(timeframe.as_str())
        .fetch_all(&self.market)
        .await?;
        rows.iter()
            .map(|row| {
                let raw: &str = row.try_get("symbol")?;
                Ok(crate::marketdata::Bar {
                    symbol: Symbol::parse(raw)
                        .map_err(|_| StorageError::BadSymbol(raw.to_string()))?,
                    timeframe,
                    timestamp: parse_ts(row.try_get("ts")?)?,
                    open: int_to_money(row.try_get::<i64, _>("open")?),
                    high: int_to_money(row.try_get::<i64, _>("high")?),
                    low: int_to_money(row.try_get::<i64, _>("low")?),
                    close: int_to_money(row.try_get::<i64, _>("close")?),
                    volume: row.try_get("volume")?,
                })
            })
            .collect()
    }

    // ── orders ─────────────────────────────────────────────────────

    pub async fn create_order(
        &self,
        order: &Order,
        mode: &str,
        rationale: &str,
    ) -> Result<(), StorageError> {
        let mut tx = self.write().await?;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO orders (client_order_id, symbol, side, order_type, \
             quantity, limit_price, status, mode, rationale, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        )
        .bind(order.client_order_id())
        .bind(order.symbol().as_str())
        .bind(match order.side() {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        })
        .bind(match order.order_type() {
            OrderType::Market => "market",
            OrderType::Limit => "limit",
        })
        .bind(order.quantity())
        .bind(order.limit_price().map(money_to_int))
        .bind(order.status().to_string())
        .bind(mode)
        .bind(rationale)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            "order.created",
            order.client_order_id(),
            &serde_json::json!({
                "symbol": order.symbol().as_str(),
                "side": order.side(), "order_type": order.order_type(),
                "quantity": order.quantity(),
                "limit_price": order.limit_price().map(|p| p.to_string()),
                "status": order.status().to_string(), "mode": mode,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn update_order_status(
        &self,
        client_order_id: &str,
        status: OrderStatus,
        broker_order_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let mut tx = self.write().await?;
        let result = sqlx::query(
            "UPDATE orders SET status = ?2, \
             broker_order_id = COALESCE(?3, broker_order_id), updated_at = ?4 \
             WHERE client_order_id = ?1",
        )
        .bind(client_order_id)
        .bind(status.to_string())
        .bind(broker_order_id)
        .bind(now_iso())
        .execute(&mut *tx)
        .await?;
        let updated = result.rows_affected() == 1;
        if updated {
            audit(
                &mut tx,
                "order.status_changed",
                client_order_id,
                &serde_json::json!({
                    "status": status.to_string(),
                    "broker_order_id": broker_order_id,
                }),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn recent_orders(&self, limit: i64) -> Result<Vec<RecentOrder>, StorageError> {
        let rows = sqlx::query(
            "SELECT client_order_id, symbol, side, quantity, limit_price, status, mode, \
             COALESCE(rationale, '') AS rationale, \
             created_at FROM orders ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(self.trading()?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(RecentOrder {
                    client_order_id: row.try_get("client_order_id")?,
                    mode: row.try_get("mode")?,
                    symbol: row.try_get::<String, _>("symbol")?,
                    side: row.try_get("side")?,
                    quantity: row.try_get("quantity")?,
                    limit_price: row
                        .try_get::<Option<i64>, _>("limit_price")?
                        .map(int_to_money),
                    status: row.try_get("status")?,
                    rationale: row.try_get("rationale")?,
                    created_at: parse_ts(row.try_get("created_at")?)?,
                })
            })
            .collect()
    }

    // ── fills ──────────────────────────────────────────────────────

    /// Insert a fill (idempotent on its natural key); true when inserted.
    pub async fn record_fill(
        &self,
        client_order_id: &str,
        symbol: &Symbol,
        side: OrderSide,
        quantity: Quantity,
        price: Price,
        executed_at: DateTime<Utc>,
    ) -> Result<bool, StorageError> {
        let mut tx = self.write().await?;
        let inserted = sqlx::query(
            "INSERT INTO fills (client_order_id, symbol, side, quantity, price, executed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(client_order_id)
        .bind(symbol.as_str())
        .bind(match side {
            crate::types::OrderSide::Buy => "buy",
            crate::types::OrderSide::Sell => "sell",
        })
        .bind(quantity)
        .bind(money_to_int(price))
        .bind(executed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
        .fetch_optional(&mut *tx)
        .await?;
        if inserted.is_none() {
            tx.commit().await?;
            return Ok(false);
        }
        audit(
            &mut tx,
            "fill.recorded",
            client_order_id,
            &serde_json::json!({
                "symbol": symbol.as_str(), "side": side, "quantity": quantity,
                "price": price.to_string(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn recent_fills(&self, limit: i64) -> Result<Vec<RecentFill>, StorageError> {
        let rows = sqlx::query(
            "SELECT f.client_order_id, f.symbol, f.side, f.quantity, f.price, f.executed_at, \
             COALESCE(o.rationale, '') AS rationale FROM fills f \
             LEFT JOIN orders o ON o.client_order_id = f.client_order_id \
             ORDER BY f.executed_at DESC, f.id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(self.trading()?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(RecentFill {
                    client_order_id: row.try_get("client_order_id")?,
                    symbol: row.try_get("symbol")?,
                    side: row.try_get("side")?,
                    quantity: row.try_get("quantity")?,
                    price: int_to_money(row.try_get("price")?),
                    executed_at: parse_ts(row.try_get("executed_at")?)?,
                    rationale: row.try_get("rationale")?,
                })
            })
            .collect()
    }

    /// Newest-last price series for one symbol (quotes table) — the status
    /// page sparkline source.
    pub async fn quote_history(
        &self,
        symbol: &Symbol,
        limit: i64,
    ) -> Result<Vec<Price>, StorageError> {
        let rows: Vec<i64> = sqlx::query_scalar(
            "SELECT price FROM quotes WHERE symbol = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(symbol.as_str())
        .bind(limit)
        .fetch_all(&self.market)
        .await?;
        let mut prices: Vec<Price> = rows.into_iter().map(int_to_money).collect();
        prices.reverse(); // oldest first, left-to-right reading order
        Ok(prices)
    }

    // ── positions ──────────────────────────────────────────────────

    pub async fn upsert_position(
        &self,
        symbol: &Symbol,
        quantity: Quantity,
        average_price: Price,
    ) -> Result<(), StorageError> {
        let mut tx = self.write().await?;
        // Change detection: the realtime loop calls this every cycle per
        // open position; an unconditional audit row was ~7,200 noise events
        // per position-hour that drowned the watch stream (and, before the
        // SQL-side filter, stalled its cursor entirely).
        let unchanged = sqlx::query(
            "SELECT 1 FROM positions WHERE symbol = ?1 AND quantity = ?2 AND average_price = ?3",
        )
        .bind(symbol.as_str())
        .bind(quantity)
        .bind(money_to_int(average_price))
        .fetch_optional(&mut *tx)
        .await?;
        if unchanged.is_some() {
            tx.commit().await?;
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO positions (symbol, quantity, average_price, as_of) \
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (symbol) DO UPDATE SET \
             quantity = excluded.quantity, \
             average_price = excluded.average_price, as_of = excluded.as_of",
        )
        .bind(symbol.as_str())
        .bind(quantity)
        .bind(money_to_int(average_price))
        .bind(now_iso())
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            "position.updated",
            symbol.as_str(),
            &serde_json::json!({
                "quantity": quantity, "average_price": average_price.to_string(),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replace the whole positions table with an account snapshot
    /// (boot grounding): delete + insert in one transaction, announced by a
    /// single `signal.live_grounded` audit row (not per-row noise). Rows the
    /// account no longer holds disappear — that is the point.
    pub async fn replace_positions(
        &self,
        positions: &[crate::broker::Position],
        cash: Option<Price>,
    ) -> Result<(), StorageError> {
        let mut tx = self.write().await?;
        sqlx::query("DELETE FROM positions")
            .execute(&mut *tx)
            .await?;
        for position in positions {
            sqlx::query(
                "INSERT INTO positions (symbol, quantity, average_price, as_of) \
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(position.symbol.as_str())
            .bind(position.quantity)
            .bind(money_to_int(position.average_price))
            .bind(now_iso())
            .execute(&mut *tx)
            .await?;
        }
        audit(
            &mut tx,
            "signal.live_grounded",
            "restore",
            &serde_json::json!({
                "positions": positions.len(),
                "cash": cash.map(|value| value.to_string()),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn positions(&self) -> Result<Vec<StoredPosition>, StorageError> {
        let rows =
            sqlx::query("SELECT symbol, quantity, average_price FROM positions ORDER BY symbol")
                .fetch_all(self.trading()?)
                .await?;
        rows.iter()
            .map(|row| {
                Ok(StoredPosition {
                    symbol: row.try_get("symbol")?,
                    quantity: row.try_get("quantity")?,
                    average_price: int_to_money(row.try_get("average_price")?),
                })
            })
            .collect()
    }

    // ── audit ──────────────────────────────────────────────────────

    /// Persist an operational event (controls, lifecycle) to the audit log.
    pub async fn record_event(
        &self,
        event_type: &str,
        subject: &str,
        payload: &serde_json::Value,
    ) -> Result<(), StorageError> {
        let mut tx = self.write().await?;
        audit(&mut tx, event_type, subject, payload).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Audit events after cursor `since`, oldest first — the watch source.
    /// `types` filters by event_type when non-empty: exact match or family
    /// prefix ("signal." matches signal.*). The filter runs in SQL so
    /// `LIMIT 200` pages over MATCHING events only — filtering after the
    /// limit stranded judgment events behind noise windows and stalled
    /// cursor loops (a8e7ad0 regression, 2026-12-22).
    pub async fn audit_since(
        &self,
        since: i64,
        types: Option<&[String]>,
    ) -> Result<Vec<AuditEvent>, StorageError> {
        let rows = match types {
            Some(filter) if !filter.is_empty() => {
                // All placeholders unnumbered: mixing ?1 with plain ? made the
                // driver's parameter indexing disagree with SQLite's.
                let mut sql = String::from(
                    "SELECT id, event_type, subject, payload, occurred_at FROM audit_log \
                     WHERE id > ? AND (",
                );
                for (index, _) in filter.iter().enumerate() {
                    if index > 0 {
                        sql.push_str(" OR ");
                    }
                    sql.push_str("(event_type = ? OR event_type LIKE ? ESCAPE '\\')");
                }
                sql.push_str(") ORDER BY id ASC LIMIT 200");
                let mut query = sqlx::query(&sql).bind(since);
                for item in filter {
                    // A term ending in '.' is already a family prefix; a bare
                    // term gets one appended ("signal" behaves like "signal."
                    // but never matches "signalx").
                    let prefix = if item.ends_with('.') {
                        escape_like(item)
                    } else {
                        format!("{}.", escape_like(item))
                    };
                    query = query.bind(item).bind(format!("{prefix}%"));
                }
                query.fetch_all(self.trading()?).await?
            }
            _ => {
                sqlx::query(
                    "SELECT id, event_type, subject, payload, occurred_at FROM audit_log              WHERE id > ?1 ORDER BY id ASC LIMIT 200",
                )
                .bind(since)
                .fetch_all(self.trading()?)
                .await?
            }
        };
        rows.iter()
            .map(|row| {
                Ok(AuditEvent {
                    id: row.try_get("id")?,
                    event_type: row.try_get("event_type")?,
                    subject: row.try_get::<Option<String>, _>("subject")?,
                    payload: serde_json::from_str(row.try_get::<&str, _>("payload")?)
                        .unwrap_or(serde_json::Value::Null),
                    occurred_at: parse_ts(row.try_get("occurred_at")?)?,
                })
            })
            .collect()
    }

    /// Key-value runtime state (e.g. the live epoch marker).
    pub async fn state_get(&self, key: &str) -> Result<Option<String>, StorageError> {
        let row = sqlx::query("SELECT value FROM runtime_state WHERE key = ?1")
            .bind(key)
            .fetch_optional(self.trading()?)
            .await?;
        Ok(row.map(|r| r.try_get::<String, _>("value")).transpose()?)
    }

    pub async fn state_set(&self, key: &str, value: &str) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO runtime_state (key, value) VALUES (?1, ?2)              ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(self.trading()?)
        .await?;
        Ok(())
    }

    /// Persist one open order so a restart can resume polling/cancelling.
    pub async fn upsert_open_order(
        &self,
        client_order_id: &str,
        broker_order_id: &str,
        status: &str,
    ) -> Result<(), StorageError> {
        sqlx::query(
            "INSERT INTO open_orders (client_order_id, broker_order_id, status, created_at)              VALUES (?1, ?2, ?3, ?4)              ON CONFLICT (client_order_id) DO UPDATE SET              broker_order_id = excluded.broker_order_id, status = excluded.status",
        )
        .bind(client_order_id)
        .bind(broker_order_id)
        .bind(status)
        .bind(now_iso())
        .execute(self.trading()?)
        .await?;
        Ok(())
    }

    pub async fn delete_open_order(&self, client_order_id: &str) -> Result<(), StorageError> {
        sqlx::query("DELETE FROM open_orders WHERE client_order_id = ?1")
            .bind(client_order_id)
            .execute(self.trading()?)
            .await?;
        Ok(())
    }

    /// Open orders as of the last shutdown — restore candidates.
    pub async fn load_open_orders(
        &self,
    ) -> Result<Vec<(String, String, String, Option<String>)>, StorageError> {
        let rows = sqlx::query(
            "SELECT client_order_id, broker_order_id, status, created_at FROM open_orders ORDER BY created_at",
        )
        .fetch_all(self.trading()?)
        .await?;
        Ok(rows
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("client_order_id")?,
                    row.try_get::<String, _>("broker_order_id")?,
                    row.try_get::<String, _>("status")?,
                    row.try_get::<Option<String>, _>("created_at")?,
                ))
            })
            .collect::<Result<_, StorageError>>()?)
    }

    /// Fills strictly after `since` (ISO text compare) — live-era replay
    /// source for portfolio restore.
    pub async fn fills_since(
        &self,
        since: &str,
    ) -> Result<Vec<(String, String, i64, i64)>, StorageError> {
        let rows = sqlx::query(
            "SELECT symbol, side, quantity, price FROM fills              WHERE executed_at > ?1 ORDER BY executed_at ASC",
        )
        .bind(since)
        .fetch_all(self.trading()?)
        .await?;
        Ok(rows
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("symbol")?,
                    row.try_get::<String, _>("side")?,
                    row.try_get::<i64, _>("quantity")?,
                    row.try_get::<i64, _>("price")?,
                ))
            })
            .collect::<Result<_, StorageError>>()?)
    }

    pub async fn recent_audit(&self, limit: i64) -> Result<Vec<AuditRow>, StorageError> {
        let rows = sqlx::query(
            "SELECT id, event_type, subject, payload, occurred_at FROM audit_log \
             ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(self.trading()?)
        .await?;
        let mut events: Vec<AuditRow> = rows
            .iter()
            .map(|row| {
                Ok(AuditRow {
                    event_type: row.try_get("event_type")?,
                    subject: row.try_get::<Option<String>, _>("subject")?,
                    payload: serde_json::from_str(row.try_get::<&str, _>("payload")?)
                        .unwrap_or(serde_json::Value::Null),
                    occurred_at: parse_ts(row.try_get("occurred_at")?)?,
                })
            })
            .collect::<Result<_, StorageError>>()?;
        events.reverse(); // oldest first for display
        Ok(events)
    }
}

async fn audit(
    tx: &mut Transaction<'_, Sqlite>,
    event_type: &str,
    subject: &str,
    payload: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (event_type, subject, payload, occurred_at) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(event_type)
    .bind(subject)
    .bind(payload.to_string())
    .bind(now_iso())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RecentOrder {
    pub client_order_id: String,
    pub symbol: String,
    /// Source label recorded at creation ("live-realtime", "paper-realtime",
    /// "hermes", …) — which mode/actor produced this order.
    pub mode: String,
    /// Why the strategy decided this trade (snapshot at order creation).
    pub rationale: String,
    pub side: String,
    pub quantity: Quantity,
    pub limit_price: Option<Price>,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RecentFill {
    pub client_order_id: String,
    pub symbol: String,
    /// Why the strategy decided this trade (snapshot at order creation).
    pub rationale: String,
    /// "buy" | "sell" — display decomposition of OrderSide.
    pub side: String,
    pub quantity: Quantity,
    pub price: Price,
    pub executed_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct StoredPosition {
    pub symbol: String,
    pub quantity: Quantity,
    pub average_price: Price,
}

#[derive(Debug, Clone)]
pub struct AuditRow {
    pub event_type: String,
    pub subject: Option<String>,
    pub payload: serde_json::Value,
    pub occurred_at: DateTime<Utc>,
}

/// One audit row with its cursor id — the watch long-poll payload.
#[derive(Debug, Clone)]
pub struct AuditEvent {
    pub id: i64,
    pub event_type: String,
    pub subject: Option<String>,
    pub payload: serde_json::Value,
    pub occurred_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::order::RestoredOrder;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    async fn repo() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::open(dir.path().join("test.db").to_str().unwrap(), Some("test"))
            .await
            .unwrap();
        (dir, repository)
    }

    async fn repo_market_only() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::open(dir.path().join("test.db").to_str().unwrap(), None)
            .await
            .unwrap();
        (dir, repository)
    }

    async fn tables(pool: &SqlitePool) -> Vec<String> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        rows.into_iter().map(|(name,)| name).collect()
    }

    fn order(id: &str, status: OrderStatus) -> Order {
        Order::restored(RestoredOrder {
            client_order_id: id.into(),
            symbol: Symbol::parse("005930").unwrap(),
            side: OrderSide::Buy,
            order_type: OrderType::Limit,
            quantity: 10,
            limit_price: Some(Decimal::from(79_000)),
            status,
            filled_quantity: 0,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn migrations_are_idempotent_per_track() {
        let (_dir, repository) = repo().await;
        let again = repository.migrate().await.unwrap();
        assert!(again.is_empty());

        // Shared market track: versions {1, 3, 4}, market tables only.
        let (market_version,): (i64,) = sqlx::query_as("SELECT MAX(version) FROM schema_migrations")
            .fetch_one(&repository.market)
            .await
            .unwrap();
        assert_eq!(market_version, 4);
        let market_tables = tables(&repository.market).await;
        for expected in ["quotes", "candles", "watchlist", "strategy_suggestions"] {
            assert!(market_tables.contains(&expected.to_string()), "missing {expected}");
        }
        assert!(!market_tables.contains(&"orders".to_string()));

        // Realm trading track: versions {201, 202}, trading + audit tables.
        let trading = repository.trading().unwrap();
        let (trading_version,): (i64,) =
            sqlx::query_as("SELECT MAX(version) FROM schema_migrations")
                .fetch_one(trading)
                .await
                .unwrap();
        assert_eq!(trading_version, 202);
        let trading_tables = tables(trading).await;
        for expected in [
            "orders",
            "fills",
            "positions",
            "audit_log",
            "runtime_state",
            "open_orders",
        ] {
            assert!(
                trading_tables.contains(&expected.to_string()),
                "missing {expected}"
            );
        }
    }

    /// Realm separation (2026-12-22 ghost-position incident): trading state a
    /// paper/memory run leaves behind must be invisible to the real realm,
    /// while market data stays shared.
    #[tokio::test]
    async fn realms_isolate_trading_state_but_share_market_data() {
        let dir = tempfile::tempdir().unwrap();
        let market_path = dir.path().join("lossfunction.db");
        let paper = Repository::open(market_path.to_str().unwrap(), Some("memory"))
            .await
            .unwrap();
        paper
            .create_order(&order("paper-1", OrderStatus::Filled), "paper", "sim")
            .await
            .unwrap();
        assert!(
            paper
                .record_fill(
                    "paper-1",
                    &Symbol::parse("005930").unwrap(),
                    OrderSide::Buy,
                    10,
                    Decimal::from(79_000),
                    Utc::now(),
                )
                .await
                .unwrap()
        );
        paper
            .upsert_position(&Symbol::parse("005930").unwrap(), 10, Decimal::from(79_000))
            .await
            .unwrap();
        paper
            .upsert_candles(&[crate::marketdata::Bar {
                symbol: Symbol::parse("005930").unwrap(),
                timeframe: crate::marketdata::Timeframe::Day,
                timestamp: Utc::now(),
                open: Decimal::from(79_000),
                high: Decimal::from(79_000),
                low: Decimal::from(79_000),
                close: Decimal::from(79_000),
                volume: 1,
            }])
            .await
            .unwrap();

        let real = Repository::open(market_path.to_str().unwrap(), Some("real"))
            .await
            .unwrap();
        assert!(real.positions().await.unwrap().is_empty());
        assert!(real.recent_orders(10).await.unwrap().is_empty());
        assert!(real.recent_fills(10).await.unwrap().is_empty());
        // Market data is shared across realms — no per-realm backfill.
        assert_eq!(real.candle_count().await.unwrap(), 1);
        // The audit trail follows the realm that wrote it.
        let paper_events = paper.recent_audit(50).await.unwrap();
        assert!(
            paper_events
                .iter()
                .any(|event| event.event_type == "fill.recorded")
        );
        let real_events = real.recent_audit(50).await.unwrap();
        assert!(
            real_events
                .iter()
                .all(|event| event.event_type != "fill.recorded")
        );
    }

    /// Market-only repositories (backfill/optimize tools) refuse trading
    /// operations loudly instead of writing to a junk file.
    #[tokio::test]
    async fn market_only_repository_refuses_trading_operations() {
        let (_dir, repository) = repo_market_only().await;
        assert!(matches!(
            repository.positions().await,
            Err(StorageError::Internal(_))
        ));
        assert!(matches!(
            repository.recent_orders(10).await,
            Err(StorageError::Internal(_))
        ));
        // Market operations work normally.
        repository
            .insert_quote(
                &Symbol::parse("035420").unwrap(),
                Decimal::from(41_000),
                Utc::now(),
            )
            .await
            .unwrap();
        assert_eq!(repository.latest_quotes().await.unwrap().len(), 1);
    }

    #[test]
    fn trading_db_path_derives_sibling_file() {
        assert_eq!(
            trading_db_path("data/lossfunction.db", "real"),
            "data/lossfunction-trading-real.db"
        );
        assert_eq!(
            trading_db_path("/srv/app/lf.sqlite", "mock"),
            "/srv/app/lf-trading-mock.sqlite"
        );
        assert_eq!(
            trading_db_path("bare-database", "memory"),
            "bare-database-trading-memory.db"
        );
    }

    /// The a8e7ad0 regression: SQL LIMIT 200 was applied BEFORE the type
    /// filter, so a judgment event sitting behind 200+ noise rows never
    /// surfaced and the cursor stalled. Filtering in SQL pages over
    /// matching events only.
    #[tokio::test]
    async fn watch_filter_pages_past_noise_windows() {
        let (_dir, repository) = repo().await;
        for _ in 0..300 {
            repository
                .record_event(
                    "position.updated",
                    "005930",
                    &serde_json::json!({"quantity": 10}),
                )
                .await
                .unwrap();
        }
        repository
            .record_event(
                "fill.recorded",
                "it-1",
                &serde_json::json!({"symbol": "005930"}),
            )
            .await
            .unwrap();

        let events = repository
            .audit_since(0, Some(&["fill.recorded".to_string()]))
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "judgment event behind the noise window");
        assert_eq!(events[0].event_type, "fill.recorded");
        // And the cursor advances past it: nothing more matching after.
        let after = repository
            .audit_since(events[0].id, Some(&["fill.recorded".to_string()]))
            .await
            .unwrap();
        assert!(after.is_empty());
    }

    /// Prefix semantics survive the move into SQL: "signal." matches the
    /// whole family, "signal" matches exactly-or-dotted (never "signalx"),
    /// and LIKE metacharacters in a term do not widen the match.
    #[tokio::test]
    async fn watch_filter_prefix_and_escaping_semantics() {
        let (_dir, repository) = repo().await;
        for event_type in [
            "signal.runtime_started",
            "signal.order_stalled",
            "signalx.fake",
            "we%ird",
        ] {
            repository
                .record_event(event_type, "it", &serde_json::json!({}))
                .await
                .unwrap();
        }

        let family = repository
            .audit_since(0, Some(&["signal.".to_string()]))
            .await
            .unwrap();
        assert_eq!(family.len(), 2, "dotted prefix matches the family");
        assert!(family.iter().all(|event| event.event_type.starts_with("signal.")));

        let bare = repository
            .audit_since(0, Some(&["signal".to_string()]))
            .await
            .unwrap();
        assert_eq!(
            bare.len(),
            2,
            "bare term is exact-or-dotted, never 'signalx'"
        );

        let escaped = repository
            .audit_since(0, Some(&["we%ird".to_string()]))
            .await
            .unwrap();
        assert_eq!(escaped.len(), 1, "LIKE metacharacters do not widen");
        assert_eq!(escaped[0].event_type, "we%ird");
    }

    /// position.updated fires only when the position actually changed —
    /// the realtime loop's per-cycle upsert must not flood the audit log.
    #[tokio::test]
    async fn position_updated_requires_a_change() {
        let (_dir, repository) = repo().await;
        let symbol = Symbol::parse("005930").unwrap();
        repository
            .upsert_position(&symbol, 10, Decimal::from(79_000))
            .await
            .unwrap();
        // Same quantity, same average price — no row, no audit.
        repository
            .upsert_position(&symbol, 10, Decimal::from(79_000))
            .await
            .unwrap();
        let events = repository.recent_audit(50).await.unwrap();
        assert_eq!(
            events.iter().filter(|event| event.event_type == "position.updated").count(),
            1
        );
        // A change does record.
        repository
            .upsert_position(&symbol, 11, Decimal::from(79_000))
            .await
            .unwrap();
        let events = repository.recent_audit(50).await.unwrap();
        assert_eq!(
            events.iter().filter(|event| event.event_type == "position.updated").count(),
            2
        );
    }

    #[tokio::test]
    async fn order_lifecycle_audited() {
        let (_dir, repository) = repo().await;

        repository
            .create_order(
                &order("it-1", OrderStatus::Pending),
                "paper",
                "it-rationale",
            )
            .await
            .unwrap();
        assert!(repository
            .update_order_status("it-1", OrderStatus::Submitted, Some("ODNO-77"))
            .await
            .unwrap());
        assert!(!repository
            .update_order_status("nope", OrderStatus::Filled, None)
            .await
            .unwrap());

        let executed_at = Utc::now();
        assert!(repository
            .record_fill(
                "it-1",
                &Symbol::parse("005930").unwrap(),
                OrderSide::Buy,
                10,
                Decimal::from(79_000),
                executed_at,
            )
            .await
            .unwrap());
        assert!(
            !repository
                .record_fill(
                    "it-1",
                    &Symbol::parse("005930").unwrap(),
                    OrderSide::Buy,
                    10,
                    Decimal::from(79_000),
                    executed_at,
                )
                .await
                .unwrap() // natural key blocks duplicates
        );

        repository
            .upsert_position(&Symbol::parse("005930").unwrap(), 10, Decimal::from(79_000))
            .await
            .unwrap();
        let positions = repository.positions().await.unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].quantity, 10);
        assert_eq!(positions[0].average_price, Decimal::from(79_000));

        let events = repository.recent_audit(50).await.unwrap();
        let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "order.created",
                "order.status_changed",
                "fill.recorded",
                "position.updated"
            ]
        );

        let orders = repository.recent_orders(10).await.unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].status, "submitted");
        assert_eq!(orders[0].limit_price, Some(Decimal::from(79_000)));
    }

    #[tokio::test]
    async fn quotes_stored_with_scaled_money() {
        let (_dir, repository) = repo().await;
        let symbol = Symbol::parse("035420").unwrap();
        repository
            .insert_quote(&symbol, Decimal::from_str("41000.5").unwrap(), Utc::now())
            .await
            .unwrap();
        let quotes = repository.latest_quotes().await.unwrap();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].1, Decimal::from_str("41000.5").unwrap());
    }

    #[tokio::test]
    async fn record_event_writes_audit() {
        let (_dir, repository) = repo().await;
        repository
            .record_event(
                "control.kill_switch",
                "operator",
                &serde_json::json!({"activate": true}),
            )
            .await
            .unwrap();
        let events = repository.recent_audit(10).await.unwrap();
        assert_eq!(events[0].event_type, "control.kill_switch");
        assert_eq!(events[0].payload["activate"], serde_json::json!(true));
    }

    /// Day and min1 bars for the same symbol coexist — the candles key is
    /// (symbol, timeframe, ts), so adding minute bars never disturbs the
    /// daily series (분봉 적재 무충돌).
    #[tokio::test]
    async fn day_and_min1_candles_coexist() {
        let (_dir, repository) = repo().await;
        repository.migrate().await.unwrap();

        let symbol = Symbol::parse("005930").unwrap();
        let day_ts = DateTime::parse_from_rfc3339("2026-12-18T06:30:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let minute_ts = DateTime::parse_from_rfc3339("2026-12-18T06:30:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let price = Decimal::from(79_000);
        let day_bar = crate::marketdata::Bar {
            symbol: symbol.clone(),
            timeframe: crate::marketdata::Timeframe::Day,
            timestamp: day_ts,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 1_000,
        };
        let minute_bar = crate::marketdata::Bar {
            symbol: symbol.clone(),
            timeframe: crate::marketdata::Timeframe::Min1,
            timestamp: minute_ts,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 100,
        };
        repository.upsert_candles(&[day_bar]).await.unwrap();
        // Same (symbol, ts), different timeframe — must land as a second row.
        repository.upsert_candles(&[minute_bar]).await.unwrap();

        let daily = repository
            .daily_candles(&symbol, crate::marketdata::Timeframe::Day)
            .await
            .unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].volume, 1_000);
        let minute = repository
            .daily_candles(&symbol, crate::marketdata::Timeframe::Min1)
            .await
            .unwrap();
        assert_eq!(minute.len(), 1);
        assert_eq!(minute[0].volume, 100);
        assert_eq!(repository.candle_count().await.unwrap(), 2);
    }

    /// A corrupted stored timestamp surfaces as a storage error, never a
    /// panic — reads must not kill the process owning the database
    /// (was: parse_ts `.expect`).
    #[tokio::test]
    async fn corrupted_timestamp_is_an_error_not_a_panic() {
        let (_dir, repository) = repo().await;
        repository.migrate().await.unwrap();

        sqlx::query(
            "INSERT INTO candles (symbol, timeframe, ts, open, high, low, close, volume)              VALUES ('005930', 'day', 'not-a-timestamp', 100, 100, 100, 100, 1)",
        )
        .execute(&repository.market)
        .await
        .unwrap();

        let result = repository
            .daily_candles(
                &Symbol::parse("005930").unwrap(),
                crate::marketdata::Timeframe::Day,
            )
            .await;
        assert!(matches!(result, Err(StorageError::Internal(_))));
    }

    /// Watchlist persistence: seed-once, add (dup no-op), remove, order.
    #[tokio::test]
    async fn watchlist_add_remove_seed_semantics() {
        let (_dir, repository) = repo().await;
        repository.migrate().await.unwrap();

        let samsung = Symbol::parse("005930").unwrap();
        let naver = Symbol::parse("035420").unwrap();
        repository
            .seed_watchlist(&[samsung.clone(), naver.clone()])
            .await
            .unwrap();
        // Seeding again must not duplicate.
        repository
            .seed_watchlist(std::slice::from_ref(&samsung))
            .await
            .unwrap();
        assert_eq!(repository.watchlist().await.unwrap().len(), 2);

        // Duplicate add is a no-op (false).
        assert!(!repository.add_to_watchlist(&samsung, "web").await.unwrap());
        let kakao = Symbol::parse("035720").unwrap();
        assert!(repository.add_to_watchlist(&kakao, "web").await.unwrap());
        assert_eq!(repository.watchlist().await.unwrap().len(), 3);

        assert!(repository.remove_from_watchlist(&naver).await.unwrap());
        assert!(!repository.remove_from_watchlist(&naver).await.unwrap());
        let remaining = repository.watchlist().await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&kakao));
    }
}
