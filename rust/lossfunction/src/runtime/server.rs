//! axum HTTP server: health JSON, status page, and the kill-switch control.
//!
//! Controls share the page listener — loopback-only by deployment default;
//! do not expose the port publicly.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;

use crate::risk::RiskManager;
use crate::runtime::backfill::{spawn_backfill, BackfillCredentials, BackfillStatus};
use crate::storage::Repository;
use crate::types::Symbol;

/// Shared application state for the HTTP handlers.
pub struct AppState {
    pub trading_mode: String,
    pub broker: String,
    /// Storage realm of this assembly (memory|mock|real) — trading state
    /// and the audit stream are per-realm; watch consumers compare this to
    /// detect a mode switch (cursor restart).
    pub realm: String,
    pub database_path: String,
    pub risk: Arc<RiskManager>,
    pub repository: Repository,
    pub started: Instant,
    /// Live backfill state shown on the status page.
    pub backfill: Arc<std::sync::Mutex<BackfillStatus>>,
    /// Present only when credentials reached this process (env/vault
    /// upstream); the web layer never fetches secrets itself.
    pub backfill_creds: Option<BackfillCredentials>,
    pub watchlist: Vec<Symbol>,
    /// "name vN" — what is deciding right now.
    pub strategy_label: String,
    /// Live backtest-run state shown on the status page.
    pub backtest: Arc<std::sync::Mutex<BackfillStatus>>,
    /// Screener run state shown on the watchlist page.
    pub screen: Arc<std::sync::Mutex<BackfillStatus>>,
    /// Optimize run state shown in the lab.
    pub optimize: Arc<std::sync::Mutex<BackfillStatus>>,
    /// Where candles come from for lab controls (backtest/optimize). In a
    /// simulation session the live DB is the sim target — real bars live in
    /// the source DB, which this field points at (same DB outside sim).
    pub candle_source: Repository,
    /// Realtime WS liveness (connection flag, last frame/tick). None outside
    /// the KIS realtime path.
    pub ws: Option<Arc<crate::kis::ws::WsLiveness>>,
    /// The realtime trading loop, shared for manual orders (hermes
    /// `/control/order`). None when no quote loop is assembled (e.g. pure
    /// demo mode) — the endpoint refuses explicitly then.
    pub order_loop: Option<Arc<tokio::sync::Mutex<crate::runtime::realtime::RealtimeLoop>>>,
}

pub type SharedState = Arc<AppState>;

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(overview_page))
        .route("/positions", get(positions_page))
        .route("/lab", get(lab_page))
        .route("/data", get(data_page))
        .route("/audit", get(audit_page))
        .route("/healthz", get(health))
        .route("/api/status", get(api_status))
        .route("/api/help", get(api_help))
        .route("/api/watch", get(api_watch))
        .route("/control/halt", post(control_halt))
        .route("/control/resume", post(control_resume))
        .route("/control/order", post(control_order))
        .route("/control/cancel", post(control_cancel))
        .route("/control/backfill", post(control_backfill))
        .route("/strategies", get(strategies))
        .route("/symbol/{code}", get(symbol_page))
        .route("/control/backtest", post(control_backtest))
        .route("/watchlist", get(watchlist_page))
        .route("/control/watchlist", post(control_watchlist))
        .route("/control/screener", post(control_screener))
        .route("/control/optimize", post(control_optimize))
        .route(
            "/control/generate-strategy",
            post(control_generate_strategy),
        )
        .with_state(state)
}

async fn health(State(state): State<SharedState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "service": "lossfunction-runtime",
        "trading_mode": state.trading_mode,
        "broker": state.broker,
        "kill_switch": state.risk.kill_switch_active(),
        "kill_reason": state.risk.kill_reason(),
        "uptime_seconds": state.started.elapsed().as_secs(),
    }))
}

#[derive(serde::Deserialize)]
struct WatchQuery {
    /// Return events with id greater than this cursor.
    since: i64,
    /// Hold the connection up to this many seconds waiting for an event
    /// (capped at 60, default 30). Timeout returns an empty list.
    timeout: Option<u64>,
    /// Optional comma-separated event_type filter (exact match).
    types: Option<String>,
}

