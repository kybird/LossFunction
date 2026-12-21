<#
.SYNOPSIS
    LossFunction 운영 모드를 전환한다 (paper | mock | live).

.DESCRIPTION
    ~/lossfunction/.env 의 TRADING_MODE / PAPER_BACKEND / KIS_ENVIRONMENT /
    LIVE_TRADING_CONFIRMED 를 편집하고 컨테이너를 재생성한다. 모드 게이트는
    여전히 런타임 설정 로드가 최종 심판이다 — 이 스크립트는 요청만 쓴다.

    - paper : MockBroker 즉시 체결 시뮬레이션 (기본값, 안전)
    - mock  : 모의투자 도메인 실주문 파이프라인 (가상 돈, KIS 모의 도메인)
    - live  : 실전 도메인 실주문 — -ConfirmLive 리터럴 플래그 필수

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\deploy\switch-mode.ps1 -Mode paper
    powershell -ExecutionPolicy Bypass -File scripts\deploy\switch-mode.ps1 -Mode mock
    powershell -ExecutionPolicy Bypass -File scripts\deploy\switch-mode.ps1 -Mode live -ConfirmLive
#>
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("paper", "mock", "live")]
    [string]$Mode,
    [string]$HostName = "vault",
    [switch]$ConfirmLive
)

$ErrorActionPreference = "Stop"
$ssh = "C:\Windows\System32\OpenSSH\ssh.exe"

if ($Mode -eq "live" -and -not $ConfirmLive) {
    throw "live 모드는 -ConfirmLive 플래그가 없으면 거부된다 — 실전 주문이 나간다."
}

$env_map = @{
    paper = @{
        TRADING_MODE = "paper"; PAPER_BACKEND = "memory"
        KIS_ENVIRONMENT = "real"; LIVE_TRADING_CONFIRMED = "false"
    }
    mock = @{
        TRADING_MODE = "paper"; PAPER_BACKEND = "kis"
        KIS_ENVIRONMENT = "mock"; LIVE_TRADING_CONFIRMED = "false"
    }
    live = @{
        TRADING_MODE = "live"; PAPER_BACKEND = "kis"
        KIS_ENVIRONMENT = "real"; LIVE_TRADING_CONFIRMED = "true"
    }
}

$target = $env_map[$Mode]
Write-Host "== switching ${HostName} to mode: $Mode"
foreach ($key in $target.Keys) {
    Write-Host "   $key=$($target[$key])"
}

# .env upsert: 키가 있으면 치환, 없으면 추가 — 다른 키는 손대지 않는다.
$setter = ""
foreach ($key in $target.Keys) {
    $setter += "if grep -q '^${key}=' ~/lossfunction/.env 2>/dev/null; then sed -i 's|^${key}=.*|${key}=$($target[$key])|' ~/lossfunction/.env; else echo '${key}=$($target[$key])' >> ~/lossfunction/.env; fi; "
}
& $ssh -o BatchMode=yes $HostName $setter
if ($LASTEXITCODE -ne 0) { throw "env edit failed" }

Write-Host "== recreating container"
& $ssh -o BatchMode=yes $HostName "cd ~/lossfunction && docker compose up -d"
if ($LASTEXITCODE -ne 0) { throw "compose up failed" }

Write-Host "== waiting for health"
$healthy = $false
for ($i = 1; $i -le 15; $i++) {
    Start-Sleep -Seconds 3
    $response = & $ssh -o BatchMode=yes $HostName "curl -s --max-time 3 http://127.0.0.1:18080/healthz" 2>$null
    if ($LASTEXITCODE -eq 0 -and $response -match '"status":\s*"ok"') {
        Write-Host "   healthy after ~$($i * 3)s"
        $healthy = $true
        break
    }
}
if (-not $healthy) {
    & $ssh -o BatchMode=yes $HostName "cd ~/lossfunction && docker compose logs --tail 30"
    throw "health check failed — see logs above (gate refusal prints the reason)"
}

$state = & $ssh -o BatchMode=yes $HostName "curl -s http://127.0.0.1:18080/api/status" 2>$null
Write-Host ""
Write-Host "mode switched: $Mode" -ForegroundColor Green
Write-Host "   $state"
