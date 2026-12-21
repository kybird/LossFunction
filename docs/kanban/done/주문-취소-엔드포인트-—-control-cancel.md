---
title: 주문 취소 엔드포인트 — /control/cancel
status: done
ordinal: 27000
created: 2026-12-21
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
POST /control/cancel {client_order_id}로 미체결 주문을 취소한다 — Runtime 게이트(상태머신 Submitted/PartiallyFilled만 허용)를 통과, 감사 기록. 헤르메스 실측에서 발견: 취소 API 없음(모의 방치 무해, 모의투자 도메인부터는 필수).
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
<!-- kanban:ac:end -->

## Plan

## Notes

## Handoff

## Result
- 2026-12-21T12:13+09:00 — 변경: POST /control/cancel — 상태머신 게이트 통과 취소(전략·수동 주문 공통), 감사 기록, /api/help 스펙 갱신. 검증: 198 테스트(신규 2), 배포, 라이브 명시-거부 확인. 부수 발견: rustc 1.94 에러 렌더러 ICE의 우회법(--message-format=short) 기록.