/// Long-poll watch over the audit log (the hermes "watch then react" loop):
/// blocks until a new event lands after `since` or the timeout passes.
async fn api_watch(
    State(state): State<SharedState>,
    axum::extract::Query(query): axum::extract::Query<WatchQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let since = query.since;
    let timeout = query.timeout.unwrap_or(30).min(60);
    // Default: judgment events only (owner design 2026-12-21) — signals,
    // fills, and halt/resume. Lifecycle noise needs an explicit types=.
    let types: Vec<String> = match query.types.as_deref() {
        Some("") | None => ["signal.", "fill.recorded", "control.halt", "control.resume"]
            .iter()
            .map(|t| t.to_string())
            .collect(),
        Some(explicit) => explicit
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout);
    loop {
        let events = state
            .repository
            .audit_since(since, Some(&types))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !events.is_empty() || tokio::time::Instant::now() >= deadline {
            let last_id = events.last().map(|e| e.id).unwrap_or(since);
            return Ok(Json(serde_json::json!({
                "events": events.iter().map(|e| serde_json::json!({
                    "id": e.id,
                    "event_type": e.event_type,
                    "subject": e.subject,
                    "payload": e.payload,
                    "occurred_at": e.occurred_at.to_rfc3339(),
                })).collect::<Vec<_>>(),
                "last_id": last_id,
                "realm": state.realm,
                "timed_out": events.is_empty(),
            })));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Self-describing API for internal agents (hermes): what exists, how to
/// call it, what rejections mean. Served by the app itself so the spec is
/// always the deployed one.
async fn api_help() -> Json<serde_json::Value> {
    Json(json!({
        "service": "lossfunction-runtime",
        "description": "한국 주식 자동매매 런타임. 모든 제어는 내부 네트워크(phoenix-internal)에서만 도달 가능.",
        "endpoints": [
            {
                "method": "GET", "path": "/healthz",
                "description": "프로세스 생존 여부. status=ok면 살아 있음."
            },
            {
                "method": "GET", "path": "/api/status",
                "description": "전체 상태 스냅샷 — 모드·브로커·realm(저장 영역 memory|mock|real)·cash(라이브에서만: 실계좌 예수금, 부트 그라운딩 시점 값)·account(라이브에서만: 실계좌 전체 보유 스냅샷, 표시 전용)·전략·킬스위치·WS liveness(원시 epoch ms)·포지션·최근 주문/체결(orders[].mode = 생성 라벨)·잡 상태. positions는 소유 장부다 — 이 런타임이 스스로 확보한 수량만 담고, 매도 가능 표면도 여기로 한정된다. 오너의 수동 보유는 account 쪽에만 나타난다(매도되지 않는다)."
            },
            {
                "method": "POST", "path": "/control/order",
                "description": "주문 제출. 전략 루프와 동일한 리스크 게이트를 통과한다.",
                "body": {
                    "symbol": "종목코드 6자리 (예: 005930)",
                    "side": "buy | sell",
                    "quantity": "수량 (양의 정수)",
                    "order_type": "limit (기본) | market",
                    "limit_price": "지정가 (문자열 숫자, limit일 때 필수; market은 생략)"
                },
                "example": {"symbol": "005930", "side": "buy", "quantity": 1, "limit_price": "74000"},
                "success": {"client_order_id": "rt-...", "status": "submitted | filled | ..."},
                "rejections": {
                    "kill_switch": "킬스위치 활성 중 — /control/resume로 해제 전까지 전 주문 거부",
                    "no_quote": "해당 종목의 최신 시세가 없음 (장외 시간 등)",
                    "stale_market_data": "시세가 너무 오래됨",
                    "sell_exceeds_owned": "매도 수량이 이 런타임이 소유한 장부 수량 초과 — 계좌에 있어도 오너 수동 보유는 매도 불가",
                    "order_notional_exceeded": "주문 금액이 한도 초과",
                    "position_quantity_exceeded": "보유 수량 한도 초과",
                    "gross_exposure_exceeded": "총 익스포저 한도 초과",
                    "daily_loss_limit_exceeded": "당일 손실 한도 도달"
                },
                "note": "거래 시간은 09:00-15:30 KST. 모든 시도(성공·거부)는 감사 로그에 control.order로 기록된다."
            },
            {
                "method": "POST", "path": "/control/cancel",
                "description": "미체결 주문 취소. 상태머신 게이트 — Submitted/PartiallyFilled만 취소 가능, 그 외(체결완료·이미취소·알 수 없음)는 명시 거부.",
                "body": {"client_order_id": "취소할 주문 ID (/control/order 응답 또는 /api/status 의 orders)"},
                "success": {"client_order_id": "rt-...", "status": "cancelled"}
            },
            {
                "method": "POST", "path": "/control/halt",
                "description": "거래 정지(킬스위치 작동). 활성 중엔 전략·수동 주문 전부 거부. 누구나 호출 가능.",
                "body": {"reason": "사유 (선택)"}
            },
            {
                "method": "POST", "path": "/control/resume",
                "description": "거래 재개(킬스위치 해제). 바디 불필요. 운영 원칙(2026-12-21): 활성은 누구나, 해제는 오너 판단으로만 — 에이전트는 호출하지 않는다.",
                "body": null
            },
            {
                "method": "POST", "path": "/control/backfill",
                "description": "일봉 백필 실행 (조회 전용).",
                "body": {"years": 5}
            },
            {
                "method": "GET", "path": "/api/watch",
                "description": "판단 이벤트 롱폴 watch — 기본값은 signal.*(파생 신호·런타임 부팅·WS 이상·live 부트 그라운딩 signal.live_grounded)·fill.recorded·halt/resume만 전달한다. 생명주기 소음(order.status_changed 등)은 types=로 명시할 때만. 시간 조건(주문 정체·틱 정지)은 서버가 평가해 signal.*로 승격하므로 너는 반응만 하면 된다. 필터는 페이지네이션보다 먼저 적용되므로 last_id는 소음과 무관하게 항상 전진한다.",
                "params": {
                    "since": "마지막으로 받은 event id (첫 호출은 0으로 시작해 last_id를 저장)",
                    "timeout": "대기 초 (기본 30, 상한 60)",
                    "types": "선택 — 쉼표로 구분된 event_type 필터, 접두사 허용 (예: 'signal.' 는 신호 전체, 'order' 는 주문 계열 전부)"
                },
                "response": {"events": [{"id": 1, "event_type": "...", "subject": "...", "payload": {}, "occurred_at": "..."}], "last_id": 1, "realm": "real", "timed_out": false},
                "cursor_contract": "이벤트 스트림은 realm(저장 영역)별로 존재한다 — 응답의 realm을 last_id와 함께 저장하고, realm이 바뀌면(모드 전환) since=0으로 재부트스트랩한다. 옛 커서를 새 realm에 그대로 쓰면 영원히 빈 대기가 된다."
            },
            {
                "method": "GET", "path": "/strategies",
                "description": "등록된 전략 목록."
            }
        ]
    }))
}

/// Machine-readable snapshot for internal agents (hermes) — the status page's
/// data as JSON. WS liveness is raw epoch ms (agents compute ages themselves,
/// unlike the humanized page). Reachable only from the docker internal
/// network by deployment (loopback binding + user network, no host exposure).
async fn api_status(State(state): State<SharedState>) -> Json<serde_json::Value> {
    let positions = state.repository.positions().await.unwrap_or_default();
    let orders = state.repository.recent_orders(20).await.unwrap_or_default();
    let fills = state.repository.recent_fills(20).await.unwrap_or_default();
    Json(json!({
        "trading_mode": state.trading_mode,
        "broker": state.broker,
        "realm": state.realm,
        "cash": state.repository.state_get("account_cash").await.ok().flatten(),
        "account": state
            .repository
            .state_get("account_positions")
            .await
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok()),
        "strategy": state.strategy_label,
        "kill_switch": state.risk.kill_switch_active(),
        "kill_reason": state.risk.kill_reason(),
        "uptime_seconds": state.started.elapsed().as_secs(),
        "ws": state.ws.as_ref().map(|ws| json!({
            "connected": ws.connected(),
            "last_message_at": ws.last_message_at(),
            "last_tick_at": ws.last_tick_at(),
        })),
        "positions": positions.iter().map(|p| json!({
            "symbol": p.symbol,
            "quantity": p.quantity.to_string(),
            "average_price": p.average_price.to_string(),
        })).collect::<Vec<_>>(),
        "orders": orders.iter().map(|o| json!({
            "client_order_id": o.client_order_id,
            "symbol": o.symbol,
            "mode": o.mode,
            "side": o.side,
            "quantity": o.quantity.to_string(),
            "status": o.status,
            "created_at": o.created_at.to_rfc3339(),
        })).collect::<Vec<_>>(),
        "fills": fills.iter().map(|f| json!({
            "client_order_id": f.client_order_id,
            "symbol": f.symbol,
            "side": f.side,
            "quantity": f.quantity.to_string(),
            "price": f.price.to_string(),
            "executed_at": f.executed_at.to_rfc3339(),
        })).collect::<Vec<_>>(),
        "jobs": {
            "backfill": state.backfill.lock().expect("backfill status lock").label(),
            "backtest": state.backtest.lock().expect("backtest status lock").label(),
            "screener": state.screen.lock().expect("screener status lock").label(),
            "optimize": state.optimize.lock().expect("optimize status lock").label(),
        },
    }))
}

async fn page_data(state: &SharedState) -> crate::runtime::web::StatusPageData {
    crate::runtime::web::StatusPageData {
        trading_mode: state.trading_mode.clone(),
        broker: state.broker.clone(),
        database_path: state.database_path.clone(),
        kill_switch: state.risk.kill_switch_active(),
        kill_reason: state.risk.kill_reason(),
        now_utc: Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        positions: state.repository.positions().await.unwrap_or_default(),
        latest_prices: state
            .repository
            .latest_quotes()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(symbol, price)| (symbol.to_string(), price))
            .collect(),
        orders: state.repository.recent_orders(50).await.unwrap_or_default(),
        fills: state.repository.recent_fills(50).await.unwrap_or_default(),
        audit: state.repository.recent_audit(50).await.unwrap_or_default(),
        candle_dates: state
            .repository
            .latest_candle_dates()
            .await
            .unwrap_or_default(),
        sparklines: {
            let watch = state
                .repository
                .watchlist()
                .await
                .unwrap_or_else(|_| state.watchlist.clone());
            let mut series = Vec::with_capacity(watch.len());
            for symbol in &watch {
                let prices = state
                    .repository
                    .quote_history(symbol, 60)
                    .await
                    .unwrap_or_default();
                series.push((
                    symbol.as_str().to_string(),
                    prices
                        .iter()
                        .map(|price| price.mantissa() as i64)
                        .collect::<Vec<_>>(),
                ));
            }
            series
        },
        strategy_label: state.strategy_label.clone(),
        uptime_seconds: state.started.elapsed().as_secs(),
        suggestions: state
            .repository
            .strategy_suggestions()
            .await
            .unwrap_or_default(),
        strategies: crate::strategy_registry::registry()
            .into_iter()
            .map(|spec| {
                (
                    spec.key.to_string(),
                    spec.name.to_string(),
                    spec.description.to_string(),
                    spec.params.to_string(),
                    spec.generated,
                )
            })
            .collect(),
        backfill: state.backfill.lock().expect("backfill status lock").clone(),
        backtest: state.backtest.lock().expect("backtest status lock").clone(),
        screen: state.screen.lock().expect("screen status lock").clone(),
        optimize: state.optimize.lock().expect("optimize status lock").clone(),
        ws_connected: state.ws.as_ref().map(|ws| ws.connected()),
        ws_last_message: state
            .ws
            .as_ref()
            .and_then(|ws| ws.last_message_at())
            .map(relative_age),
        ws_last_tick: state
            .ws
            .as_ref()
            .and_then(|ws| ws.last_tick_at())
            .map(relative_age),
    }
}

/// "12초 전" style age — wall-clock recency is what a human glances at.
fn relative_age(at_ms: i64) -> String {
    let secs = ((chrono::Utc::now().timestamp_millis() - at_ms) / 1000).max(0);
    if secs < 90 {
        format!("{secs}초 전")
    } else if secs < 3600 {
        format!("{}분 전", secs / 60)
    } else {
        format!("{}시간 전", secs / 3600)
    }
}

async fn strategies() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "strategies": crate::strategy_registry::registry()
            .into_iter()
            .map(|spec| serde_json::json!({
                "key": spec.key,
                "name": spec.name,
                "description": spec.description,
                "params": spec.params,
            }))
            .collect::<Vec<_>>(),
    }))
}

