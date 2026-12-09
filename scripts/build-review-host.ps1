param()

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$rustRoot = Join-Path $projectRoot 'rust'
$targetRoot = Join-Path $rustRoot 'target'
$outputRoot = Join-Path $projectRoot 'dist\EawReview'

Push-Location -LiteralPath $rustRoot
try {
    & cargo build --release --locked --target-dir $targetRoot --package eaw-review
    if ($LASTEXITCODE -ne 0) { throw 'Could not build EaWReview.exe.' }
} finally { Pop-Location }

New-Item -ItemType Directory -Force -Path $outputRoot | Out-Null
$output = Join-Path $outputRoot 'EaWReview.exe'
Copy-Item -LiteralPath (Join-Path $targetRoot 'release\eaw-review.exe') -Destination $output -Force
$oldLoader = Join-Path $outputRoot 'WebView2Loader.dll'
if (Test-Path -LiteralPath $oldLoader -PathType Leaf) { Remove-Item -LiteralPath $oldLoader -Force }
Write-Output "[review-host] $output"
