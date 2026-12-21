---
title: Hermes 내부 모니터링·제어 연동
status: done
ordinal: 32000
created: 2026-11-28
milestone: 상시 가동 운영 정비
---

## Goal
<!-- kanban:goal:begin -->
같은 피닉스의 hermes-agent가 LossFunction을 관측·제어하게 한다 — docker user network로 컨테이너 간 도달(http://lossfunction:8080, 호스트 노출 추가 0) + 기계판독 JSON 읽기 엔드포인트 + 제어 신뢰 경계 정리(오너 요구 2026-11-28: 이 앱은 터널 외 외부 접근 불가, 내부 에이전트 감시가 유일한 감시층)
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 lossfunction과 hermes가 같은 docker network에 편입되고 hermes 컨테이너에서 http://lossfunction:8080/healthz 호출 성공(호스트 포트 바인딩 변경 없음)
- [x] #2 GET /api/status JSON이 상태 페이지 데이터를 기계판독으로 제공(모드·브로커·kill switch·WS liveness·포지션·최근 주문/체결)
- [x] #3 제어 엔드포인트 접근 규칙이 문서화된다(네트워크 신뢰 경계 or 토큰 — 오너 결정 기록)
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-11-28T12:39+09:00 — 범위 변경: 마일스톤 '상시 가동 운영 정비' 소속 추가 — 오너 요구(2026-11-28): 헤르메스가 이 앱을 모니터링·컨트롤 — 무인 가동의 외부 감시층으로 운영 정비 결승선에 직접 기여
- 2026-12-19T11:00+09:00 — UNPICKED: 오너 지시로 일괄 정지(2026-12-19) — 서브에이전트가 실제로 시작되지 않아 작업 없음, 클레임 해제
- 2026-12-19T21:53+09:00 — AC1 실증: phoenix-internal 네트워크 생성·양 컨테이너 편입(docker inspect — lossfunction+hermes 2개), hermes 컨테이너 내부에서 'curl http://lossfunction:8080/healthz' 응답 수신 실측, docker port 확인 '8080/tcp -> 127.0.0.1:18080' 유지(호스트 노출 추가 0). compose는 external 네트워크 참조, deploy.ps1이 create·connect 멱등 수행. AC2 실증: GET /api/status 신규(TDD — 모드·브로커·전략·킬스위치·WS liveness 원시 epoch ms·포지션·주문20·체결20·잡 상태), hermes에서 실제 fills 데이터 수신 확인. 전체 183 테스트 통과.
- 2026-12-20T18:29+09:00 — 오너 판정(2026-12-20): 네트워크 경계로 확정 — docs/wiki/concepts/deployment-operations.md '제어 엔드포인트 신뢰 경계' 섹션에 규칙·근거·재검토 조건(타 소유자 컨테이너 편입 시 토큰 카드) 문서화 완료.

## Handoff
- 2026-12-19T21:53+09:00 — QUESTION: AC3 제어 신뢰 경계 결정이 필요합니다 — 현재 /control/* (킬스위치·백필 등)는 인증 없이 phoenix-internal 네트워크 도달 컨테이너만 호출 가능(네트워크 경계). (a) 네트워크 경계로 확정(단일 테넌트 박스, 추가 조치 없음 — 문서화만) (b) 토큰 인증 추가(헤더 시크릿, 구현 카드로 분해). 어느 쪽으로 문서화할까요?

## Result
- 2026-12-20T18:29+09:00 — 변경: /api/status 기계판독 엔드포인트(모드·브로커·전략·킬스위치·WS 원시 epoch·포지션·주문20·체결20·잡상태) + phoenix-internal docker 네트워크 편입(compose external 참조, deploy.ps1 멱등 create·connect) + 신뢰 경계 오너 판정 문서화. 검증: hermes 컨테이너 내부 curl 실측(healthz + /api/status 실데이터), docker port 루프백 불변, cargo test 183 통과(신규 /api/status 계약테스트).