/// Per-symbol view: name, latest price, a daily-close chart from candles,
/// and recent bars. Unknown (unparseable) codes 404.
async fn symbol_page(
    State(state): State<SharedState>,
    axum::extract::Path(code): axum::extract::Path<String>,
) -> Result<Html<String>, StatusCode> {
    let symbol = Symbol::parse(code).map_err(|_| StatusCode::NOT_FOUND)?;
    let candles = state
        .repository
        .daily_candles(&symbol, crate::marketdata::Timeframe::Day)
        .await
        .unwrap_or_default();
    let latest = state
        .repository
        .latest_quotes()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|(quote_symbol, _)| quote_symbol == &symbol)
        .map(|(_, price)| price);
    Ok(Html(crate::runtime::web::render_symbol_page(
        &symbol, &candles, latest,
    )))
}

async fn overview_page(State(state): State<SharedState>) -> Html<String> {
    let data = page_data(&state).await;
    Html(crate::runtime::web::render_overview(&data))
}

async fn positions_page(State(state): State<SharedState>) -> Html<String> {
    let data = page_data(&state).await;
    Html(crate::runtime::web::render_positions_page(&data))
}

async fn lab_page(State(state): State<SharedState>) -> Html<String> {
    let data = page_data(&state).await;
    Html(crate::runtime::web::render_lab_page(&data))
}

async fn data_page(State(state): State<SharedState>) -> Html<String> {
    let data = page_data(&state).await;
    Html(crate::runtime::web::render_data_page(&data))
}

async fn audit_page(State(state): State<SharedState>) -> Html<String> {
    let data = page_data(&state).await;
    Html(crate::runtime::web::render_audit_page(&data))
}

#[derive(Debug, Deserialize)]
pub struct OptimizeCommand {
    pub strategy: String,
    pub symbols: Option<Vec<String>>,
    pub years: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct BacktestCommand {
    pub strategy: String,
    pub symbols: Option<Vec<String>>,
    pub years: Option<i64>,
    /// Optional BacktestConfig overrides (백테스트 설정 UI).
    pub config: Option<BacktestConfigOverrides>,
}

#[derive(Debug, Deserialize)]
pub struct BacktestConfigOverrides {
    pub initial_cash: Option<i64>,
    /// Percent, e.g. 0.015 means 0.015% — converted to a rate.
    pub commission_pct: Option<rust_decimal::Decimal>,
    pub tax_pct: Option<rust_decimal::Decimal>,
    pub history_capacity: Option<usize>,
}

impl BacktestConfigOverrides {
    /// Apply with range validation; a violation refuses the request.
    fn apply(
        &self,
        mut config: crate::backtest::BacktestConfig,
    ) -> Result<crate::backtest::BacktestConfig, &'static str> {
        use rust_decimal::Decimal;
        let hundred = Decimal::from(100);
        if let Some(cash) = self.initial_cash {
            if !(1_000_000..=100_000_000_000).contains(&cash) {
                return Err("initial_cash out of range (1,000,000 .. 100,000,000,000)");
            }
            config.initial_cash = Decimal::from(cash);
        }
        if let Some(pct) = self.commission_pct {
            if !(Decimal::ZERO..=Decimal::from(1)).contains(&pct) {
                return Err("commission_pct out of range (0 .. 1)");
            }
            config.commission_rate = pct / hundred;
        }
        if let Some(pct) = self.tax_pct {
            if !(Decimal::ZERO..=Decimal::from(1)).contains(&pct) {
                return Err("tax_pct out of range (0 .. 1)");
            }
            config.tax_rate = pct / hundred;
        }
        if let Some(capacity) = self.history_capacity {
            if !(2..=1000).contains(&capacity) {
                return Err("history_capacity out of range (2 .. 1000)");
            }
            config.history_capacity = capacity;
        }
        Ok(config)
    }
}

