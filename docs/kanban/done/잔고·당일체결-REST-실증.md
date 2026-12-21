---
title: 잔고·당일체결 REST 실증
status: done
ordinal: 22000
created: 2026-10-02
---

## Goal
<!-- kanban:goal:begin -->
실전 키(조회 전용)로 잔고 TTTC8434R·당일체결 TTTC0081R을 실증해 kis-api 위키 pending을 해소한다
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 실계좌 잔고 조회 성공(보유 0행 응답 형상 포함) — tr_cont 페이지네이션 코드 경로 검증
- [x] #2 당일체결 조회 — 당일 주문 없음 시에도 rt_cd=0 응답 형상과 필드명 실측 기록
- [x] #3 kis-api 위키 '커뮤니티 문서 기반, 모의 도메인 실증 pending' 표기를 실측으로 갱신
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-10-02T13:44+09:00 — 실행 주체: 오너 런처(금고 크레드) — 무인은 조회 클라이언트 실행 스크립트까지만. 주문이 나가지 않는 조회 전용 경로라 실전 도메인 안전. 당일체결 필드 검증은 당일 주문이 있어야 완전하다 — 없으면 형상만 기록
- 2026-12-19T22:35+09:00 — 준비 완료: (1) 코드 대조 — fetch_positions가 읽는 output1=보유종목 행 확인(공식 백테스터 brokerage.py get_positions가 output1에서 pdno/hldg_qty/pchs_avg_pric 읽음, output2=계좌 요약 dnca_tot_amt/nass_amt/tot_evlu_amt — 커뮤니티 문서 기반 표기와 일치, 결함 없음). 요청 파라미터도 공식 샘플과 정합(PRCS_DVSN 00=전일매매포함, 백테스터는 01 — 둘 다 유효값). (2) 오너 런처 작성: scripts/dev/verify-kis-reads.ps1 — 마스킹 키 입력, 실전 도메인 GET 조회만(잔고 TTTC8434R + 당일체결 TTTC0081R ODNO 미지정), rt_cd·output1/output2 형상·필드명·tr_cont 헤더를 원시 출력. 저장 없음. 실행 후 출력 회신 시 AC1·AC2 체크, kis-api 위키 pending 표기 실측 갱신(AC3).
- 2026-12-20T18:31+09:00 — AC2 실측 완료(오너 런처 2026-12-21 00:xx KST): 당일 무주문 응답 형상 — HTTP 200, rt_cd=0, msg_cd=KIOK0560, output1 0행, tr_cont 헤더 E(M/F 아님=종결, 우리 break 처리와 정합). AC1은 스크립트 버그(tr_id 헤더 누락→EGW00203 'OPS라우팅 중 오류가 발생했습니다.')로 미실측 — 수정 완료, 재실행 1회 필요. wiki 2026-12-20 Case 2 기록.
- 2026-12-20T18:34+09:00 — AC1 실측 완료(재실행): HTTP 200·rt_cd=0·KIOK0510·output1 10행(보유 종목 — 0행이 아닌 실보유로 더 강한 실증)+output2 계좌 요약 단일 객체. tr_cont D(단일 페이지 종료) — M/F 연속·그 외 break 처리와 정합. tr_cont 페이지네이션 경로는 rest_tests wiremock(M/F 2페이지)로 검증돼 있음. AC3: kis-api 위키 잔고·당일체결 행을 실측으로 갱신(커뮤니티 문서 기반·pending 표기 해소).

## Handoff
- 2026-12-19T22:35+09:00 — QUESTION: 오너 런처 준비됐습니다: powershell -ExecutionPolicy Bypass -File scripts\dev\verify-kis-reads.ps1 — 실전 AppKey/AppSecret(마스킹 입력)+계좌번호만 넣으면 잔고·당일체결 GET 조회를 원시 형상까지 출력합니다(주문 불가 경로, 미저장). 출력을 회신해 주시면 위키 승격 + 종결합니다.

## Result
- 2026-12-20T18:34+09:00 — 실전 도메인 실측 완료(오너 런처 2회 — 1회는 스크립트 tr_id 누락 EGW00203 후 수정): 잔고 output1=보유행(27열 필드명 실측, 우리 파싱 3필드 정합)/output2=계좌 요약/dnca·nass·tot_evlu 계열 확정, tr_cont D 종료 마커. 당일체결 무주문 형상 rt_cd=0·KIOK0560·output1=[]·tr_cont E. 코드 변경 없음(기존 구현 정합 확인) + 검증 스크립트 scripts/dev/verify-kis-reads.ps1 추가. kis-api 위키 pending 표기 실측으로 갱신.
