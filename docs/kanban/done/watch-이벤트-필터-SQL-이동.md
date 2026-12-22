---
title: watch 이벤트 필터 SQL 이동
status: done
ordinal: 31000
created: 2026-12-22
milestone: live 전환 결함 수습
---

## Goal
<!-- kanban:goal:begin -->
C:/Program Files/Git/api/watch가 필터 통과 이벤트 기준으로 페이지네이션하게 해 hermes 감시 루프를 복구한다
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 소음(position.updated) 300행 뒤 판단 이벤트 1행 상태에서 since=0 조회가 해당 이벤트를 반환(종전 0건·커서 정체) — 통합 테스트
- [x] #2 접두사 시맨틱 유지: signal. 접두사가 signal.* 전체 매칭, signal이 signalx를 매칭하지 않음, LIKE 이스케이프 처리
- [x] #3 position.updated가 수량·평단가 무변화 시 기록 생략 — 시간당 약 7,200행 소음 제거(테스트 증명)
- [x] #4 cargo test 전체 및 기존 watch 테스트 2종 통과
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-22T11:47+09:00 — 무엇을 할 것: storage/mod.rs audit_since의 타입 필터를 Rust 후처리에서 SQL WHERE(event_type = ? OR event_type LIKE ? ESCAPE)로 이동해 LIMIT 200이 필터 후 적용되게 한다. upsert_position에 수량·평단가 변화 감지를 넣어 무변화 position.updated 기록을 없앤다. 무엇을 건드리지 말 것: /api/watch 기본 필터 종류(오너 설계 2026-12-21 — 판단 이벤트), 롱폴 500ms 재폴링 구조, 빈 반환 시 last_id=since 계약, 페이지 크기 200. 어디서 틀리기 쉬운가: a8e7ad0 회귀의 본질은 SQL LIMIT이 Rust 필터보다 먼저 적용되는 순서 문제다 — 필터 이동 후에도 id ASC 정렬 유지. LIKE 패턴의 밑줄·퍼센트 이스케이프 누락 시 필터 우회가 생긴다.

## Handoff

## Result
- 2026-12-22T12:26+09:00 — 무엇을 바꿨나: storage/mod.rs audit_since의 타입 필터를 Rust 후처리에서 SQL WHERE(event_type = ? OR event_type LIKE ? ESCAPE 백슬래시)로 이동 — LIMIT 200이 매칭 이벤트에만 페이지네이션. upsert_position에 변화 감지(수량·평단가 동일 시 무쓰기·무감사). 도중 2개 추가 결함 발견·수정: (1) 접두사 조합 점 이중 appended — 기본 필터의 signal. 용어가 a8e7ad0부터 signal.* 계열과 매칭 못 한 잠복 버그, 용어가 점으로 끝나면 그 자체를 접두사로 사용 (2) ?1 번호 플레이스홀더와 비번호 ? 혼합 시 sqlx/sqlite 파라미터 인덱싱 어긋남(필터 결과 0건) — 전부 비번호 ?로 통일. 무엇으로 검증했나: cargo test 214 passed 0 failed — 신규 watch_filter_pages_past_noise_windows(소음 300행 너머 판단 이벤트 반환·커서 전진), watch_filter_prefix_and_escaping_semantics(점 접두사·미매칭 signalx·LIKE 메타문자), position_updated_requires_a_change(무변화 시 감사 0건) + 기존 watch 롱폴 테스트 2종 통과