/// Kick off a background backtest over stored candles. Offline by
/// construction (mock broker + candles); concurrent runs refused (409).
async fn control_backtest(
    State(state): State<SharedState>,
    Json(command): Json<BacktestCommand>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let years = command.years.filter(|y| (1..=30).contains(y)).unwrap_or(5);
    if crate::strategy_registry::find(&command.strategy).is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let symbols: Vec<Symbol> = match command.symbols {
        Some(list) if !list.is_empty() => list
            .into_iter()
            .map(Symbol::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
        _ => state
            .repository
            .watchlist()
            .await
            .ok()
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| state.watchlist.clone()),
    };
    {
        let status = state.backtest.lock().expect("backtest status lock");
        if matches!(&*status, BackfillStatus::Running) {
            return Err(StatusCode::CONFLICT);
        }
    }
    let config = match &command.config {
        Some(overrides) => overrides
            .apply(crate::backtest::BacktestConfig::default())
            .map_err(|reason| {
                let at = Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();
                *state.backtest.lock().expect("backtest status lock") = BackfillStatus::Failed {
                    at,
                    reason: reason.to_string(),
                };
                StatusCode::BAD_REQUEST
            })?,
        None => crate::backtest::BacktestConfig::default(),
    };
    state
        .repository
        .record_event(
            "control.backtest",
            "operator",
            &json!({ "action": "start", "strategy": command.strategy, "years": years, "source": "web" }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    crate::runtime::backtest_runner::spawn_backtest(
        state.repository.clone(),
        state.candle_source.clone(),
        command.strategy,
        symbols,
        years,
        config,
        Arc::clone(&state.backtest),
    );
    Ok(Json(json!({ "ok": true, "status": "running" })))
}

async fn watchlist_page(State(state): State<SharedState>) -> Html<String> {
    let mut data = page_data(&state).await;
    data.strategies = Vec::new(); // not shown on this screen
    Html(crate::runtime::web::render_watchlist_page(&data))
}

/// Liquidity screener: KIS 거래금액순 상위로 워치리스트를 갱신한다.
/// 위험 종목(투자위험/관리/정리매매/불성실/거래정지/SPAC)은 요청 자체가 제외.
async fn control_screener(
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Some(credentials) = state.backfill_creds.clone() else {
        return Err(StatusCode::PRECONDITION_FAILED);
    };
    {
        let status = state.screen.lock().expect("screen status lock");
        if matches!(&*status, BackfillStatus::Running) {
            return Err(StatusCode::CONFLICT);
        }
    }
    let repository = state.repository.clone();
    let status = Arc::clone(&state.screen);
    *status.lock().expect("screen status lock") = BackfillStatus::Running;
    tokio::spawn(async move {
        let at = Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();
        let result = run_screen(&credentials, &repository, 20).await;
        let (next, payload) = match result {
            Ok(summary) => (
                BackfillStatus::Done {
                    at,
                    summary: summary.clone(),
                },
                serde_json::json!({"outcome": "done", "summary": summary}),
            ),
            Err(reason) => (
                BackfillStatus::Failed {
                    at,
                    reason: reason.clone(),
                },
                serde_json::json!({"outcome": "failed", "reason": reason}),
            ),
        };
        let _ = repository
            .record_event("control.screener", "operator", &payload)
            .await;
        *status.lock().expect("screen status lock") = next;
    });
    Ok(Json(json!({ "ok": true, "status": "running" })))
}

/// One screening pass — read-only on the venue (ranking quotation only).
async fn run_screen(
    credentials: &crate::runtime::backfill::BackfillCredentials,
    repository: &Repository,
    top: usize,
) -> Result<String, String> {
    let base_url = credentials
        .base_url_override
        .clone()
        .unwrap_or_else(|| crate::kis::auth::kis_base_url(&credentials.environment).to_string());
    let http = reqwest::Client::new();
    let auth = crate::kis::auth::KisAuth::new(
        base_url.clone(),
        credentials.app_key.clone(),
        credentials.app_secret.clone(),
        http.clone(),
    );
    let rest = crate::kis::rest::KisRestClient::new(
        auth,
        &credentials.account,
        &credentials.environment,
        base_url,
        http,
        "screener",
    )
    .map_err(|error| format!("클라이언트 구성 실패: {error}"))?;
    let ranked = crate::kis::screener::volume_rank_top(&rest, top).await?;

    let current = repository.watchlist().await.map_err(|e| e.to_string())?;
    let mut dropped = 0usize;
    for symbol in &current {
        if !ranked.iter().any(|r| r.code == symbol.as_str())
            && repository
                .remove_from_watchlist(symbol)
                .await
                .unwrap_or(false)
        {
            dropped += 1;
        }
    }
    let mut added = 0usize;
    for entry in &ranked {
        if let Ok(symbol) = Symbol::parse(entry.code.clone()) {
            if repository
                .add_to_watchlist(&symbol, "screener")
                .await
                .unwrap_or(false)
            {
                added += 1;
            }
        }
    }
    let total = repository
        .watchlist()
        .await
        .map_err(|e| e.to_string())?
        .len();
    Ok(format!(
        "거래금액순 상위 {top}종목 — 신규 {added}, 제외 {dropped}, 총 {total}종목 (위험종목은 조회 단계에서 제외)"
    ))
}

/// Parameter walk-forward search: background run over stored candles
/// (offline — no venue contact); the winner is persisted as the strategy's
/// suggested default and shown in the strategy table.
async fn control_optimize(
    State(state): State<SharedState>,
    Json(command): Json<OptimizeCommand>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let years = command.years.filter(|y| (1..=30).contains(y)).unwrap_or(5);
    if crate::strategy_registry::find(&command.strategy).is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let symbols: Vec<Symbol> = match command.symbols {
        Some(list) if !list.is_empty() => list
            .into_iter()
            .map(Symbol::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
        _ => state
            .repository
            .watchlist()
            .await
            .ok()
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| state.watchlist.clone()),
    };
    {
        let status = state.optimize.lock().expect("optimize status lock");
        if matches!(&*status, BackfillStatus::Running) {
            return Err(StatusCode::CONFLICT);
        }
    }
    state
        .repository
        .record_event(
            "control.optimize",
            "operator",
            &json!({ "action": "start", "strategy": command.strategy, "years": years }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    crate::runtime::optimize_runner::spawn_optimize(
        state.repository.clone(),
        state.candle_source.clone(),
        command.strategy,
        symbols,
        years,
        Arc::clone(&state.optimize),
    );
    Ok(Json(json!({ "ok": true, "status": "running" })))
}

#[derive(Debug, Deserialize)]
pub struct WatchlistCommand {
    /// "add" | "remove"
    pub action: String,
    pub symbol: String,
}

/// Edit the persistent watchlist. Same interface for humans and the
/// screener: every change is audited with its source.
async fn control_watchlist(
    State(state): State<SharedState>,
    Json(command): Json<WatchlistCommand>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let symbol = Symbol::parse(command.symbol.trim()).map_err(|_| StatusCode::BAD_REQUEST)?;
    let source = "web";
    let changed = match command.action.as_str() {
        "add" => state.repository.add_to_watchlist(&symbol, source).await,
        "remove" => state.repository.remove_from_watchlist(&symbol).await,
        _ => return Err(StatusCode::BAD_REQUEST),
    }
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state
        .repository
        .record_event(
            "control.watchlist",
            "operator",
            &json!({ "action": command.action, "symbol": symbol.as_str(),
                     "changed": changed, "source": source }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "ok": true, "changed": changed })))
}

#[derive(Debug, Deserialize)]
pub struct GenerateStrategyCommand {
    pub description: String,
}

/// Natural-language strategy generation: GLM writes the Rust file, the
/// compile gate decides whether it lands. Restarts activate successes.
async fn control_generate_strategy(
    State(state): State<SharedState>,
    Json(command): Json<GenerateStrategyCommand>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let description: String = command.description.trim().chars().take(2000).collect();
    if description.chars().count() < 6 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Ok(api_key) = std::env::var("GLM_API_KEY") else {
        return Err(StatusCode::PRECONDITION_FAILED); // 412: key not injected
    };
    let base_url = std::env::var("GLM_BASE_URL")
        .unwrap_or_else(|_| "https://open.bigmodel.cn/api/paas/v4".to_string());
    let model = std::env::var("GLM_MODEL").unwrap_or_else(|_| "glm-4-flash".to_string());
    let client = crate::analysis::GlmClient::new(api_key, base_url, model, reqwest::Client::new());

    let outcome = crate::runtime::strategy_codegen::generate_code(&client, &description).await;
    let result = match outcome {
        Ok(code) => match crate::runtime::strategy_codegen::write_and_compile_gate(&code) {
            Ok(()) => serde_json::json!({
                "ok": true,
                "code": code,
                "note": "컴파일 게이트 통과 — 프로세스 재시작 후 실험실에서 활성화됩니다 (미검증·생성 표시)"
            }),
            Err(compile_error) => {
                serde_json::json!({ "ok": false, "code": code, "error": compile_error })
            }
        },
        Err(error) => serde_json::json!({ "ok": false, "error": error }),
    };
    let _ = state
        .repository
        .record_event(
            "control.generate_strategy",
            "operator",
            &serde_json::json!({
                "ok": result["ok"],
                "description": description,
            }),
        )
        .await;
    Ok(Json(result))
}

#[derive(serde::Deserialize)]
struct ManualOrderCommand {
    symbol: String,
    /// "buy" | "sell"
    side: String,
    quantity: i64,
    /// "limit" | "market" — market orders carry no limit_price.
    order_type: Option<String>,
    limit_price: Option<String>,
}

/// Hermes-initiated order: same risk gates (kill switch, notional, quantity,
/// gross exposure, daily loss) and the same order/fill/position persistence
/// as the strategy loop. Reachable only inside the docker internal network
/// (owner verdict 2026-12-20 — network trust boundary).
async fn control_order(
    State(state): State<SharedState>,
    Json(command): Json<ManualOrderCommand>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let refuse =
        |status: StatusCode, reason: &str| (status, Json(serde_json::json!({ "error": reason })));
    let symbol = Symbol::parse(command.symbol.clone())
        .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad symbol"))?;
    let side = match command.side.as_str() {
        "buy" => crate::types::OrderSide::Buy,
        "sell" => crate::types::OrderSide::Sell,
        _ => {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "side must be buy|sell",
            ))
        }
    };
    if command.quantity <= 0 {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "quantity must be positive",
        ));
    }
    let order_type = match command.order_type.as_deref().unwrap_or("limit") {
        "limit" => crate::types::OrderType::Limit,
        "market" => crate::types::OrderType::Market,
        _ => {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "order_type must be limit|market",
            ))
        }
    };
    let limit_price = match (&command.limit_price, order_type) {
        (Some(raw), _) => Some(
            rust_decimal::Decimal::from_str_exact(raw)
                .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad limit_price"))?,
        ),
        (None, crate::types::OrderType::Limit) => {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "limit order needs limit_price",
            ))
        }
        (None, _) => None,
    };
    let Some(loop_) = state.order_loop.clone() else {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "no trading loop assembled",
        ));
    };
    let intent = crate::strategy::OrderIntent {
        symbol,
        side,
        order_type,
        quantity: command.quantity,
        limit_price,
    };
    let result = loop_.lock().await.submit_manual(intent, "hermes").await;
    let _ = state
        .repository
        .record_event(
            "control.order",
            "hermes",
            &serde_json::json!({
                "symbol": command.symbol,
                "side": command.side,
                "quantity": command.quantity,
                "outcome": match &result {
                    Ok(value) => value.clone(),
                    Err(reason) => serde_json::json!({ "rejected": reason }),
                },
            }),
        )
        .await;
    match result {
        Ok(value) => Ok(Json(value)),
        Err(reason) => Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, &reason)),
    }
}

