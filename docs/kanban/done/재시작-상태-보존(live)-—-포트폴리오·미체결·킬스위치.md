---
title: 재시작 상태 보존(live) — 포트폴리오·미체결·킬스위치
status: done
ordinal: 29000
created: 2026-12-21
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
live 재시작이 상태를 잃는 문제 3건 해결: (1) 킬스위치 live 부팅 시 기본 무장 (2) 자기 매수 포트폴리오를 live epoch 이후 체결로부터 복원(paper 유령 배제) (3) 미체결 주문(client↔broker id 매핑+취소 컨텍스트) 영속화해 재시작 후 폴링·취소 지속.
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [ ] #1 - [ ] #1 live 부팅 시 킬스위치 활성으로 시작(테스트)
- [ ] #2 live epoch 마커 이후 fills로 포트폴리오 복원 — 순수하게 자기 매수만, paper 배제(테스트)
- [ ] #3 미체결 주문 테이블 영속화 — 제출 시 기록·종결 시 삭제·부팅 시 복원(폴링·취소 재개, 테스트)
- [ ] #4 전체 테스트 통과 + 배포
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-12-21T23:00+09:00 — 지시서 — 무엇을 할 것: runtime_state/open_orders 테이블, Repository 메서드, Runtime.restore/seed API, RealtimeLoop 부팅 복원·제출/종결 시 영속, main에서 live 무장. 무엇을 건드리지 말 것: 전략 로직, 리스크 한도, paper 모드 동작. 어디서 틀리기 쉬운가: (1) paper 시절 fills/positions 오염 — live epoch 이후만 (2) 매도 가진 평단 계산 — 순매수 수량·가중평균 정확히 (3) 복원 주문의 상태머신 재생 순서.

## Handoff

## Result
- 2026-12-21T23:17+09:00 — 변경: (1) live 부팅 시 킬스위치 기본 무장 (2) live epoch 마커(runtime_state 테이블) 이후 자기 체결 fills 리플레이로 포트폴리오 복원(paper 유령 배제 — fills_since + Portfolio.apply_fill) (3) open_orders 테이블로 미체결 주문 영속화 — 제출 시 upsert·종결 시 delete·부팅 시 runtime.restore_open_order로 폴링 재개. 마이그레이션 6(runtime_state+open_orders). 검증: 203 테스트(신규 4 — 에포크 이후만 리플레이·paper noop·미체결 재부착·재시작 후 취소 명시 거부[거래소 건망증은 KIS엔 해당없는 mock 특성, 문서화]), 배포 실측 — 'kill switch ARMED at boot' + 'live epoch marked' 로그. 남은 한계: 재시작 후 KIS 취소 컨텍스트(orgno) 복원은 당일체결 재발견 필요(별도 조정 카드 후보).
