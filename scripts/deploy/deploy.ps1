<#
.SYNOPSIS
    LossFunction을 피닉스 VPS(또는 임의 SSH 호스트)에 배포한다.

.DESCRIPTION
    기본(WSL) 경로: WSL Docker로 로컬 빌드 -> docker save|load 전송 ->
    compose up -> 헬스 확인. 1G 박스에서 원격 빌드(30분+, OOM 위험)를
    없앤다(11-24 실측: WSL 수 분). -BuildMode remote 는 레거시 경로 —
    소스 tar 업로드 후 서버에서 compose build. WSL 없는 환경 대비 옵션.
    Windows OpenSSH만 사용하고(피닉스 규칙), 원격 경로는 ~/ 상대경로만
    쓴다. SQLite 데이터 볼륨은 재배포 시 유지된다.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\deploy\deploy.ps1
    powershell -ExecutionPolicy Bypass -File scripts\deploy\deploy.ps1 -BuildMode remote
    powershell -ExecutionPolicy Bypass -File scripts\deploy\deploy.ps1 -HostName vault
#>
param(
    [string]$HostName = "vault",
    [string]$App = "lossfunction",
    [ValidateSet("wsl", "remote")]
    [string]$BuildMode = "wsl",
    [string]$WslDistro = "Ubuntu-24.04",
    [string]$ImageTag = "lossfunction-runtime:latest"
)

$ErrorActionPreference = "Stop"

$ssh = "C:\Windows\System32\OpenSSH\ssh.exe"
$scp = "C:\Windows\System32\OpenSSH\scp.exe"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$remote = "~/$App"

function Invoke-Remote([string]$Command) {
    & $ssh -o BatchMode=yes $HostName $Command
    if ($LASTEXITCODE -ne 0) {
        throw "remote command failed (exit $LASTEXITCODE): $Command"
    }
}

# D:\Project\LossFunction -> /mnt/d/Project/LossFunction
function ConvertTo-WslPath([string]$WindowsPath) {
    $normalized = $WindowsPath -replace '\\', '/'
    if ($normalized -match '^([A-Za-z]):/(.*)$') {
        return "/mnt/$($matches[1].ToLower())/$($matches[2])"
    }
    throw "cannot convert to a WSL path: $WindowsPath"
}