#[derive(serde::Deserialize)]
struct ManualCancelCommand {
    client_order_id: String,
}

/// Hermes-initiated cancel of one open order. State-machine gated
/// (Submitted/PartiallyFilled only); the attempt is audited either way.
async fn control_cancel(
    State(state): State<SharedState>,
    Json(command): Json<ManualCancelCommand>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(loop_) = state.order_loop.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "no trading loop assembled" })),
        ));
    };
    let result = loop_
        .lock()
        .await
        .cancel_manual(&command.client_order_id, "hermes")
        .await;
    let _ = state
        .repository
        .record_event(
            "control.cancel",
            "hermes",
            &serde_json::json!({
                "client_order_id": command.client_order_id,
                "outcome": match &result {
                    Ok(value) => value.clone(),
                    Err(reason) => serde_json::json!({ "rejected": reason }),
                },
            }),
        )
        .await;
    match result {
        Ok(value) => Ok(Json(value)),
        Err(reason) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "error": reason })),
        )),
    }
}

/// Halt trading (kill switch ON) — anyone may call. Idempotent.
async fn control_halt(
    State(state): State<SharedState>,
    body: Option<Json<HaltCommand>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let reason = body
        .and_then(|Json(command)| command.reason)
        .unwrap_or_else(|| "manual halt".to_string());
    state.risk.activate_kill_switch(reason.clone());
    state
        .repository
        .record_event(
            "control.halt",
            "operator",
            &json!({ "reason": reason, "source": "web" }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "ok": true,
        "halted": true,
        "reason": state.risk.kill_reason(),
    })))
}

/// Resume trading (kill switch OFF). Idempotent.
async fn control_resume(
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state.risk.deactivate_kill_switch();
    state
        .repository
        .record_event(
            "control.resume",
            "operator",
            &json!({ "resumed": true, "source": "web" }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "ok": true, "halted": false })))
}

