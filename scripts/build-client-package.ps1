param()

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'hash-utils.ps1')
$version = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
if ($version -cnotmatch '^\d+\.\d+\.\d+-beta\.\d+(?:-rs)?$') { throw "Invalid client version: $version" }
$rustRoot = Join-Path $projectRoot 'rust'
$targetRoot = Join-Path $rustRoot 'target'
Push-Location -LiteralPath $rustRoot
try {
    & cargo build --release --locked --target-dir $targetRoot --package eaw-cli --package eaw-agent
    if ($LASTEXITCODE -ne 0) { throw 'Could not build eaw-hub.exe and eaw-agent.exe.' }
} finally { Pop-Location }
$reviewHost = Join-Path $projectRoot 'dist\EawReview\EaWReview.exe'
if (-not (Test-Path -LiteralPath $reviewHost -PathType Leaf)) { throw 'Build EaWReview.exe with npm run build:review first.' }
$reviewWebSource = Join-Path $projectRoot 'apps\agent\review-web'
if (-not (Test-Path -LiteralPath (Join-Path $reviewWebSource 'index.html') -PathType Leaf)) {
    throw 'Build review-web with npm run build:review first.'
}
$agentExecutable = Join-Path $targetRoot 'release\eaw-agent.exe'
$cliExecutable = Join-Path $targetRoot 'release\eaw-hub.exe'
$clientMetadataJson = (& $agentExecutable --client-metadata | Out-String).Trim()
if ($LASTEXITCODE -ne 0) { throw 'eaw-agent.exe failed --client-metadata.' }
$clientMetadata = $clientMetadataJson | ConvertFrom-Json
if ([string]$clientMetadata.version -cne $version -or [int]$clientMetadata.protocol -le 0) {
    throw "eaw-agent.exe metadata ($($clientMetadata.version), protocol $($clientMetadata.protocol)) does not match VERSION ($version)."
}

$distRoot = [System.IO.Path]::GetFullPath((Join-Path $projectRoot 'dist'))
$packageRoot = [System.IO.Path]::GetFullPath((Join-Path $distRoot "EaW-Hub-Client-$version"))
if (-not $packageRoot.StartsWith($distRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to rebuild a package outside dist: $packageRoot"
}
if (Test-Path -LiteralPath $packageRoot) { Remove-Item -LiteralPath $packageRoot -Recurse -Force }
New-Item -ItemType Directory -Path $packageRoot -Force | Out-Null

Copy-Item -LiteralPath (Join-Path $projectRoot 'LICENSE') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'THIRD_PARTY_NOTICES.md') -Destination $packageRoot
Copy-Item -LiteralPath $reviewWebSource -Destination (Join-Path $packageRoot 'review-web') -Recurse
# Transitional 1-release stub so an already-running v0.8.9-beta.6 PowerShell updater
# can still read PROTOCOL_VERSION after Inno Setup replaces the installation.
$legacyConstantsDir = Join-Path $packageRoot 'packages\shared\src'
New-Item -ItemType Directory -Path $legacyConstantsDir -Force | Out-Null
[System.IO.File]::WriteAllText(
    (Join-Path $legacyConstantsDir 'constants.mts'),
    "export const PROTOCOL_VERSION = $([int]$clientMetadata.protocol);`n",
    [System.Text.UTF8Encoding]::new($false))
$reviewRoot = Join-Path $packageRoot 'review'
New-Item -ItemType Directory -Path $reviewRoot -Force | Out-Null
Copy-Item -LiteralPath $reviewHost -Destination $reviewRoot
Copy-Item -LiteralPath $agentExecutable -Destination $packageRoot
Copy-Item -LiteralPath $cliExecutable -Destination $packageRoot
[System.IO.File]::WriteAllText(
    (Join-Path $packageRoot 'client-metadata.json'),
    ($clientMetadataJson + "`n"),
    [System.Text.UTF8Encoding]::new($false))
Copy-Item -LiteralPath (Join-Path $projectRoot 'VERSION') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Agent.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Review.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'eaw-hub.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Admin.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Team Management.cmd') -Destination $packageRoot

$archivePath = [System.IO.Path]::GetFullPath((Join-Path $distRoot "EaW-Hub-Client-$version.zip"))
$checksumPath = "$archivePath.sha256"
if (-not $archivePath.StartsWith($distRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to create an archive outside dist: $archivePath"
}
Compress-Archive -Path (Join-Path $packageRoot '*') -DestinationPath $archivePath -CompressionLevel Optimal -Force
$archiveHash = (Get-EawFileSha256 -LiteralPath $archivePath).ToLowerInvariant()
[System.IO.File]::WriteAllText($checksumPath, "$archiveHash  $([System.IO.Path]::GetFileName($archivePath))`n", [System.Text.Encoding]::ASCII)
Write-Output "[client-package] $packageRoot"
Write-Output "[client-archive] $archivePath"
Write-Output "[client-checksum] $checksumPath"
