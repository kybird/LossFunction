---
status: active
version_context: "lossfunction runtime/ops + 피닉스 VPS (2026-09)"
tags: [deployment, operations, docker]
aliases: [배포 운영, paper-live-separation, restart-policy, paper-live 분리]
created: 2026-09-14
confidence: 5
---

# 배포와 운영

Docker 단일 컨테이너 + SQLite 볼륨 + PowerShell 배포 스크립트.
배포 대상은 1G RAM VPS(피닉스) — 메모리 상한(150m)과 방화벽 비개방이
기본값이다.

## Paper/Live 분리

- 모드 결정은 `build_broker(settings)` **팩토리가 유일**: paper 기본 =
  메모리 MockBroker(네트워크 0), paper+kis = 모의 도메인, live = 실전
  도메인. 전략/리스크/주문 코드는 `Broker`만 본다.
- live는 설정 로드 단계에서 이중 확인(live_trading_confirmed + real
  도메인) 없으면 거부 — **기동 거부가 정책 시행 메커니즘**. 잘못된
  설정으로 조용히 paper로 폴백하지 않는다.
- 모든 주문/취소 audit trace에 trading_mode + environment 기록.

## 재시작 정책의 실제 의미 (검증됨)

- `restart: unless-stopped`는 **진짜 크래시에만** 작동한다. 검증 방법:
  호스트에서 컨테이너 프로세스 PID에 SIGKILL(`docker inspect -f
  {{.State.Pid}}` + sudo kill -9) → restarts=1 + 헬스 회복 확인.
- `docker stop`/`docker kill`은 의도적 정지로 취급되어 재시작 안 함.
  컨테이너 내부 `kill -9 1`은 PID1 신호 보호로 죽지도 않는다.
  "kill했는데 안 살아난다"는 정책 오류가 아니라 측정 방법 오류.

## 운영 요소

- 헬스: `GET /healthz`(JSON, 모드/브로커/업타임) + `GET /`(HTML 상태
  페이지, SQLite에서 렌더). 컨테이너 HEALTHCHECK 30s.
- 알림: 콘솔 상시 + 웹훅 옵트인(ALERT_WEBHOOK_URL). 이벤트별 중복 억제
  창(기본 30s). **채널 실패는 격리** — 알림 인프라가 거래 경로를
  무너뜨리지 않음.
- 배포: `scripts/deploy/deploy.ps1`(패키징→업로드→원격 빌드→기동→헬스).
  Windows ssh.exe 절대경로 + 원격 ~/ 상대경로(피닉스 규칙).
  **표준 경로(2026-11-24~): WSL Docker 빌드 → docker save|load 전송 → compose up** —
  1코어 1G 박스의 cargo release 원격 빌드(30분+, 실측 미완료 30분 경과)를 개발 머신의
  리눅스 도커(WSL2 Ubuntu, x86_64 — 피닉스와 동일 플랫폼)에서 이미지로 만들어
  `wsl docker save lossfunction-runtime | ssh vault 'docker load'`로 밀어 올린다.
  전송 ~1분·전체 수분. 서버의 ~/lossfunction/.env(자격증명)는 tar 범위 밖이라 보존됨.
  원격 빌드는 WSL 없는 환경용 옵션.
- 복구: 재시작 후 docs/recovery.md 절차(미결제 reconciliation → 잔고
  재구성 → 재구독 → 신규 주문).

## 배포 상태의 재검증

- "배포 완료" 기록을 신뢰하지 않는다 — 재접속 시점에 `docker inspect`
  (Config.Cmd, 이미지 CreatedAt)로 실측한다. 2026-10-02 실측에서 "Rust 배포
  완료" 기록이 옛 Python 컨테이너(`python -m lossfunction.runtime.cli`)로
  뒤집혔다. 헬스 응답 형상은 양쪽 런타임이 동일해 구별 불가였다.
- 시세 시뮬레이션의 가용 요구는 **거래소 시간표가 결정**한다 — 틱은 장중(평일
  09:00-15:30 KST)에만 흐르므로 24/7 서버의 데이터 이득이 없다. 오너 결정
  (2026-10-02): 시뮬레이션은 개발 머신 가동, 피닉스는 장중 무인 수집·실전
  진입 시에만 재개. **(2026-11-23 현실 갱신: 실시세 시뮬레이션 피닉스 상시 배포 —
  15종목 구독·donchian-breakout·MockBroker paper, WS 무음 감시 재접속 내장)**

## Trade-offs

- 금고 서버(Vaultwarden)와 공유 박스: 메모리 상한과 loopback 포트로
  격리. 풀스택 확장 시 별도 인스턴스 필요.

## 제어 엔드포인트 신뢰 경계 (오너 판정 2026-12-20)

- 런타임의 제어 API(`/control/*` — 킬스위치·백필·전략 제어)와 관측 API
  (`/api/status`, `/healthz`)는 **in-app 인증이 없다**. 방어선은 배포가 소유한다:
  1. 호스트 노출은 `127.0.0.1:18080` 루프백 바인딩뿐 (SSH 터널 외 접근 불가).
  2. 컨테이너 간: docker `phoenix-internal` 네트워크(external, deploy.ps1가 멱등
     생성·hermes 편입)에 닿는 컨테이너만 `http://lossfunction:8080` 도달 가능.
- **오너 판정(2026-12-20): 네트워크 경계로 확정** — 단일 테넌트 박스(자기
  컨테이너들만)에서 네트워크 자체가 신뢰 경계다. 토큰 인증은 미실시.
- 재검토 조건: 다른 소유자의 컨테이너가 phoenix-internal에 편입되는 순간 토큰
  인증 카드를 만든다(그때까지 미연기).
- **주문 권한도 같은 경계(2026-12-20 오너 확장 판정)**: `POST /control/order`로
  hermes가 주문을 낼 수 있다 — 전략 루프와 **동일한** Runtime 리스크 게이트
  (킬스위치·노셔널·수량·그로스·일손실)와 동일한 주문·체결·포지션 영속성을 통과하며
  시도마다 `control.order` 감사가 남는다. 두 번째 게이트를 만들지 않는다 — 게이트가
  둘이면 어느 쪽도 정본이 아니다. LLM 에이전트에 주문 권한을 주는 프롬프트 인젝션
  표면은 오너 수용 기록, 킬스위치(`/control/kill-switch`)가 최후 방어.

## Related

[[windows-polluted-service-env]], [[order-lifecycle]], [[fail-loud]]

## Grounding (References)

- docs/raw/2026-09-14.md Case 2 (설정 이중 확인, `hash:8345787`)
- docs/raw/2026-09-14.md Case 9 (paper/live 팩토리, `hash:8c36798`)
- docs/raw/2026-09-14.md Case 18 (배포/헬스, `hash:9d0a6d3`)
- docs/raw/2026-09-14.md Case 19 (알림, `hash:4a2bd72`)
- docs/raw/2026-09-14.md Case 22 (배포 스크립트+재시작 실증, `hash:4f716c5`)
- docs/raw/2026-09-14.md Case 23 (상태 페이지, `hash:22c9209`)
- docs/raw/2026-10-02.md Case 3 (피닉스 재검증 — Python 컨테이너 실측)
- docs/raw/2026-10-02.md Case 4 (배포 타깃 결정 — 개발 머신 우선)
- docs/raw/2026-11-24.md Case 2 (WSL Docker 빌드·save|load 배포 실측, `hash:7288cc6`)
