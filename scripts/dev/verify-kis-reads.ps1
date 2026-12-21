<#
.SYNOPSIS
    실전 도메인에서 잔고(TTTC8434R)·당일체결(TTTC0081R) 조회를 실측한다 (읽기 전용).

.DESCRIPTION
    카드 '잔고·당일체결 REST 실증'의 오너 런처. 주문이 나갈 수 없는 GET 조회만 한다.
    키/시크릿은 마스킹 입력, 화면 출력 없음. 토큰은 이 세션에서만 쓰고 저장하지 않는다.
    출력되는 원시 JSON 형상(필드명·rt_cd·output1/output2·tr_cont 헤더)을 그대로
    회신하면 위키 실측 기록으로 승격한다.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\dev\verify-kis-reads.ps1
#>
$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
# UTF-8 응답의 msg1이 콘솔 코드페이지로 깨지지 않게.
[Console]::OutputEncoding = [Text.Encoding]::UTF8

function Read-Masked([string]$Prompt) {
    $sec = Read-Host -Prompt $Prompt -AsSecureString
    $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($sec)
    $plain = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)
    [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
    $plain
}

$base = "https://openapi.koreainvestment.com:9443"

$appKey = Read-Masked "실전 AppKey"
$appSecret = Read-Masked "실전 AppSecret"
$account = Read-Host "계좌번호 (10자리, 하이픈 포함 가능)"
$digits = ($account -replace '\D', '')
if ($digits.Length -ne 10) { Write-Error "계좌번호는 10자리여야 합니다."; exit 1 }
$cano = $digits.Substring(0, 8)
$prdt = $digits.Substring(8, 2)

# -- 1. 토큰 발급 (1회) --
$tokenBody = @{ grant_type = "client_credentials"; appkey = $appKey; appsecret = $appSecret } | ConvertTo-Json
$token = Invoke-RestMethod -Method Post -Uri "$base/oauth2/tokenP" -ContentType "application/json" -Body $tokenBody -TimeoutSec 20
Write-Host "token: OK (expires $($token.access_token_token_expired) KST)" -ForegroundColor Green
$h = @{
    authorization = "Bearer $($token.access_token)"
    appkey        = $appKey
    appsecret     = $appSecret
    custtype      = "P"
}

# -- 2. 잔고조회 TTTC8434R --
Write-Host ""
Write-Host "== 잔고조회 TTTC8434R (CANO=$cano-** ==" -ForegroundColor Cyan
$balanceQuery = @{
    CANO = $cano; ACNT_PRDT_CD = $prdt; AFHR_FLPR_YN = "N"; OFL_YN = ""
    INQR_DVSN = "02"; UNPR_DVSN = "01"; FUND_STTL_ICLD_YN = "N"
    FNCG_AMT_AUTO_RDPT_YN = "N"; PRCS_DVSN = "00"
    CTX_AREA_FK100 = ""; CTX_AREA_NK100 = ""
}
try {
    $resp = Invoke-WebRequest -UseBasicParsing -Method Get -Uri "$base/uapi/domestic-stock/v1/trading/inquire-balance" `
        -Headers ($h + @{ tr_id = "TTTC8434R" }) -Body $balanceQuery -TimeoutSec 20
    Write-Host "HTTP $($resp.StatusCode)  tr_cont 헤더: [$($resp.Headers['tr_cont'])]"
    $json = $resp.Content | ConvertFrom-Json
    Write-Host "rt_cd=$($json.rt_cd)  msg_cd=$($json.msg_cd)  msg1=$($json.msg1)"
    Write-Host "output1 행수: $($json.output1.Count)  output2 형태: $(if ($json.output2) { 'object/array 존재' } else { '없음' })"
    if ($json.output1 -and $json.output1.Count -gt 0) {
        Write-Host "output1[0] 필드명 (실측):"
        Write-Host ($json.output1[0].PSObject.Properties.Name -join ', ')
        Write-Host "output1[0] 값 마스킹 출력:"
        $json.output1[0] | ConvertTo-Json -Depth 3
    }
    else { Write-Host "output1: 0행 (보유 없음 — AC1의 0행 형상 실증 케이스)" -ForegroundColor Yellow }
    if ($json.output2) { Write-Host "output2 전체:"; $json.output2 | ConvertTo-Json -Depth 3 }
}
catch {
    Write-Host "잔고조회 실패: $($_.ErrorDetails.Message)" -ForegroundColor Red
}

# -- 3. 당일체결 TTTC0081R (당일 전체, ODNO 미지정) --
$todayKst = (Get-Date).AddHours(9).ToString("yyyyMMdd")
Write-Host ""
Write-Host "== 당일체결 TTTC0081R (INQR_STRT_DT=$todayKst, ODNO 없음) ==" -ForegroundColor Cyan
$ccldQuery = @{
    CANO = $cano; ACNT_PRDT_CD = $prdt
    INQR_STRT_DT = $todayKst; INQR_END_DT = $todayKst
    SLL_BUY_DVSN_CD = "00"; PDNO = ""; CCLD_DVSN = "00"
    INQR_DVSN = "01"; INQR_DVSN_3 = "00"; ORD_GNO_BRNO = ""; ODNO = ""
    INQR_DVSN_1 = ""; CTX_AREA_FK100 = ""; CTX_AREA_NK100 = ""
}
# EXCG_ID_DVSN_CD는 선택 파라미터 — 미지정이 더 넓은 호환(미지정으로 실측).
try {
    $resp = Invoke-WebRequest -UseBasicParsing -Method Get -Uri "$base/uapi/domestic-stock/v1/trading/inquire-daily-ccld" `
        -Headers ($h + @{ tr_id = "TTTC0081R" }) -Body $ccldQuery -TimeoutSec 20
    Write-Host "HTTP $($resp.StatusCode)  tr_cont 헤더: [$($resp.Headers['tr_cont'])]"
    $json = $resp.Content | ConvertFrom-Json
    Write-Host "rt_cd=$($json.rt_cd)  msg_cd=$($json.msg_cd)  msg1=$($json.msg1)"
    Write-Host "output1 행수: $($json.output1.Count)"
    if ($json.output1 -and $json.output1.Count -gt 0) {
        Write-Host "output1[0] 필드명 (실측):"
        Write-Host ($json.output1[0].PSObject.Properties.Name -join ', ')
    }
    else { Write-Host "output1: 0행 (당일 주문 없음 — AC2의 rt_cd=0 형상 실증 케이스)" -ForegroundColor Yellow }
}
catch {
    Write-Host "당일체결 실패: $($_.ErrorDetails.Message)" -ForegroundColor Red
}

Write-Host ""
Write-Host "완료 — 위 출력 전체를 회신하면 위키 승격 + 카드 종결 처리한다." -ForegroundColor Green