#[derive(serde::Deserialize)]
struct HaltCommand {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BackfillCommand {
    pub years: Option<i64>,
}

/// Kick off a background daily-bar backfill. Read-only on the venue and
/// idempotent on storage; the only hazard is concurrent runs, so a request
/// while Running is refused (409). Shares the kill-switch control posture:
/// loopback-only by deployment, every action audited.
async fn control_backfill(
    State(state): State<SharedState>,
    Json(command): Json<BackfillCommand>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let years = command
        .years
        .filter(|years| (1..=50).contains(years))
        .unwrap_or(5);
    let Some(credentials) = state.backfill_creds.clone() else {
        let at = Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();
        *state.backfill.lock().expect("backfill status lock") = BackfillStatus::Failed {
            at,
            reason: "KIS 자격증명이 이 프로세스에 없음 (KIS_APP_KEY/KIS_APP_SECRET)".to_string(),
        };
        return Err(StatusCode::BAD_REQUEST);
    };
    {
        let status = state.backfill.lock().expect("backfill status lock");
        if matches!(&*status, BackfillStatus::Running) {
            return Err(StatusCode::CONFLICT);
        }
    }
    state
        .repository
        .record_event(
            "control.backfill",
            "operator",
            &json!({ "action": "start", "years": years, "source": "web" }),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    spawn_backfill(
        credentials,
        state.repository.clone(),
        state.watchlist.clone(),
        years,
        Arc::clone(&state.backfill),
    );
    Ok(Json(
        json!({ "ok": true, "status": "running", "years": years }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::TimeZone;
    use tower::ServiceExt;

    async fn state(tmp: &std::path::Path) -> AppState {
        let repository = Repository::open(tmp.join("server.db").to_str().unwrap(), Some("test"))
            .await
            .unwrap();
        AppState {
            trading_mode: "paper".into(),
            broker: "MockBroker".into(),
            realm: "test".into(),
            database_path: tmp.join("server.db").display().to_string(),
            risk: Arc::new(RiskManager::new(crate::risk::RiskLimits {
                max_order_notional: rust_decimal::Decimal::from(1_000_000),
                max_position_quantity: 10,
                max_gross_exposure: rust_decimal::Decimal::from(10_000_000),
                daily_loss_limit: rust_decimal::Decimal::from(100_000),
                stale_quote_max_age: chrono::TimeDelta::seconds(30),
                stale_history_max_age: chrono::TimeDelta::days(5),
            })),
            repository: repository.clone(),
            started: Instant::now(),
            backfill: Arc::new(std::sync::Mutex::new(BackfillStatus::Idle)),
            backfill_creds: None,
            watchlist: vec![Symbol::parse("005930").unwrap()],
            strategy_label: "EntryPriceStrategy v1".into(),
            backtest: Arc::new(std::sync::Mutex::new(BackfillStatus::Idle)),
            screen: Arc::new(std::sync::Mutex::new(BackfillStatus::Idle)),
            optimize: Arc::new(std::sync::Mutex::new(BackfillStatus::Idle)),
            candle_source: repository.clone(),
            ws: None,
            order_loop: None,
        }
    }

    async fn body_text(body: Body) -> String {
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// /control/order without a trading loop refuses explicitly (503) —
    /// never a silent no-op.
    #[tokio::test]
    async fn order_endpoint_refuses_without_trading_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let request = Request::post("/control/order")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"symbol": "005930", "side": "buy", "quantity": 1,
                                   "limit_price": "1000"})
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(
            body["error"],
            serde_json::json!("no trading loop assembled")
        );
    }

    /// /control/order through a real (paper) loop: buy 2 at a quoted price
    /// fills via the mock broker, lands in orders/fills, and the attempt is
    /// audited — the hermes trading path end-to-end.
    #[tokio::test]
    async fn order_endpoint_paper_fills_and_audits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut raw = state(tmp.path()).await;
        // The page-state risk window is 30s; the priming quote carries a
        // fixed (old) timestamp — relax staleness so the gate sees it.
        raw.risk = std::sync::Arc::new(crate::risk::RiskManager::with_clock(
            crate::risk::RiskLimits {
                max_order_notional: rust_decimal::Decimal::from(10_000_000),
                max_position_quantity: 50,
                max_gross_exposure: rust_decimal::Decimal::from(30_000_000),
                daily_loss_limit: rust_decimal::Decimal::from(500_000),
                stale_quote_max_age: chrono::TimeDelta::weeks(100),
                stale_history_max_age: chrono::TimeDelta::days(5),
            },
            chrono::Utc::now,
        ));
        // Build the same loop realtime.rs tests use: seeded source + paper
        // broker, then prime a live quote through the risk gate's map.
        let repository = Repository::open(tmp.path().join("loop.db").to_str().unwrap(), Some("test"))
            .await
            .unwrap();
        repository.migrate().await.unwrap();
        let source = Repository::open(tmp.path().join("loop.db").to_str().unwrap(), Some("test"))
            .await
            .unwrap();
        let symbol = Symbol::parse("005930").unwrap();
        source
            .upsert_candles(&[crate::marketdata::Bar {
                symbol: symbol.clone(),
                timeframe: crate::marketdata::Timeframe::Day,
                timestamp: chrono::Utc.with_ymd_and_hms(2026, 9, 1, 6, 30, 0).unwrap(),
                open: rust_decimal::Decimal::from(1_000),
                high: rust_decimal::Decimal::from(1_000),
                low: rust_decimal::Decimal::from(1_000),
                close: rust_decimal::Decimal::from(1_000),
                volume: 0,
            }])
            .await
            .unwrap();
        let mock = std::sync::Arc::new(crate::broker::mock::MockBroker::new());
        let mut loop_ = crate::runtime::realtime::RealtimeLoop::new(
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn crate::broker::Broker>,
            Some(mock),
            std::sync::Arc::clone(&raw.risk),
            repository,
            source,
            vec![symbol.clone()],
            "sma-cross",
            120,
            std::time::Duration::from_millis(0),
            std::time::Duration::ZERO,
            "paper-realtime",
        )
        .await;
        loop_
            .on_quote(crate::types::Quote {
                symbol: symbol.clone(),
                last_price: rust_decimal::Decimal::from(1_100),
                timestamp: chrono::Utc.with_ymd_and_hms(2026, 10, 2, 5, 1, 0).unwrap(),
            })
            .await;
        raw.order_loop = Some(std::sync::Arc::new(tokio::sync::Mutex::new(loop_)));

        let app = router(Arc::new(raw));
        let request = Request::post("/control/order")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"symbol": "005930", "side": "buy", "quantity": 2,
                                   "limit_price": "1200"})
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(body["status"], serde_json::json!("filled"));

        // The attempt is audited either way.
        let shared_state = state(tmp.path()).await; // reopen to read audit
        let events = shared_state
            .repository
            .recent_audit(50)
            .await
            .unwrap_or_default();
        assert!(
            events.iter().any(|e| e.event_type == "control.order"),
            "audit row for control.order"
        );
    }

    /// /api/watch long-poll: blocks until an audit event lands after the
    /// cursor (or the timeout), then returns it — the hermes watch loop.
    #[tokio::test]
    async fn watch_returns_event_once_landed() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        let app = router(Arc::clone(&shared));
        // Baseline event to establish a cursor.
        shared
            .repository
            .record_event("probe.baseline", "test", &serde_json::json!({}))
            .await
            .unwrap();
        let since = {
            let rows = shared.repository.audit_since(0, None).await.unwrap();
            rows.last().unwrap().id
        };

