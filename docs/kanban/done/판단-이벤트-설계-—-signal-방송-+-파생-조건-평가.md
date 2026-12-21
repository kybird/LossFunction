---
title: 판단 이벤트 설계 — signal 방송 + 파생 조건 평가
status: done
ordinal: 28000
created: 2026-12-21
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
watch가 '에이전트 판단이 필요한 것'만 전달하게 한다: (1) 부팅·무장 등 인프라 사건을 signal.* audit로 방송 (2) 런타임의 파생 조건 평가기 — 미체결 초과·WS 단절·장중 틱 정지를 서버가 평가해 signal.* 방송(에이전트에게 시계를 쥐워주지 않는다) (3) /api/watch 기본값을 판단 이벤트(signal.*·fill.recorded·halt/resume)로, 전체는 types= 명시.
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
<!-- kanban:ac:end -->

## Plan

## Notes

## Handoff

## Result
- 2026-12-22T00:00+09:00 — 변경: (1) 부팅 방송 signal.runtime_started(mode·broker·무장여부) (2) 파생 조건 평가기 signals.rs — 30s 주기, 미체결 600s 초과→signal.order_stalled(주문당 1회), WS 단절→signal.ws_disconnected(복구 시 키 리셋), 장중 틱 600s 정지→signal.tick_stalled — 시간 조건을 서버가 평가해 에이전트에게 시계를 안 쥐워준다 (3) /api/watch 기본값=판단 이벤트(signal.*/fill.recorded/halt/resume, 접두사 필터) — 생명주기 소음은 types= 명시. 검증: 204 테스트(스톨 1회 방송·dedup·신선 주문 침묵), 배포 실측 — signal.runtime_started 기록, signal.ws_disconnected 실제 발화(재시작 직후 WS 미연결 감지), watch 기본 반환에 소음(order.status_changed 수백 건) 누락 확인.
