---
title: live 부트 실계좌 스냅샷 그라운딩
status: done
ordinal: 30000
created: 2026-12-22
depends_on: ["거래 상태 realm 분리 저장소"]
milestone: live 전환 결함 수습
---

## Goal
<!-- kanban:goal:begin -->
live realm 기동 시 포트폴리오와 positions 테이블을 실계좌 잔고조회(TTTC8434R) 스냅샷으로 교체해 /api/status가 실계좌와 일치하게 한다
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 live 부트 후 /api/status positions가 broker.positions() 실측과 일치 — 유령 paper 행 미노출(통합 테스트)
- [x] #2 스냅샷 실패 시 유한 재시도 후 기동 거부(exit 2)와 사유 로그 — 조용한 계속 금지
- [x] #3 잔고조회 응답에 현금 필드가 있으면 /api/status에 cash 노출(부재 시 주문가능금액 TR 추가 또는 제외 사유 기록)
- [x] #4 orders.mode 라벨이 실제 모드를 따름 — realtime.rs paper-realtime 하드코딩 제거
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-22T11:47+09:00 — 무엇을 할 것: main.rs live 부트 경로에 KisRestClient::fetch_positions(kis/rest.rs:299, 구현돼 있으나 미배선) → TradingRuntime::rebuild_portfolio(runtime/mod.rs:396, 호출자 없음) → Repository 신규 replace_positions(트랜잭션 DELETE+INSERT)를 배선. 스냅샷은 유한 재시도(3회) 후에도 실패하면 기동 거부. mock·memory realm은 스킵. 무엇을 건드리지 말 것: restore_persistent_state의 open_orders 복원과 2초 체결 폴링, 킬스위치 부트 장전, KisRestClient 기존 TR 파싱. 어디서 틀리기 쉬운가: rebuild_portfolio는 인메모리만 갈아끼운다 — DB positions 미동기면 /api/status는 여전히 유령. 스냅샷을 live_epoch fill 리플레이보다 먼저 실행할 것. 잔고조회 응답의 현금 필드 존재 여부는 reference 구현(reference/src/lossfunction/broker/kis/)에서 먼저 확인할 것.

## Handoff

## Result
- 2026-12-22T12:19+09:00 — 무엇을 바꿨나: Broker 트레이트에 account_snapshot(포지션+현금, 기본 구현) 추가, KisRestClient::fetch_positions_with_cash(inquire-balance output2 dnca_tot_amt — 위키 2026-12-21 실측 필드), TradingRuntime::ground_portfolio(rebuild_portfolio에서 추출), Repository::replace_positions(트랜잭션 DELETE+INSERT + signal.live_grounded 감사 1행), RealtimeLoop::restore_persistent_state를 스냅샷 그라운딩으로 재작성(유한 재시도 3회×2초, 실패 시 Err → main exit 2) — fill 리플레이는 의도적으로 제거(스냅샷이 이미 반영하는 것을 이중 계산), RealtimeLoop에 mode_label 파라미터(paper-realtime 하드코딩 제거), RecentOrder.mode 노출 + /api/status에 cash·orders.mode 필드. 무엇으로 검증했나: cargo test 211 passed 0 failed — 신규 live_restore_grounds_on_account_snapshot(유령 행 100790이 스냅샷 교체로 소거·cash 저장·감사 이벤트), live_restore_refuses_when_account_unreachable(재시도 후 refusing to trade), paper 루프 모드 라벨 asserted, api_status cash/mode 필드 테스트 갱신. 서버 실계좌 실측은 배포 단계에서 /api/status로 확인한다
