param(
    [string]$Target = "x86_64-unknown-linux-gnu"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$package = Join-Path $root "dist/blombooru"
$binary = Join-Path $root "target/$Target/release/blombooru-rs"

if (-not (Test-Path $binary)) {
    throw "Linux binary not found at $binary. Run scripts/build-linux.ps1 first."
}

if (Test-Path $package) { Remove-Item $package -Recurse -Force }
New-Item -ItemType Directory -Path $package | Out-Null

# Runtime assets only: the binary is prebuilt, so no Rust source, Cargo files,
# or source-build Containerfile are shipped. Installers use root-level units.
Copy-Item (Join-Path $root 'frontend') (Join-Path $package 'frontend') -Recurse
Copy-Item (Join-Path $root 'migrations') (Join-Path $package 'migrations') -Recurse

$flatFiles = @(
    '.dockerignore',
    'blombooru-db.container',
    'blombooru-gpu.build',
    'blombooru-gpu.container',
    'blombooru-postgres.container',
    'blombooru.build',
    'blombooru.container',
    'blombooru.network',
    'compose.yaml',
    'deploy-quadlet.sh',
    'install-postgres-gpu.sh',
    'install-postgres.sh',
    'install-quadlet.sh',
    'LICENSE',
    'ACKNOWLEDGEMENTS.md',
    'backup.sh',
    'migrate-from-python.sh',
    'blombooru-backup.service',
    'blombooru-backup.timer',
    'README-LINUX.md',
    'IMPORT_FROM_BLOMBOORU.md',
    'run.sh',
    'start.sh',
    'UPDATE.md'
)
foreach ($name in $flatFiles) {
    $source = Join-Path $root "deploy/$name"
    if (-not (Test-Path $source)) {
        $source = Join-Path $root $name
    }
    if (Test-Path $source) { Copy-Item $source $package -Force }
}

# Prebuilt-binary Containerfiles (include libheif-examples for HEIC support).
Copy-Item (Join-Path $root 'Containerfile.prebuilt') (Join-Path $package 'Containerfile') -Force
Copy-Item (Join-Path $root 'Containerfile.gpu.prebuilt') (Join-Path $package 'Containerfile.gpu') -Force
Copy-Item (Join-Path $root 'docs\INSTALL_LINUX_PODMAN.md') $package -Force
Copy-Item (Join-Path $root '.env.example') (Join-Path $package '.env.example') -Force
Copy-Item $binary (Join-Path $package 'blombooru-rs')

Get-Item $binary, (Join-Path $package 'blombooru-rs') | Select-Object FullName, Length
Write-Output "Containerfile: prebuilt-binary image (no Rust build on Linux)"
Write-Output "Ready-to-copy app folder: $package"
Write-Output "Copy this folder as /srv/blombooru/app on Linux."
Write-Output "Then run: cd /srv/blombooru/app && sh deploy-quadlet.sh"
