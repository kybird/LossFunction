//! Numbered, idempotent schema migrations (SQLite dialect) — two tracks.
//!
//! Same schema as the reference implementation: money INTEGER in 1e-4 KRW,
//! timestamps TEXT UTC ISO-8601 app-supplied, JSON TEXT payloads.
//!
//! Tracks (realm separation, 2026-12-22): market data (quotes/candles/
//! watchlist/strategy_suggestions) lives in the shared database every mode
//! reads; trading state (orders/fills/positions/audit_log/runtime_state/
//! open_orders) lives in a per-realm database (memory/mock/real) selected at
//! assembly. The audit log follows the trading track deliberately: WAL mode
//! gives no atomicity across ATTACHed files, so keeping audit-in-write-path
//! (same transaction as the trading write it describes) requires the audit
//! table to share the trading database. Number spaces are disjoint (market
//! 1..99 reusing the pre-split numbers so legacy shared databases skip them
//! as already applied; trading 201.. for the always-fresh realm files).

use sqlx::{Row, SqlitePool};

/// Market + shared tables. Version numbers 1/3/4 are the pre-split numbers
/// of these statements — a legacy (pre-split) shared database has them
/// recorded as applied and skips cleanly; its inert trading tables are left
/// untouched as paper-era history.
const MIGRATION_1: &str = r#"
CREATE TABLE quotes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    symbol      TEXT NOT NULL,
    price       INTEGER NOT NULL,
    quoted_at   TEXT NOT NULL,
    received_at TEXT NOT NULL
);
CREATE INDEX quotes_symbol_time_idx ON quotes (symbol, quoted_at DESC);

CREATE TABLE candles (
    symbol    TEXT NOT NULL,
    timeframe TEXT NOT NULL,
    ts        TEXT NOT NULL,
    open      INTEGER NOT NULL,
    high      INTEGER NOT NULL,
    low       INTEGER NOT NULL,
    close     INTEGER NOT NULL,
    volume    INTEGER NOT NULL,
    PRIMARY KEY (symbol, timeframe, ts)
);
"#;

/// The watchlist becomes a first-class, editable, persistent state.
const MIGRATION_3: &str = r#"
CREATE TABLE watchlist (
    symbol    TEXT PRIMARY KEY,
    position  INTEGER NOT NULL DEFAULT 0,
    added_at  TEXT NOT NULL,
    source    TEXT NOT NULL DEFAULT 'manual'
);
"#;

/// Walk-forward results offered as suggested defaults (per strategy).
const MIGRATION_4: &str = r#"
CREATE TABLE strategy_suggestions (
    strategy_key TEXT PRIMARY KEY,
    params_label TEXT NOT NULL,
    improvement  TEXT NOT NULL,
    metrics_json TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);
"#;

const MARKET_MIGRATIONS: &[(i64, &str)] = &[
    (1, MIGRATION_1),
    (3, MIGRATION_3),
    (4, MIGRATION_4),
];

/// Trading tables (realm database) — the final schema in two steps. Realm
/// databases are always fresh, so the pre-split ALTERs (fills symbol/side,
/// orders rationale) are folded into the base statements. Versions start at
/// 201: a namespace no legacy database ever recorded, so a realm file can
/// never mistake itself for partially migrated.
const MIGRATION_201: &str = r#"
CREATE TABLE orders (
    client_order_id TEXT PRIMARY KEY,
    broker_order_id TEXT UNIQUE,
    symbol        TEXT NOT NULL,
    side          TEXT NOT NULL,
    order_type    TEXT NOT NULL,
    quantity      INTEGER NOT NULL,
    limit_price   INTEGER,
    status        TEXT NOT NULL,
    mode          TEXT NOT NULL DEFAULT 'paper',
    rationale     TEXT NOT NULL DEFAULT '',
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);
CREATE INDEX orders_status_idx ON orders (status);

CREATE TABLE fills (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    client_order_id TEXT NOT NULL REFERENCES orders (client_order_id),
    symbol          TEXT NOT NULL DEFAULT '',
    side            TEXT NOT NULL DEFAULT '',
    quantity        INTEGER NOT NULL,
    price           INTEGER NOT NULL,
    executed_at     TEXT NOT NULL,
    UNIQUE (client_order_id, executed_at, quantity, price)
);

CREATE TABLE positions (
    symbol        TEXT PRIMARY KEY,
    quantity      INTEGER NOT NULL,
    average_price INTEGER NOT NULL,
    as_of         TEXT NOT NULL
);

CREATE TABLE audit_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type  TEXT NOT NULL,
    subject     TEXT,
    payload     TEXT NOT NULL,
    occurred_at TEXT NOT NULL
);
CREATE INDEX audit_subject_idx ON audit_log (subject, occurred_at DESC);
"#;

/// Restart state preservation (2026-12-21): the runtime's own memory —
/// live epoch marker, open-order tracking for polling/cancel resumption.
const MIGRATION_202: &str = r#"
CREATE TABLE runtime_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE open_orders (
    client_order_id TEXT PRIMARY KEY,
    broker_order_id TEXT NOT NULL,
    status          TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
"#;

const TRADING_MIGRATIONS: &[(i64, &str)] = &[(201, MIGRATION_201), (202, MIGRATION_202)];

/// Which track a database file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    /// Shared market data (quotes, candles, watchlist, suggestions).
    Market,
    /// Per-realm trading state (orders, fills, positions, audit, runtime).
    Trading,
}

impl Track {
    fn migrations(self) -> &'static [(i64, &'static str)] {
        match self {
            Track::Market => MARKET_MIGRATIONS,
            Track::Trading => TRADING_MIGRATIONS,
        }
    }
}

/// Apply pending migrations for `track`; returns versions applied this run.
pub async fn apply(pool: &SqlitePool, track: Track) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;

    let rows = sqlx::query("SELECT version FROM schema_migrations")
        .fetch_all(pool)
        .await?;
    let applied: Vec<i64> = rows
        .iter()
        .map(|row| -> i64 { row.try_get(0usize).unwrap_or_default() })
        .collect();

    let mut newly_applied = Vec::new();
    for (version, sql) in track.migrations() {
        if applied.contains(version) {
            continue;
        }
        let mut tx = pool.begin().await?;
        // executescript is not exposed by sqlx; batch statements one by one.
        for statement in sql.split(';') {
            let trimmed = statement.trim();
            if trimmed.is_empty() {
                continue;
            }
            sqlx::query(trimmed).execute(&mut *tx).await?;
        }
        sqlx::query(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, datetime('now'))",
        )
        .bind(version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        newly_applied.push(*version);
    }
    Ok(newly_applied)
}
