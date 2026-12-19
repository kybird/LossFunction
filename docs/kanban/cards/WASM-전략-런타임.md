---
title: WASM 전략 런타임
status: review
ordinal: 16000
created: 2026-09-21
milestone: 동적 전략 로딩 (WASM 장기)
---

## Goal
<!-- kanban:goal:begin -->
wasmtime으로 전략 .wasm을 런타임 로드해 Strategy 트레이트 어댑터로 연결 (샌드박스·결정론 유지)
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [ ] #1 wasmtime 의존 및 wasm 모듈 로드→decide 어댑터 (통합 테스트)
- [ ] #2 '미검증·생성' 표시 적용 + 결정론 테스트
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-19T11:33+09:00 — 오너 판정(2026-12-19): 조건 미충족 확인 — 대기 유지. 근거: 1G 박스가 이미 80MiB cgroup 한계에서 OOM 크래시 루프(12-19 감사)라 wasmtime 메모리 부담을 못 받음 + 재배포가 WSL 경로로 수분이라 무재시작 교체의 급박성 없음. 재개 조건은 동일(서버에서 생성 전략 즉시 활성화의 객관적 실수요)에 '메모리 여유 확보'를 전제로 추가.

## Handoff
- 2026-09-21T21:56-07:00 — QUESTION: 조건 게이트(장기 대기): 피닉스 서버에서 생성 전략 즉시 활성화가 실제로 필요해짐 — 객관적 근거와 함께 resume

## Result
