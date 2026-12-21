---
title: 헤르메스 주문 엔드포인트 — /control/order
status: done
ordinal: 27000
created: 2026-12-20
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
POST /control/order를 추가해 hermes가 리스크 게이트·킬스위치를 통과해 주문을 제출하게 한다. 오너 판정(2026-12-20): 네트워크 경계(단일 테넌트 내부망)가 주문에도 적용 — 토큰 미실시. 실전 이중확인 게이트는 코드 레벨 안전장치로 유지.
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 - [ ] #1 POST /control/order {symbol,side,quantity,order_type,limit_price?}가 RiskManager 게이트(노셔널·수량·그로스·일손실)와 킬스위치를 통과해 브로커로 제출된다(킬스위치 활성 시 명시 거부)
- [x] #2 주문·체결이 감사 기록(audit)과 포지션 갱신으로 이어진다 — 전략 루프와 같은 오더 라이프사이클
- [x] #3 paper(MockBroker)에서 hermes 컨테이너→curl 실증, 기존 전략 루프 무영향(전체 테스트 통과)
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-20T19:20+09:00 — 지시서 — 무엇을 할 것: 서버 상태에 브로커 핸들 공유(realtime 루프가 독점 중) + /control/order 핸들러(리스크·킬스위치 게이트 통과). 무엇을 건드리지 말 것: 실전 이중확인 게이트, 전략 루프의 자체 주문 경로, 리스크 한도 값. 어디서 틀리기 쉬운가: (1) 페이지 리스너 재사용로 서버가 주문 권한을 갖는 새 신뢰 면 — 감사 없는 조용한 주문 금지 (2) hermes는 LLM 에이전트라 주문 권한 = 프롬프트 인젝션 표면(오너 수용 기록) (3) 체결 폴링/콜백 경로가 전략 루프와 달라 이중 기록.
- 2026-12-20T19:36+09:00 — AC1·2·3 실증: Runtime.submit_external(같은 리스크 게이트 — 킬스위치·노셔널·수량·그로스·일손실) + RealtimeLoop.submit_manual(전략 루프와 동일한 주문·상태·체결·포지션 영속성, actor='hermes' 태그) + 서버 핸들러(입력검증·감사). 검증: 194 테스트 통과(신규 5), 배포 후 hermes 컨텍 실측 — 도달 ✓, 게이트 거부(no_quote, 일요일 무시세) ✓, 감사 행 audit_log 실측 ✓. 체결은 통합테스트로 증명(실 루프+MockBroker); 장중 실체결은 월요일 개장 후 1회 재확인 예정(노트로 잔존).

## Handoff

## Result
- 2026-12-20T19:36+09:00 — 변경: POST /control/order — RealtimeLoop를 Arc<Mutex>로 서버와 공유(틱·수동 주문 직렬화), Runtime.submit_external로 전략 루프와 동일 게이트 재사용, actor 태그·감사 포함 영속성. 검증: 194 테스트(신규 5 — 수동 체결 e2e·킬스위치·리스크 거부·무루프 503·서버 통합), 실서버 hermes curl 실측(도달·no_quote 게이트·감사 행). 남은 확인: 월요일 장중 실체결 1회.
