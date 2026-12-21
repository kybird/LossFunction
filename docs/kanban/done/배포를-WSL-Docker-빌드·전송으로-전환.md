---
title: 배포를 WSL Docker 빌드·전송으로 전환
status: done
ordinal: 28000
created: 2026-11-24
milestone: 상시 가동 운영 정비
---

## Goal
<!-- kanban:goal:begin -->
deploy.ps1에 WSL Docker 이미지 빌드+docker save|load 전송 경로를 공식화해 1G 박스 원격 빌드(30분+)를 없앤다 — 11-24 실측(원격 미완료 30분+ vs WSL 수분)
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
- [x] #1 deploy.ps1이 WSL 빌드·save|load 전송·compose up·헬스 확인을 비대화형으로 수행한다
- [x] #2 원격 빌드 경로는 옵션으로 남긴다(WSL 없는 환경 대비)
<!-- kanban:ac:end -->

## Plan

## Notes
- 2026-11-24T12:44+09:00 — 사후 편입 사유: 무인 가동 운영 인프라 주제 묶음 — 11-24 실측(원격 빌드 30분+ vs WSL 수분)으로 우선순위 상승
- 2026-12-19T10:59+09:00 — UNPICKED: 오너 지시로 일괄 정지(2026-12-19) — 서브에이전트가 실제로 시작되지 않아 작업 없음, 클레임 해제
- 2026-12-19T21:37+09:00 — 구현: deploy.ps1 기본 경로를 WSL로 전환(-BuildMode wsl|remote, remote는 레거시 옵션 보존=AC2). docker-compose.yml에 image: lossfunction-runtime:latest 명시(양쪽 빌드가 같은 이름에 착지). 검증(AC1 종단): 실배포 실행 — WSL build → docker save|gzip 15.5MB → scp → 'Loaded image: lossfunction-runtime:latest' → compose up(볼륨 경고는 기존 external 볼륨 재사용) → healthy ~3s. 재배포 후 DB 볼륨 336MB 무손실(ls 실측), 컨테이너 Up (healthy). 전체 소요: 빌드 캐시 포함 수 분 vs 원격 30분+.

## Handoff

## Result
- 2026-12-19T21:37+09:00 — 변경: deploy.ps1 — WSL Docker 빌드+docker save|gzip|load 전송을 기본 경로로, 원격 빌드는 -BuildMode remote 옵션으로 보존. compose에 image 태그 명시로 로컬/원격 빌드 수렴. 검증: 실서버 배포 1회 종단 실행(빌드→save 15.5MB→업로드→load→up→3초 헬스 ok), DB 볼륨 336MB 무손실 실측, 컨테이너 healthy 지속.
