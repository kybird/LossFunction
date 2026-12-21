//! 국내주식 기간별시세(일/주/월/년) — `MarketDataSource` implementation.
//!
//! Verified against the official sample repository (examples_llm/
//! domestic_stock/inquire_daily_itemchartprice):
//! - GET `/uapi/domestic-stock/v1/quotations/inquire-daily-itemchartprice`
//! - tr_id `FHKST03010100` (실전 = 모의 — no V prefix)
//! - query: FID_COND_MRKT_DIV_CODE=J, FID_INPUT_ISCD, FID_INPUT_DATE_1/2
//!   (YYYYMMDD), FID_PERIOD_DIV_CODE=D, FID_ORG_ADJ_PRC
//! - **max 100 rows per call** — this endpoint has no tr_cont pagination;
//!   long ranges are chunked into non-overlapping 100-calendar-day windows
//!   (~68 trading bars each). A window that still returns a full 100 rows
//!   is split recursively so no bar can be silently dropped.
//! - output2 rows: stck_bsop_date (YYYYMMDD), stck_oprc/stck_hgpr/
//!   stck_lwpr/stck_clpr, acml_vol — string fields; missing values fail
//!   loudly (wiki: kis-api, fail-loud).

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use std::str::FromStr;

use crate::kis::rest::KisRestClient;
use crate::marketdata::{Bar, MarketDataError, MarketDataSource, Timeframe};
use crate::types::Symbol;

const PATH: &str = "/uapi/domestic-stock/v1/quotations/inquire-daily-itemchartprice";
const TR_ID: &str = "FHKST03010100";
/// ~68 trading bars per window — comfortably under the 100-row cap.
const WINDOW_DAYS: i64 = 100;
const MAX_SPLIT_DEPTH: u8 = 6;
/// A full page means the window may be hiding older bars.
const PAGE_LIMIT: usize = 100;

/// Minute bars (주식일별분봉조회). Verified against the official backtester
/// (kis_backtest/providers/kis/data.py): time-cursor pagination — start at
/// 15:30:00 KST, next cursor is the earliest `stck_cntg_hour` of the page,
/// stop at the session open (<= 09:00:00) or a short page. **Max 120 rows
/// per call; minute bars are retained ~1 year** (소급 상한 — the official
/// sample's note), so long history must come from tick aggregation.
const MINUTE_PATH: &str = "/uapi/domestic-stock/v1/quotations/inquire-time-dailychartprice";
const MINUTE_TR_ID: &str = "FHKST03010230";
const MINUTE_PAGE_LIMIT: usize = 120;
const SESSION_OPEN: &str = "090000";
const SESSION_CLOSE: &str = "153000";

/// KIS daily-bar source over an existing [`KisRestClient`]. Prices default to
/// 수정주가 (adjusted) so indicator series stay continuous across 권리락.
pub struct KisChartSource {
    rest: KisRestClient,
    /// "0" = 수정주가 (default), "1" = 원주가.
    org_adj_prc: &'static str,
}

impl KisChartSource {
    pub fn new(rest: KisRestClient) -> Self {
        Self {
            rest,
            org_adj_prc: "0",
        }
    }

