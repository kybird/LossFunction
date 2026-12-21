---
title: 이벤트 watch 롱폴 — /api/watch
status: done
ordinal: 28000
created: 2026-12-21
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
GET /api/watch?since=<id>&timeout=<s>[&types=...] — audit_log 새 사건이 나올 때까지 블록했다가 반환(타임아웃 빈 반환). 헤르메스가 watch 루프로 체결·킬스위치·거부에 즉시 반응하게 한다. 오너 설계(2026-12-21): '헤르메스가 watch 실행 → 결과 나오면 반응'.
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
<!-- kanban:ac:end -->

## Plan

## Notes

## Handoff

## Result
- 2026-12-21T22:50+09:00 — 변경: GET /api/watch?since&timeout&types — audit_log 커서 롱폴(500ms 내부 폴링, 상한 60s), 저장 계층 audit_since 추가(id 커서·타입 필터), /api/help 문서화. 검증: 200 테스트(신규 2 — 사건 착지 즉시 반환·타임아웃 빈 반환+커서 유지), 배포 후 hermes 실측(since=0 사건 스트림 반환, 미래 커서 타임아웃 형상).
