---
title: hermes watch 루프 — realm 전환 감지
status: todo
ordinal: 27000
created: 2026-12-22
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
hermes의 watch-and-react 루프가 /api/status·/api/watch 응답의 realm 필드를 읽어 모드 전환 시 커서를 since=0으로 재부트스트랩하게 한다 (2026-12-22 realm 분리 배포 후 감사 스트림이 realm별 파일로 이동 — 전환 시 id가 리셋됨)
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-22T12:36+09:00 — 무엇을 할 것: hermes 컨테이너 쪽 watch 소비 코드(이 레포 밖)에서 응답의 realm 필드를 추적·변경 시 커서 리셋. 무엇을 건드리지 말 것: 런타임 /api/watch 계약(last_id·realm 필드는 그대로). 어디서 틀리기 쉬운가: 커서만 저장하고 realm을 안 저장하면 전환 후 옛 큰 id로 폴링해 영원히 빈 대기 — 감시 무기능이 재발한다.

## Handoff

## Result