if ($BuildMode -eq "wsl") {
    $wslRoot = ConvertTo-WslPath $root
    $wslTemp = ConvertTo-WslPath $env:TEMP

    Write-Host "== [1/6] building image in WSL ($WslDistro)"
    & wsl -d $WslDistro -- bash -c "cd '$wslRoot' && docker compose build"
    if ($LASTEXITCODE -ne 0) { throw "WSL docker build failed" }

    Write-Host "== [2/6] saving image ($ImageTag)"
    $imageFile = Join-Path $env:TEMP "$App-image.tar.gz"
    if (Test-Path $imageFile) { Remove-Item $imageFile }
    & wsl -d $WslDistro -- bash -c "docker save '$ImageTag' | gzip > '$wslTemp/$App-image.tar.gz'"
    if ($LASTEXITCODE -ne 0) { throw "docker save failed" }
    $size = "{0:N1} MB" -f ((Get-Item $imageFile).Length / 1MB)
    Write-Host "   $imageFile ($size)"

    Write-Host "== [3/6] uploading image and compose file to ${HostName}:$remote"
    & $scp -o BatchMode=yes $imageFile "${HostName}:${App}-image.tar.gz"
    if ($LASTEXITCODE -ne 0) { throw "image upload failed" }
    & $scp -o BatchMode=yes (Join-Path $root "docker-compose.yml") "${HostName}:${App}-compose.yml"
    if ($LASTEXITCODE -ne 0) { throw "compose upload failed" }
    & $scp -o BatchMode=yes (Join-Path $root "Caddyfile") "${HostName}:caddy-Caddyfile"
    if ($LASTEXITCODE -ne 0) { throw "caddyfile upload failed" }
    & $scp -o BatchMode=yes (Join-Path $root "docker-compose.caddy.yml") "${HostName}:caddy-compose.yml"
    if ($LASTEXITCODE -ne 0) { throw "caddy compose upload failed" }
    Remove-Item $imageFile

    Write-Host "== [4/6] loading image on $HostName"
    Invoke-Remote "mkdir -p $remote && mv ~/${App}-compose.yml $remote/docker-compose.yml && mv ~/caddy-Caddyfile $remote/Caddyfile && mv ~/caddy-compose.yml $remote/docker-compose.caddy.yml && gunzip -c ~/${App}-image.tar.gz | docker load && rm ~/${App}-image.tar.gz"
}
else {
    Write-Host "== [1/6] packaging from $root (remote build mode)"
    $tarball = Join-Path $env:TEMP "$App-deploy.tar.gz"
    if (Test-Path $tarball) { Remove-Item $tarball }
    # Absolute path: Git Bash's GNU tar would misread "C:\..." as host:path.
    $tarExe = "C:\Windows\System32\tar.exe"
    if (-not (Test-Path $tarExe)) { $tarExe = "tar.exe" }
    & $tarExe -czf $tarball -C $root docker-compose.yml rust
    if ($LASTEXITCODE -ne 0) { throw "packaging failed" }
    $size = "{0:N1} KB" -f ((Get-Item $tarball).Length / 1KB)
    Write-Host "   $tarball ($size)"

    Write-Host "== [2/6] uploading to ${HostName}:$remote"
    & $scp -o BatchMode=yes $tarball "${HostName}:${App}-deploy.tar.gz"
    if ($LASTEXITCODE -ne 0) { throw "upload failed" }
    Remove-Item $tarball

    Write-Host "== [3/6] extracting and building image on $HostName"
    Invoke-Remote "mkdir -p $remote && tar xzf ~/$App-deploy.tar.gz -C $remote && rm ~/$App-deploy.tar.gz"

    Write-Host "== [4/6] (skipped — image built remotely in [3/6])"
}

Write-Host "== [5/6] starting (SQLite volume preserved)"
# Internal bridge for the hermes agent (same VPS) — create-if-missing and
# best-effort attach; both are idempotent no-ops on repeat deploys.
Invoke-Remote "docker network create phoenix-internal 2>/dev/null; docker network connect phoenix-internal hermes 2>/dev/null; true"
Invoke-Remote "cd $remote && docker compose -f docker-compose.yml -f docker-compose.caddy.yml up -d"
# Trust Caddy's internal root inside hermes so https verifies cleanly.
Invoke-Remote "docker exec lossfunction-tls cat /data/caddy/pki/authorities/local/root.crt 2>/dev/null | docker exec -i hermes sh -c 'mkdir -p /usr/local/share/ca-certificates && cat > /usr/local/share/ca-certificates/lossfunction-internal.crt && (update-ca-certificates 2>/dev/null || c_rehash /etc/ssl/certs 2>/dev/null || true)'; true"

Write-Host "== [6/6] waiting for health endpoint"
$healthy = $false
for ($i = 1; $i -le 15; $i++) {
    Start-Sleep -Seconds 3
    $response = & $ssh -o BatchMode=yes $HostName "curl -s --max-time 3 http://127.0.0.1:18080/healthz" 2>$null
    if ($LASTEXITCODE -eq 0 -and $response -match '"status":\s*"ok"') {
        Write-Host "   healthy after ~$($i * 3)s: $response"
        $healthy = $true
        break
    }
}
if (-not $healthy) {
    & $ssh -o BatchMode=yes $HostName "cd $remote && docker compose logs --tail 30"
    throw "health check failed — see logs above"
}

Write-Host ""
Write-Host "deployed: $HostName ($remote, build: $BuildMode)" -ForegroundColor Green
Write-Host "  status : powershell -File scripts\deploy\status.ps1"
Write-Host "  logs   : powershell -File scripts\deploy\logs.ps1"
Write-Host "  stop   : powershell -File scripts\deploy\stop.ps1"
