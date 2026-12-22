//! Derived judgment signals — the deterministic side of agent monitoring.
//!
//! The watch long-poll delivers audit events; an agent can judge what it
//! sees, but conditions that only become true OVER TIME (an order stuck
//! open, a silent session, a dropped connection) are clocks, and clocks
//! belong in code, not in the agent (owner design 2026-12-21: 조건 평가는
//! 결정론 코드가, 반응은 에이전트가). This evaluator runs periodically and
//! promotes standing conditions into `signal.*` audit events — deduped per
//! subject so a still-standing condition announces once, not every pass.

use std::collections::HashSet;

use crate::kis::ws::WsLiveness;
use crate::storage::Repository;

/// An open order older than this is stalled (announced once).
pub const ORDER_STALL_AFTER_SECS: i64 = 600;
/// No tick for this long inside the regular session is a stall.
pub const TICK_STALL_AFTER_SECS: i64 = 600;
/// How often the evaluator runs (wired by the caller).
pub const EVALUATE_INTERVAL_SECS: u64 = 30;

/// One evaluation pass. `signaled` carries across passes: subjects already
/// announced stay quiet until their condition clears (a recovered
/// connection resets its key, so a second drop announces again).
pub async fn evaluate(
    repository: &Repository,
    ws: Option<&std::sync::Arc<WsLiveness>>,
    signaled: &mut HashSet<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let mut emitted = Vec::new();

    // Stalled open orders — measured from the persisted submit time; an
    // order sitting open past the threshold is a judgment call (cancel?).
    if let Ok(open) = repository.load_open_orders().await {
        for (client_order_id, _broker_id, _status, created_at) in open {
            let key = format!("order_stalled:{client_order_id}");
            if signaled.contains(&key) {
                continue;
            }
            let age = created_at
                .and_then(|raw| chrono::DateTime::parse_from_rfc3339(&raw).ok())
                .map(|created| {
                    (now - created.with_timezone(&chrono::Utc))
                        .num_seconds()
                        .max(0)
                })
                .unwrap_or(0);
            if age >= ORDER_STALL_AFTER_SECS {
                let _ = repository
                    .record_event(
                        "signal.order_stalled",
                        &client_order_id,
                        &serde_json::json!({
                            "open_for_secs": age,
                            "threshold": ORDER_STALL_AFTER_SECS,
                        }),
                    )
                    .await;
                signaled.insert(key.clone());
                emitted.push(format!("signal.order_stalled {client_order_id}"));
            }
        }
    }

    // WS connection transitions — announced on the drop, dedup key reset
    // when it comes back.
    if let Some(liveness) = ws {
        let key = "ws_disconnected".to_string();
        if !liveness.connected() {
            if !signaled.contains(&key) {
                let _ = repository
                    .record_event(
                        "signal.ws_disconnected",
                        "ws",
                        &serde_json::json!({ "connected": false }),
                    )
                    .await;
                signaled.insert(key.clone());
                emitted.push("signal.ws_disconnected".to_string());
            }
        } else {
            signaled.remove(&key);
        }

        // A silent regular session — ticks stopped while the market is open.
        if let Some(last_tick_ms) = liveness.last_tick_at() {
            let key = "tick_stalled".to_string();
            let silent_secs = (now.timestamp_millis() - last_tick_ms) / 1000;
            if crate::kis::ws::is_regular_session_utc(now)
                && silent_secs >= TICK_STALL_AFTER_SECS
                && !signaled.contains(&key)
            {
                let _ = repository
                    .record_event(
                        "signal.tick_stalled",
                        "ws",
                        &serde_json::json!({
                            "silent_secs": silent_secs,
                            "threshold": TICK_STALL_AFTER_SECS,
                        }),
                    )
                    .await;
                signaled.insert(key);
                emitted.push("signal.tick_stalled".to_string());
            }
        }
    }
    emitted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_order(client_id: &str) -> crate::domain::order::Order {
        crate::domain::order::Order::new(
            client_id.to_string(),
            crate::types::Symbol::parse("005930").unwrap(),
            crate::types::OrderSide::Buy,
            crate::types::OrderType::Limit,
            1,
            Some(rust_decimal::Decimal::from(1_000)),
        )
        .expect("valid fixture order")
    }

    /// A stalled open order announces exactly once (deduped); a fresh one
    /// stays quiet. Stall is simulated by injecting a future `now` — the
    /// order was created now, so now+1200s sees it 1200s old.
    #[tokio::test]
    async fn stalled_order_announces_once() {
        let dir = tempfile::tempdir().unwrap();
        let repository = Repository::open(dir.path().join("s1.db").to_str().unwrap(), Some("test"))
            .await
            .unwrap();
        repository.migrate().await.unwrap();
        repository
            .create_order(&test_order("rt-stall-1"), "test", "stall fixture")
            .await
            .unwrap();
        repository
            .upsert_open_order("rt-stall-1", "broker-1", "submitted")
            .await
            .unwrap();

        let future = chrono::Utc::now() + chrono::TimeDelta::seconds(ORDER_STALL_AFTER_SECS + 600);
        let mut signaled = HashSet::new();
        let emitted = evaluate(&repository, None, &mut signaled, future).await;
        assert_eq!(emitted.len(), 1, "stalled order announced");
        let again = evaluate(&repository, None, &mut signaled, future).await;
        assert!(again.is_empty(), "still-standing condition stays quiet");

        // A fresh order (evaluated at real now) never announces.
        repository
            .create_order(&test_order("rt-fresh-1"), "test", "fresh fixture")
            .await
            .unwrap();
        repository
            .upsert_open_order("rt-fresh-1", "broker-2", "submitted")
            .await
            .unwrap();
        let mut signaled2 = HashSet::new();
        let emitted2 = evaluate(&repository, None, &mut signaled2, chrono::Utc::now()).await;
        assert!(emitted2.is_empty(), "fresh order is not stalled");
    }
}
