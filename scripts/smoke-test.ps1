# Local runtime smoke test for the Rust port.
# Boots the demo-mode server on an ephemeral port with throwaway data/media
# directories and checks that the core pages and search API answer.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-test.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-test.ps1 -Build
param(
    [int]$Port = 18080,
    [switch]$Build
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$binary = Join-Path $root 'target\debug\blombooru-rs.exe'

if ($Build -or -not (Test-Path $binary)) {
    Write-Host 'Building debug binary...'
    Push-Location $root
    try { cargo build } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
}

$run = Join-Path ([System.IO.Path]::GetTempPath()) ("blombooru-smoke-" + [guid]::NewGuid().ToString('N'))
$data = Join-Path $run 'data'
$media = Join-Path $run 'media'
$log = Join-Path $run 'server.log'
New-Item -ItemType Directory -Force -Path $data, $media | Out-Null

$env:DEMO_MODE = 'true'
$env:HOST = '127.0.0.1'
$env:PORT = "$Port"
$env:DATA_DIR = $data
$env:MEDIA_DIR = $media
$env:FRONTEND_DIR = (Join-Path $root 'frontend')
# Ephemeral demo secret for the throwaway local server (never a real key).
$env:SECRET_KEY = [guid]::NewGuid().ToString('N') + [guid]::NewGuid().ToString('N')
$env:MAX_UPLOAD_MB = '64'
Remove-Item Env:DATABASE_URL -ErrorAction SilentlyContinue

$proc = Start-Process -FilePath $binary -WorkingDirectory $root -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$log.err" -WindowStyle Hidden

function Fail($message) {
    Write-Host "FAIL: $message" -ForegroundColor Red
    exit 1
}

try {
    $base = "http://127.0.0.1:$Port"
    $ready = $false
    for ($i = 0; $i -lt 120; $i++) {
        if ($proc.HasExited) {
            Write-Host (Get-Content $log -Raw -ErrorAction SilentlyContinue)
            Write-Host (Get-Content "$log.err" -Raw -ErrorAction SilentlyContinue)
            Fail 'server exited before becoming ready'
        }
        try {
            $response = Invoke-WebRequest -Uri "$base/api/health" -UseBasicParsing -TimeoutSec 2
            if ($response.StatusCode -eq 200) { $ready = $true; break }
        } catch { Start-Sleep -Milliseconds 250 }
    }
    if (-not $ready) { Fail 'server did not become ready within 30s' }

    $checks = @(
        @{ Name = 'home';                 Path = '/'; }
        @{ Name = 'login';                Path = '/login'; }
        @{ Name = 'instance-info';        Path = '/api/instance-info'; }
        @{ Name = 'health';               Path = '/api/health'; }
        @{ Name = 'search plain';         Path = '/api/search?q=cat'; }
        @{ Name = 'search qualifiers';    Path = '/api/search?q=rating%3As+width%3A%3E100+-child%3Aany+order%3Arandom%3A42'; }
        @{ Name = 'search wildcards';     Path = '/api/search?q=*eye*+?girl+filename%3A*.png'; }
        @{ Name = 'search counts';        Path = '/api/search?q=tagcount%3A%3E2+gentags%3A%3C10'; }
        @{ Name = 'syntax guide';         Path = '/api/search/syntax-guide'; }
        @{ Name = 'qualifier autocomplete'; Path = '/api/search/qualifier-autocomplete?q=width'; }
        @{ Name = 'media list';           Path = '/api/media/'; }
        @{ Name = 'albums tree';          Path = '/api/albums/tree'; }
        @{ Name = 'near duplicates';      Path = '/api/admin/near-duplicates'; }
    )

    $failed = 0
    foreach ($check in $checks) {
        try {
            $r = Invoke-WebRequest -Uri ($base + $check.Path) -UseBasicParsing -TimeoutSec 15
            if ($r.StatusCode -eq 200) {
                Write-Host ("PASS  {0,-24} {1}" -f $check.Name, $r.StatusCode)
            } else {
                Write-Host ("FAIL  {0,-24} {1}" -f $check.Name, $r.StatusCode) -ForegroundColor Red
                $failed++
            }
        } catch {
            $status = $_.Exception.Response.StatusCode.value__
            Write-Host ("FAIL  {0,-24} HTTP {1}: {2}" -f $check.Name, $status, $_.Exception.Message) -ForegroundColor Red
            $failed++
        }
    }

    if ($failed -gt 0) { Fail "$failed smoke check(s) failed" }
    Write-Host "PASS: $($checks.Count) smoke checks" -ForegroundColor Green
}
finally {
    if ($proc -and -not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 300
    }
    Remove-Item -Recurse -Force $run -ErrorAction SilentlyContinue
}
