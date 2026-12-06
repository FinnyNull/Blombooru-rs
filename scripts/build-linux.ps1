param(
    [string]$Target = "x86_64-unknown-linux-gnu"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    rustup target add $Target
    cargo zigbuild --release --target $Target --bin blombooru-rs
    & (Join-Path $PSScriptRoot 'package-linux.ps1') -Target $Target
} finally {
    Pop-Location
}