    /// One window fetch, rate-aware: KIS caps requests per second and serves
    /// the cap as HTTP 500 EGW00201 (raw 2026-11-20 Case 7 — burst of ~20
    /// back-to-back window fetches trips it; recovers in seconds, no penalty).
    /// A 200ms pause between windows keeps the walk under the cap; a tripped
    /// EGW00201 is retried after a 1s backoff.
    async fn fetch_window(
        &self,
        symbol: &Symbol,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<Bar>, MarketDataError> {
        const MAX_ATTEMPTS: u8 = 4;
        for attempt in 1..=MAX_ATTEMPTS {
            if attempt > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
            }
            match self.fetch_page(symbol, start, end).await {
                Ok(bars) => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    return Ok(bars);
                }
                Err(error) => {
                    if error.to_string().contains("EGW00201") && attempt < MAX_ATTEMPTS {
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        unreachable!("the loop always returns within MAX_ATTEMPTS")
    }

    /// One HTTP page fetch: request a single window, parse, sort, dedup.
    async fn fetch_page(
        &self,
        symbol: &Symbol,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<Bar>, MarketDataError> {
        let query = [
            ("FID_COND_MRKT_DIV_CODE", "J".to_string()),
            ("FID_INPUT_ISCD", symbol.as_str().to_string()),
            ("FID_INPUT_DATE_1", start.format("%Y%m%d").to_string()),
            ("FID_INPUT_DATE_2", end.format("%Y%m%d").to_string()),
            ("FID_PERIOD_DIV_CODE", "D".to_string()),
            ("FID_ORG_ADJ_PRC", self.org_adj_prc.to_string()),
        ];
        let (body, _) = self
            .rest
            .request(reqwest::Method::GET, PATH, TR_ID, None, Some(&query), None)
            .await
            .map_err(|error| MarketDataError::Source(error.to_string()))?;

        let rows = body
            .get("output2")
            .and_then(Value::as_array)
            .ok_or_else(|| MarketDataError::Source("response missing output2 array".into()))?;

        let mut bars: Vec<Bar> = rows
            .iter()
            .map(|row| parse_row(symbol, row))
            .collect::<Result<Vec<_>, _>>()?;
        bars.sort_by_key(|bar| bar.timestamp);
        bars.dedup_by(|a, b| a.timestamp == b.timestamp);
        Ok(bars)
    }

    /// One trading day of 1-minute bars for `date` (KST calendar date),
    /// oldest first. Pages backward from the 15:30 close via the
    /// `FID_INPUT_HOUR_1` time cursor — the endpoint has no tr_cont.
    ///
    /// Refuses weekends: KIS replays the last trading day's bars under the
    /// requested date (measured 2026-12-20 — Sat/Sun both served Friday
    /// verbatim), and the response carries no date field to detect the
    /// replay client-side. Holiday dates share the same limitation — run
    /// backfills for trading days only. Rows outside the regular session
    /// (evening/NXT trades measured 18:00-19:59 KST) are dropped.
    pub async fn minute_bars(
        &self,
        symbol: &Symbol,
        date: NaiveDate,
    ) -> Result<Vec<Bar>, MarketDataError> {
        use chrono::Datelike;
        match date.weekday() {
            chrono::Weekday::Sat | chrono::Weekday::Sun => return Ok(Vec::new()),
            _ => {}
        }
        let date_param = date.format("%Y%m%d").to_string();
        let mut cursor = SESSION_CLOSE.to_string();
        let mut all: Vec<Bar> = Vec::new();
        loop {
            let query = [
                ("FID_COND_MRKT_DIV_CODE", "J".to_string()),
                ("FID_INPUT_ISCD", symbol.as_str().to_string()),
                ("FID_INPUT_HOUR_1", cursor.clone()),
                ("FID_INPUT_DATE_1", date_param.clone()),
                ("FID_PW_DATA_INCU_YN", "Y".to_string()),
                ("FID_FAKE_TICK_INCU_YN", String::new()),
            ];
            let (body, _) = self
                .rest
                .request(
                    reqwest::Method::GET,
                    MINUTE_PATH,
                    MINUTE_TR_ID,
                    None,
                    Some(&query),
                    None,
                )
                .await
                .map_err(|error| MarketDataError::Source(error.to_string()))?;
            let rows = body
                .get("output2")
                .and_then(Value::as_array)
                .ok_or_else(|| MarketDataError::Source("response missing output2 array".into()))?;

            let page_len = rows.len();
            let mut bars: Vec<Bar> = rows
                .iter()
                // Regular session only — evening/NXT rows (18:00-19:59 KST
                // measured) are out of contract for this pipeline.
                .filter(|row| {
                    let hour = row["stck_cntg_hour"].as_str().unwrap_or_default();
                    (SESSION_OPEN..=SESSION_CLOSE).contains(&hour)
                })
                .map(|row| parse_minute_row(symbol, row, date))
                .collect::<Result<Vec<_>, _>>()?;
            if bars.is_empty() {
                break; // nothing in-session on this page — stop walking
            }
            let earliest = bars
                .iter()
                .map(|bar| bar.timestamp)
                .min()
                .expect("page with rows has an earliest bar");
            all.append(&mut bars);

            // Cursor = the page's earliest minute; stop conditions mirror
            // the official backtester: session open reached or short page.
            let earliest_hhmmss = earliest
                .with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).unwrap())
                .format("%H%M%S")
                .to_string();
            if earliest_hhmmss.as_str() <= SESSION_OPEN || page_len < MINUTE_PAGE_LIMIT {
                break;
            }
            cursor = earliest_hhmmss;
            // Same per-second cap discipline as the daily walk.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        all.sort_by_key(|bar| bar.timestamp);
        all.dedup_by(|a, b| a.timestamp == b.timestamp);
        Ok(all)
    }
}

fn parse_row(symbol: &Symbol, row: &Value) -> Result<Bar, MarketDataError> {
    let field = |name: &str| -> Result<&str, MarketDataError> {
        row.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                MarketDataError::Source(format!("bar row missing field {name:?}: {row}"))
            })
    };
    let price = |name: &str| -> Result<Decimal, MarketDataError> {
        Decimal::from_str(field(name)?)
            .map_err(|error| MarketDataError::Source(format!("bad price in {name}: {error}")))
    };

    let date = NaiveDate::parse_from_str(field("stck_bsop_date")?, "%Y%m%d")
        .map_err(|error| MarketDataError::Source(format!("bad stck_bsop_date: {error}")))?;
    // The bar's completion instant: KST 15:30 close == 06:30 UTC same date.
    let timestamp = Utc.from_utc_datetime(&date.and_hms_opt(6, 30, 0).expect("valid hm"));

    Ok(Bar {
        symbol: symbol.clone(),
        timeframe: Timeframe::Day,
        timestamp,
        open: price("stck_oprc")?,
        high: price("stck_hgpr")?,
        low: price("stck_lwpr")?,
        close: price("stck_clpr")?,
        volume: field("acml_vol")?
            .parse::<i64>()
            .map_err(|error| MarketDataError::Source(format!("bad acml_vol: {error}")))?,
    })
}

/// One minute-bar row. The official backtester combines the requested
/// `FID_INPUT_DATE_1` with `stck_cntg_hour` (HHMMSS KST) — the row itself
/// carries no date field. Close is `stck_prpr` (current-price naming), not
/// the daily chart's `stck_clpr`.
fn parse_minute_row(symbol: &Symbol, row: &Value, date: NaiveDate) -> Result<Bar, MarketDataError> {
    let field = |name: &str| -> Result<&str, MarketDataError> {
        row.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                MarketDataError::Source(format!("bar row missing field {name:?}: {row}"))
            })
    };
    let price = |name: &str| -> Result<Decimal, MarketDataError> {
        Decimal::from_str(field(name)?)
            .map_err(|error| MarketDataError::Source(format!("bad price in {name}: {error}")))
    };

    let time = chrono::NaiveTime::parse_from_str(field("stck_cntg_hour")?, "%H%M%S")
        .map_err(|error| MarketDataError::Source(format!("bad stck_cntg_hour: {error}")))?;
    // KST wall time -> UTC (−9h).
    let timestamp = Utc.from_utc_datetime(&date.and_time(time)) - Duration::hours(9);

    Ok(Bar {
        symbol: symbol.clone(),
        timeframe: Timeframe::Min1,
        timestamp,
        open: price("stck_oprc")?,
        high: price("stck_hgpr")?,
        low: price("stck_lwpr")?,
        close: price("stck_prpr")?,
        volume: field("cntg_vol")?
            .parse::<i64>()
            .map_err(|error| MarketDataError::Source(format!("bad cntg_vol: {error}")))?,
    })
}

