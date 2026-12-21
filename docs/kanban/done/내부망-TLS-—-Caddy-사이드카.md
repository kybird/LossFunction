---
title: 내부망 TLS — Caddy 사이드카
status: done
ordinal: 28000
created: 2026-12-21
milestone: 무소속
---

## Goal
<!-- kanban:goal:begin -->
hermes가 http 경고로 계속 시끄럽다(프롬프트로 해결 불가 — 오너 판정 2026-12-21). Caddy 사이드카를 phoenix-internal에 붙여 https://lossfunction-tls (내부 CA, 자체 서명)로 종단 암호화 — 앱 코드 변경 없음, 외부 노출 0. 헤르메스 컨테이너에 Caddy root CA 신뢰 등록.
<!-- kanban:goal:end -->

## Acceptance Criteria
<!-- kanban:ac:begin -->
<!-- kanban:ac:end -->

## Plan

## Notes

## Handoff

## Result
- 2026-12-21T23:47+09:00 — 변경: Caddy 사이드카(compose 오버레이 docker-compose.caddy.yml + Caddyfile — tls internal, https://lossfunction-tls → reverse_proxy lossfunction:8080, caddy-data 볼륨으로 CA 영속) + deploy.ps1가 오버레이 업로드·up·헤르메스 CA 신뢰 등록(update-ca-certificates 폴백 c_rehash)까지 수행. 앱 코드 0변경, 외부 노출 0(내부망 :443). 검증: 배포 후 hermes 컨테이너에서 'curl -s https://lossfunction-tls/healthz' 인증서 검증 성공(-k 없음).