        // A late event while the watch is held must come back in the reply.
        let late = Arc::clone(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            late.repository
                .record_event(
                    "fill.recorded",
                    "005930",
                    &serde_json::json!({"price": "74000"}),
                )
                .await
                .unwrap();
        });

        let started = std::time::Instant::now();
        let response = app
            .oneshot(
                Request::get(format!("/api/watch?since={since}&timeout=10"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(
            body["events"][0]["event_type"], "fill.recorded",
            "got: {body}"
        );
        assert!(body["last_id"].as_i64().unwrap() > since);
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
    }

    /// Timeout with no events: empty list, cursor unchanged.
    #[tokio::test]
    async fn watch_timeout_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        let app = router(Arc::clone(&shared));
        shared
            .repository
            .record_event("probe.baseline", "test", &serde_json::json!({}))
            .await
            .unwrap();
        let since = shared
            .repository
            .audit_since(0, None)
            .await
            .unwrap()
            .last()
            .unwrap()
            .id;

        let started = std::time::Instant::now();
        let response = app
            .oneshot(
                Request::get(format!("/api/watch?since={since}&timeout=1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 0);
        assert_eq!(body["last_id"].as_i64().unwrap(), since);
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
    }

    /// /api/status — machine-readable snapshot for internal agents (hermes):
    /// /api/status — machine-readable snapshot for internal agents (hermes):
    /// mode, broker, kill switch, WS liveness (raw epoch ms, not humanized),
    /// positions, recent orders/fills, and job states.
    #[tokio::test]
    async fn api_status_serves_machine_readable_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let response = app
            .oneshot(Request::get("/api/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let status: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(status["trading_mode"], serde_json::json!("paper"));
        assert_eq!(status["broker"], serde_json::json!("MockBroker"));
        assert_eq!(status["realm"], serde_json::json!("test"));
        assert_eq!(status["cash"], serde_json::json!(null)); // set by live grounding
        assert_eq!(status["account"], serde_json::json!(null)); // whole-account snapshot, live only
        assert_eq!(status["kill_switch"], serde_json::json!(false));
        assert_eq!(status["kill_reason"], serde_json::json!(null));
        assert_eq!(status["ws"], serde_json::json!(null)); // no WS in paper tests
        assert_eq!(status["positions"], serde_json::json!([]));
        assert_eq!(status["orders"], serde_json::json!([]));
        assert_eq!(status["fills"], serde_json::json!([]));
        assert_eq!(status["jobs"]["backfill"], serde_json::json!("idle"));
    }

    #[tokio::test]
    async fn halt_resume_toggle_health_page_and_audit() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));

        // Initial state: off.
        let response = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let health: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(health["kill_switch"], serde_json::json!(false));

        // Halt: no polarity to get wrong.
        let request = Request::post("/control/halt")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"reason": "integration test"}).to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(result["halted"], serde_json::json!(true));
        assert_eq!(result["reason"], serde_json::json!("integration test"));

        // Health reflects it.
        let response = app
            .clone()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let health: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(health["kill_switch"], serde_json::json!(true));

        // Page shows the badge with the reason.
        let response = app
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let page = body_text(response.into_body()).await;
        assert!(page.contains("KILL ·"));
        assert!(page.contains("integration test"));

        // The action is audited.
        let shared_state = state(tmp.path()).await;
        let events = shared_state
            .repository
            .recent_audit(50)
            .await
            .unwrap_or_default();
        assert!(events.iter().any(|e| e.event_type == "control.halt"));

        // Resume — empty body, nothing to flip.
        let request = Request::post("/control/resume")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let result: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        assert_eq!(result["halted"], serde_json::json!(false));
        let shared_state = state(tmp.path()).await;
        let events = shared_state
            .repository
            .recent_audit(50)
            .await
            .unwrap_or_default();
        assert!(events.iter().any(|e| e.event_type == "control.resume"));
    }

    #[tokio::test]
    async fn unknown_routes_404() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let response = app
            .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    async fn backfill_post(app: axum::Router, years: i64) -> (axum::http::StatusCode, String) {
        let response = app
            .oneshot(
                Request::post("/control/backfill")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "years": years }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let code = response.status();
        (code, body_text(response.into_body()).await)
    }

    async fn wait_settled(status: &Arc<std::sync::Mutex<BackfillStatus>>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let settled = !matches!(
                *status.lock().unwrap(),
                BackfillStatus::Running | BackfillStatus::Idle
            );
            if settled {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "backfill never settled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// No credentials in the process -> 400 and a page-visible failure state.
    #[tokio::test]
    async fn backfill_without_credentials_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let (code, _) = backfill_post(app, 5).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }

    /// A run in progress refuses concurrent runs; a failing venue settles
    /// into a page-visible Failed state with an audit trail.
    #[tokio::test]
    async fn backfill_duplicate_refused_and_failure_settles() {
        let tmp = tempfile::tempdir().unwrap();
        let mut raw = state(tmp.path()).await;
        // Dead local port: fails offline, fast.
        raw.backfill_creds = Some(BackfillCredentials {
            environment: "real".into(),
            app_key: "k".into(),
            app_secret: "s".into(),
            account: "12345678-01".into(),
            base_url_override: Some("http://127.0.0.1:9".into()),
            token_store_path: None,
        });
        let shared: SharedState = Arc::new(raw);
        let app = router(Arc::clone(&shared));
        let viewer = app.clone();

        let (first, _) = backfill_post(app.clone(), 1).await;
        assert_eq!(first, StatusCode::OK); // accepted, running
        let (second, _) = backfill_post(app, 1).await;
        assert_eq!(second, StatusCode::CONFLICT); // duplicate refused

        wait_settled(&shared.backfill).await;
        assert!(matches!(
            *shared.backfill.lock().unwrap(),
            BackfillStatus::Failed { .. }
        ));

        // The data screen shows the backfill failure.
        let response = viewer
            .oneshot(Request::get("/data").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let page = body_text(response.into_body()).await;
        assert!(page.contains("일봉"), "data screen missing: {page}");
        assert!(page.contains("실패"), "failure state not visible: {page}");

        let events = shared.repository.recent_audit(10).await.unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "control.backfill"));
    }

    #[tokio::test]
    async fn strategies_endpoint_and_page_section() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));

        let response = app
            .clone()
            .oneshot(Request::get("/strategies").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_text(response.into_body()).await;
        assert!(body.contains("sma-cross"));
        assert!(body.contains("momentum-rotation"));

        let response = app
            .oneshot(Request::get("/lab").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let page = body_text(response.into_body()).await;
        assert!(page.contains("전략 목록"));
        assert!(page.contains("MACD 교차"));
    }

    /// Backtest control: seeded candles -> background run settles Done with
    /// the metrics summary; bad keys/symbols are refused.
    #[tokio::test]
    async fn backtest_control_runs_over_seeded_candles() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        // Seed 80 rising bars — enough history (min 60) for sma-cross.
        let mut seeded = Vec::new();
        for i in 0..80i64 {
            let day =
                chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap() + chrono::Duration::days(i);
            let ts = chrono::Utc.from_utc_datetime(&day.and_hms_opt(6, 30, 0).unwrap());
            let price = rust_decimal::Decimal::from(80_000 + i * 50);
            seeded.push(crate::marketdata::bar(
                &Symbol::parse("005930").unwrap(),
                ts,
                price,
                price,
                price,
                price,
                1_000,
            ));
        }
        let repository = shared.repository.clone();
        repository.migrate().await.unwrap();
        repository.upsert_candles(&seeded).await.unwrap();

        let app = router(Arc::clone(&shared));
        let post = |body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::post("/control/backtest")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        // Unknown strategy -> 404; bad symbol -> 400.
        let response = post(serde_json::json!({"strategy": "ghost"}).to_string()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response =
            post(serde_json::json!({"strategy": "sma-cross", "symbols": ["nope"]}).to_string())
                .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Valid run accepted.
        let response =
            post(serde_json::json!({"strategy": "sma-cross", "years": 1}).to_string()).await;
        assert_eq!(response.status(), StatusCode::OK);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let settled = !matches!(
                *shared.backtest.lock().unwrap(),
                BackfillStatus::Running | BackfillStatus::Idle
            );
            if settled {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "backtest never settled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        match &*shared.backtest.lock().unwrap() {
            BackfillStatus::Done { summary, .. } => {
                assert!(summary.contains("수익률"), "got: {summary}");
                assert!(summary.contains("MDD"), "got: {summary}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        let events = shared.repository.recent_audit(10).await.unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "control.backtest"));
    }

    /// BacktestConfig overrides: valid values change the run config,
    /// out-of-range values are refused with 400.
    #[tokio::test]
    async fn backtest_config_overrides_apply_and_validate() {
        use crate::backtest::BacktestConfig;
        use rust_decimal::Decimal;

        let defaults = BacktestConfig::default();
        let applied = BacktestConfigOverrides {
            initial_cash: Some(50_000_000),
            commission_pct: Some(Decimal::from_str_exact("0.02").unwrap()),
            tax_pct: Some(Decimal::ZERO), // ETF-style: no tax
            history_capacity: Some(30),
        }
        .apply(defaults)
        .unwrap();
        assert_eq!(applied.initial_cash, Decimal::from(50_000_000));
        assert_eq!(
            applied.commission_rate,
            Decimal::from_str_exact("0.0002").unwrap()
        );
        assert_eq!(applied.tax_rate, Decimal::ZERO);
        assert_eq!(applied.history_capacity, 30);

        assert!(
            BacktestConfigOverrides {
                initial_cash: Some(-1),
                commission_pct: None,
                tax_pct: None,
                history_capacity: None,
            }
            .apply(BacktestConfig::default())
            .is_err(),
            "negative cash must be refused"
        );
    }

    #[tokio::test]
    async fn symbol_page_renders_and_404s() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        let repository = shared.repository.clone();
        repository.migrate().await.unwrap();
        let symbol = Symbol::parse("005930").unwrap();
        let mut seeded = Vec::new();
        for i in 0..30i64 {
            let day =
                chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + chrono::Duration::days(i);
            let ts = chrono::Utc.from_utc_datetime(&day.and_hms_opt(6, 30, 0).unwrap());
            let price = crate::storage::int_to_money((80_000 + i * 100) * 10_000);
            seeded.push(crate::marketdata::bar(
                &symbol, ts, price, price, price, price, 1,
            ));
        }
        repository.upsert_candles(&seeded).await.unwrap();

        let app = router(shared);
        let response = app
            .clone()
            .oneshot(Request::get("/symbol/005930").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_text(response.into_body()).await;
        assert!(body.contains("삼성전자"), "symbol name shown");
        assert!(body.contains("<svg"), "chart rendered");
        assert!(body.contains("80000"), "price rendered: {body}");

        let response = app
            .oneshot(Request::get("/symbol/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// Generation control: 400 for too-short descriptions, 412 when the
    /// GLM key is not in the process environment.
    #[tokio::test]
    async fn generate_strategy_validates_input_and_key() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let post = |body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::post("/control/generate-strategy")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        std::env::remove_var("GLM_API_KEY");
        let response = post(serde_json::json!({"description": "너무 짧다"}).to_string()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = post(
            serde_json::json!({"description": "RSI 30 이하 매수, 60 매도하는 전략"}).to_string(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    }

    /// Watchlist control: add/remove persist and appear; bad codes 400.
    #[tokio::test]
    async fn watchlist_control_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        let repository = shared.repository.clone();
        repository.migrate().await.unwrap();
        repository
            .seed_watchlist(&[Symbol::parse("005930").unwrap()])
            .await
            .unwrap();
        let app = router(shared);
        let post = |body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::post("/control/watchlist")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let response =
            post(serde_json::json!({"action": "add", "symbol": "035720"}).to_string()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let response =
            post(serde_json::json!({"action": "add", "symbol": "nope"}).to_string()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response =
            post(serde_json::json!({"action": "remove", "symbol": "005930"}).to_string()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(repository.watchlist().await.unwrap().len(), 1);

        // The page renders the remaining symbol with remove buttons.
        let response = app
            .oneshot(Request::get("/watchlist").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let page = body_text(response.into_body()).await;
        assert!(page.contains("워치리스트"));
        assert!(page.contains("wlRemove"));
        assert!(page.contains("/symbol/035720"));
        let events = repository.recent_audit(10).await.unwrap();
        assert!(events.iter().any(|e| e.event_type == "control.watchlist"));
    }

    /// Optimize control: offline run over seeded candles settles Done,
    /// persists the suggestion, and 404s unknown strategies.
    #[tokio::test]
    async fn optimize_control_runs_and_persists_suggestion() {
        let tmp = tempfile::tempdir().unwrap();
        let shared: SharedState = Arc::new(state(tmp.path()).await);
        let repository = shared.repository.clone();
        repository.migrate().await.unwrap();
        let symbol = Symbol::parse("005930").unwrap();
        let mut seeded = Vec::new();
        for i in 0..200i64 {
            let day =
                chrono::NaiveDate::from_ymd_opt(2025, 1, 1).unwrap() + chrono::Duration::days(i);
            let ts = chrono::TimeZone::from_utc_datetime(
                &chrono::Utc,
                &day.and_hms_opt(6, 30, 0).unwrap(),
            );
            let base = if i % 40 < 20 { 80_000 } else { 90_000 };
            let close = crate::storage::int_to_money((base + (i % 20) * 100) * 10_000);
            seeded.push(crate::marketdata::bar(
                &symbol, ts, close, close, close, close, 1_000,
            ));
        }
        repository.upsert_candles(&seeded).await.unwrap();

        let response = shared.repository.clone().watchlist().await.unwrap(); // ensure table exists
        let _ = response;

        let app = router(Arc::clone(&shared));
        let response = app
            .clone()
            .oneshot(
                Request::post("/control/optimize")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"strategy": "ghost"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = app
            .clone()
            .oneshot(
                Request::post("/control/optimize")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"strategy": "sma-cross", "years": 1}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let settled = !matches!(
                *shared.optimize.lock().unwrap(),
                BackfillStatus::Running | BackfillStatus::Idle
            );
            if settled {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "optimize never settled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        match &*shared.optimize.lock().unwrap() {
            BackfillStatus::Done { summary, .. } => {
                assert!(summary.contains("최적"), "got: {summary}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        let suggestions = repository.strategy_suggestions().await.unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].0, "sma-cross");
    }

    #[tokio::test]
    async fn help_describes_order_schema_and_rejections() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(Arc::new(state(tmp.path()).await));
        let response = app
            .oneshot(Request::get("/api/help").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let help: serde_json::Value =
            serde_json::from_str(&body_text(response.into_body()).await).unwrap();
        let order = help["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "/control/order")
            .expect("order endpoint documented");
        assert_eq!(order["body"]["symbol"], "종목코드 6자리 (예: 005930)");
        assert!(order["rejections"]["kill_switch"].is_string());
        assert!(order["rejections"]["no_quote"].is_string());
        assert!(help["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "/control/halt"));
    }
}