#[async_trait::async_trait]
impl MarketDataSource for KisChartSource {
    async fn daily_bars(
        &self,
        symbol: &Symbol,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Bar>, MarketDataError> {
        let (from_date, end_date) = (from.date_naive(), to.date_naive());
        if from_date > end_date {
            return Ok(Vec::new());
        }

        // Walk non-overlapping 100-day windows; a page that comes back full
        // (100 rows) may hide older bars, so subdivide it — an explicit work
        // stack instead of recursion (async fns cannot recurse unboxed).
        let mut pending: Vec<(NaiveDate, NaiveDate, u8)> = Vec::new();
        let mut start = from_date;
        while start <= end_date {
            let window_end = (start + Duration::days(WINDOW_DAYS - 1)).min(end_date);
            pending.push((start, window_end, 0));
            start = window_end + Duration::days(1);
        }

        let mut all = Vec::new();
        while let Some((window_start, window_end, depth)) = pending.pop() {
            let bars = self.fetch_window(symbol, window_start, window_end).await?;
            if bars.len() >= PAGE_LIMIT && depth < MAX_SPLIT_DEPTH && window_start < window_end {
                let mid = window_start + Duration::days((window_end - window_start).num_days() / 2);
                pending.push((window_start, mid, depth + 1));
                pending.push((mid + Duration::days(1), window_end, depth + 1));
                continue; // page discarded; halves re-fetch it entirely
            }
            all.extend(bars);
        }
        all.sort_by_key(|bar| bar.timestamp);
        all.dedup_by(|a, b| a.timestamp == b.timestamp);
        all.retain(|bar| bar.timestamp >= from && bar.timestamp <= to);
        Ok(all)
    }
}
