---
title: 거래 상태 realm 분리 저장소
status: done
ordinal: 29000
created: 2026-12-22
milestone: live 전환 결함 수습
---

## Goal
<!-- kanban:goal:begin -->
orders·fills·positions·open_orders·runtime_state를 realm(memory/mock/real)별 저장소로 분리해 모드 간 상태 오염을 구조적으로 차단한다
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 realm 분리 증명: paper/memory 실행이 남긴 positions·fills·orders 행이 real realm 저장소에 존재하지 않음 — 통합 테스트 realms_isolate_trading_state_but_share_market_data 통과
- [x] #2 공유/분리 경계(설계 수정 반영): quotes·candles·watchlist·strategy_suggestions는 공유 단일 DB 유지(백필 중복 없음, candle_count 공유 실측). audit_log는 realm DB로 이동 — 감사쓰기가 거래 쓰기와 같은 트랜잭션을 유지하며(WAL+ATTACH 다중 파일 원자성 불가), /api/status·watch 응답에 realm 필드를 노출해 소비자가 모드 전환 시점(커서 리셋)을 감지
- [x] #3 기존 lossfunction.db는 행 삭제 없이 paper 이력으로 승계(마이그레이션 1·3·4는 기적용으로 skip)되고 real realm은 빈 파일로 시작 — 배포 후 서버에서 행 수 보존 실측
- [x] #4 cargo test 전체 통과
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-22T11:47+09:00 — 무엇을 할 것: storage/mod.rs의 Repository를 시세·감사 풀(quotes/candles/audit_log)과 거래상태 풀(orders/fills/positions/open_orders/runtime_state)로 분리하고 migrations.rs 마이그레이션 목록을 두 트랙으로 나눈다. 조립(assembly.rs)이 산출한 realm(memory/mock/real)을 main.rs에서 Repository 생성까지 전달. 무엇을 건드리지 말 것: quotes/candles/audit_log 쿼리 본체, /api/watch 핸들러, MockBroker·KisBroker 내부, DATABASE_PATH의 공유 DB 경로 의미. 어디서 틀리기 쉬운가: 마이그레이션 번호를 두 트랙에서 중복 사용해 충돌 — 번호 공간을 명시 분리할 것. 테스트 픽스처가 임시 파일 1개만 만들면 이중 풀 구조가 무검증으로 남는다 — fixture를 반드시 파일 2개로.
- 2026-12-22T12:06+09:00 — 설계 수정(AC#2): 원래 audit_log 공유+커서 연속으로 계획했으나, 저장소 모듈의 핵심 불변식 audit-in-write-path(모든 거래 쓰기는 같은 트랜잭션에서 감사 행 기록)와 SQLite WAL 모드의 ATTACH 다중 파일 비원자성이 충돌 — 공유 audit는 같은 트랜잭션 보장을 깨거나 원자성을 잃음. 감사 로그를 realm DB로 이동하고 realm 필드 노출로 전환 시점 감지로 대체. 오너 설계 질문(모드별 저장 영역 분리)의 의도는 그대로 확행.
- 2026-12-22T12:34+09:00 — 배포 후 실측(2026-12-22): 레거시 lossfunction.db 행 수 배포 전후 동일(orders 27·fills 25·positions 5·audit_log 443398 — 동결 승계), 신규 lossfunction-trading-real.db는 실계좌 스냅샷 10포지션으로 시작. AC#3 증거 완결.

## Handoff

## Result
- 2026-12-22T12:06+09:00 — 무엇을 바꿨나: Repository를 시세 공유 풀(quotes·candles·watchlist·strategy_suggestions)과 realm별 거래 풀(orders·fills·positions·audit_log·runtime_state·open_orders)로 분리 — Repository::open(path, realm: Option) 시그니처, trading_db_path로 <stem>-trading-<realm>.db 형제 파일 파생, market-only 오픈은 거래 메서드 즉시 에러. 마이그레이션은 두 트랙(공유 1·3·4 — 레거시 기적용 skip으로 승계, 거래 201·202 — realm 파일은 최종 스키마). AssembledBroker::realm() 신설, main.rs 서버 경로에 realm 주입·demo_repository 제거·기동 로그와 signal.runtime_started payload에 realm 추가, /api/status·/api/watch 응답에 realm 필드 노출. 무엇으로 검증했나: cargo test 210 passed 0 failed — 신규 realms_isolate_trading_state_but_share_market_data(paper 행이 real realm에 불가시·candle 공유·감사 분리), market_only_repository_refuses_trading_operations, trading_db_path_derives_sibling_file, migrations_are_idempotent_per_track(트랙별 버전 4/202·테이블 분리). AC#3(서버 레거시 행 수 보존)은 배포 단계에서 sqlite3 실측 예정 — 그라운딩 카드와 함께 검증한다
