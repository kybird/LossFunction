---
title: KIS 토큰 디스크 캐시 — 공식 샘플 패턴 이관
status: done
ordinal: 26000
created: 2026-11-20
milestone: 상시 가동 운영 정비
---

## Goal
<!-- kanban:goal:begin -->
rust KisAuth가 접근 토큰을 프로세스 내 캐시에서 공식 샘플(kis_auth.py read_token/reAuth)처럼 디스크 캐시로 이관 — token+valid-date 저장, 유효 1일, 재사용 시 tokenP 미호출, 실전/모의 분리 파일. 1일 1회 발급 원칙 준수 강화(11-20 백필 500 재발 계기)
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 유효 토큰 존재 시 tokenP 호출 없이 API 호출 성공(목 서버로 실증) / 토큰 파일은 data/(gitignore) 하위·실전 모의 분리 / 401 403 재발급 경로 기존 동작 유지
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-11-24T12:44+09:00 — 범위 변경: 마일스톤 '상시 가동 운영 정비' 소속 추가 — 무인 가동 운영 인프라 묶음 명시 확장(2026-11-24 오너 지시: 남은 할일 전량 보드 기록·마일스톤 지정) — 인증 위생은 배포·데이터 수명과 같은 운영 결승선
- 2026-12-19T11:00+09:00 — UNPICKED: 오너 지시로 일괄 정지(2026-12-19) — 서브에이전트가 실제로 시작되지 않아 작업 없음, 클레임 해제
- 2026-12-19T21:30+09:00 — 구현: auth.rs TokenStore(token+valid-date JSON, 실전/모의 분리 파일 kis-token-{env}.json, DB 옆 data/ 위치) + KisAuth.access_token 디스크 빠른경로 + invalidate가 디스크까지 청소(401 경로 유지). 호출지점 연결: assembly.rs build_kis, main.rs backfill_daily_bars·BackfillCredentials(token_store_path). 검증: cargo test 182 passed — 신규 5케이스 포함(재시작 무재발급 wiremock .expect(1), 만료 재발급, corrupt 파일 관용, 경로 분리). chrono serde 피처 추가.

## Handoff

## Result
- 2026-12-19T21:30+09:00 — 변경: KisAuth에 디스크 토큰 캐시 추가(TokenStore — token+valid-date JSON, data/kis-token-{real|mock}.json, DB 경로 옆, gitignore 내부), 재시작 시 tokenP 미호출 빠른경로, invalidate가 디스크 복사까지 제거(401 재발급 경로 유지). 연결: assembly·main backfill·상태페이지 백필 크레덴셜. 검증: cargo test 182 passed(신규 5: wiremock .expect(1) 재시작 무재발급 실증, 만료토큰 재발급, corrupt 관용, 실전/모의 경로 분리, 라운드트립) + clippy 신규 경고 0 + fmt.
