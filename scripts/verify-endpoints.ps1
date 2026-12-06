$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$source = (Get-ChildItem (Join-Path $root 'src') -Recurse -File -Include *.rs | Get-Content -Raw) -join "`n"

$endpoints = @(
  '/api/acknowledgements','/api/admin/api-keys','/api/admin/builtin-themes',
  '/api/admin/backup/full','/api/admin/backup/media','/api/admin/backup/tags',
  '/api/admin/bulk-create-tags','/api/admin/cleanup-aliased-tags','/api/admin/clear-tags',
  '/api/admin/custom-themes','/api/admin/custom-themes/import','/api/admin/generate-missing-thumbnails',
  '/api/admin/import-tags-csv','/api/admin/import/full','/api/admin/keybindings',
  '/api/admin/keybindings/reset','/api/admin/languages','/api/admin/login',
  '/api/admin/maintenance/status','/api/admin/media-stats','/api/admin/near-duplicates',
  '/api/admin/near-duplicates/backfill','/api/admin/regenerate-all-thumbnails',
  '/api/admin/relink-media','/api/admin/scan-media','/api/admin/settings',
  '/api/admin/shared-tags/status','/api/admin/shared-tags/sync',
  '/api/admin/simulate-apply-aliases','/api/admin/simulate-apply-tag-ratings',
  '/api/admin/stats','/api/admin/tag-stats','/api/admin/tags/bulk-category',
  '/api/admin/tags/bulk-rating','/api/admin/tags/{id}','/api/admin/test-redis',
  '/api/admin/test-shared-tag-db','/api/admin/themes','/api/admin/toggle-admin-mode',
  '/api/admin/transcode-media','/api/admin/transcode-media/status',
  '/api/admin/update-admin-password','/api/admin/update-admin-username',
  '/api/ai-tagger/predict-batch','/api/ai-tagger/predict-stream','/api/ai-tagger/settings',
  '/api/ai-tagger/status','/api/albums','/api/albums/prune','/api/albums/recalculate',
  '/api/albums/reorder','/api/albums/stats','/api/albums/tree',
  '/api/booru-config/','/api/booru-config/test-proxy','/api/changelog',
  '/api/changelog/acknowledge','/api/instance-info','/api/media/','/api/media/archive-chunk',
  '/api/media/batch','/api/media/batch-metadata','/api/media/bulk-update-ratings',
  '/api/media/bulk-update-tags','/api/media/extract-archive','/api/media/preview-description',
  '/api/media/upload-chunk','/api/media/url-import/fetch','/api/media/url-import/proxy',
  '/api/media/{id}/update-from-source','/api/search','/api/search/qualifier-autocomplete',
  '/api/shared/{uuid}','/api/shared/{uuid}/file','/api/shared/{uuid}/metadata',
  '/api/shared/{uuid}/status','/api/system/update/check','/api/system/update/perform',
  '/api/tag-implications/','/api/tag-implications/expand','/api/tags/',
  '/api/tags/batch-resolve-combined','/api/tags/batch-validate','/api/uploads/sessions',
  '/api/uploads/sessions/{session_id}/untracked-files'
)

$missing = @()
foreach ($endpoint in $endpoints) {
    $relative = $endpoint -replace '^\/api', ''
    $parts = $relative.Trim('/') -split '/'
    $candidates = @($relative)
    if ($parts.Count -ge 2) { $candidates += ($parts[1..($parts.Count - 1)] -join '/') }
    if ($parts.Count -ge 2) { $candidates += ($parts[0..1] -join '/') }
    $found = $false
    foreach ($candidate in $candidates) {
        if ($candidate.Length -ge 4 -and $source -match [regex]::Escape($candidate)) {
            $found = $true
            break
        }
    }
    if (-not $found) { $missing += $endpoint }
}

Write-Output "Checked $($endpoints.Count) frontend endpoints"
if ($missing.Count -eq 0) {
    Write-Output 'PASS: every endpoint appears in a Rust route or compat handler'
} else {
    Write-Output "MISSING ($($missing.Count)):"
    $missing | ForEach-Object { Write-Output "  $_" }
    exit 1
}
