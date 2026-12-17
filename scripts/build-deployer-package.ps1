param()

$ErrorActionPreference = 'Stop'
$projectRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
. (Join-Path $PSScriptRoot 'hash-utils.ps1')
$rustRoot = Join-Path $projectRoot 'rust'
$targetRoot = Join-Path $rustRoot 'target'
Push-Location -LiteralPath $rustRoot
try {
    & cargo build --release --locked --target-dir $targetRoot --package eaw-deployer --package eaw-review
    if ($LASTEXITCODE -ne 0) { throw 'Could not build eaw-deployer.exe and eaw-review.exe.' }
} finally { Pop-Location }
$deployerExecutable = Join-Path $targetRoot 'release\eaw-deployer.exe'
$reviewHostExecutable = Join-Path $targetRoot 'release\eaw-review.exe'
$distRoot = Join-Path $projectRoot 'dist'
$version = ([IO.File]::ReadAllText((Join-Path $projectRoot 'VERSION'))).Trim()
$packageRoot = Join-Path $distRoot "EaW-Hub-Deployer-$version"
$archivePath = "$packageRoot.zip"
$checksumPath = "$archivePath.sha256"
if (-not ([IO.Path]::GetFullPath($packageRoot)).StartsWith(([IO.Path]::GetFullPath($distRoot)) + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Refusing to create a deployer package outside dist.'
}
if (Test-Path -LiteralPath $packageRoot) { Remove-Item -LiteralPath $packageRoot -Recurse -Force }
if (Test-Path -LiteralPath $archivePath) { Remove-Item -LiteralPath $archivePath -Force }
if (Test-Path -LiteralPath $checksumPath) { Remove-Item -LiteralPath $checksumPath -Force }
New-Item -ItemType Directory -Path $packageRoot -Force | Out-Null

Copy-Item -LiteralPath $deployerExecutable -Destination $packageRoot
$reviewRoot = Join-Path $packageRoot 'review'
New-Item -ItemType Directory -Path $reviewRoot -Force | Out-Null
Copy-Item -LiteralPath $reviewHostExecutable -Destination (Join-Path $reviewRoot 'EaWReview.exe')
foreach ($relative in @('Dockerfile', 'package.json', 'package-lock.json', 'VERSION', 'LICENSE', 'THIRD_PARTY_NOTICES.md', 'Launch EaW Hub Deployer.cmd')) {
    Copy-Item -LiteralPath (Join-Path $projectRoot $relative) -Destination (Join-Path $packageRoot $relative)
}
foreach ($relative in @('apps\server', 'packages\shared')) {
    $destination = Join-Path $packageRoot $relative
    New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $projectRoot $relative) -Destination $destination -Recurse
}
$deployDestination = Join-Path $packageRoot 'deploy'
New-Item -ItemType Directory -Path $deployDestination -Force | Out-Null
foreach ($file in Get-ChildItem -LiteralPath (Join-Path $projectRoot 'deploy') -File) {
    if (($file.Name -in @('.env', 'docker-compose.override.yml', 'docker-compose.override.yaml', 'compose.override.yml', 'compose.override.yaml')) -or $file.Name -like '*.log' -or $file.Name -like '*.tmp') { continue }
    Copy-Item -LiteralPath $file.FullName -Destination $deployDestination
}
New-Item -ItemType Directory -Path (Join-Path $packageRoot 'scripts') -Force | Out-Null
foreach ($scriptName in @('manage-server.mjs', 'check-node-runtime.mjs')) {
    Copy-Item -LiteralPath (Join-Path $projectRoot "scripts\$scriptName") -Destination (Join-Path $packageRoot 'scripts')
}
Compress-Archive -Path (Join-Path $packageRoot '*') -DestinationPath $archivePath -CompressionLevel Optimal
$archiveHash = (Get-EawFileSha256 -LiteralPath $archivePath).ToLowerInvariant()
[IO.File]::WriteAllText($checksumPath, "$archiveHash  $([IO.Path]::GetFileName($archivePath))`n", [Text.Encoding]::ASCII)
Write-Output "[deployer-package] $packageRoot"
Write-Output "[deployer-archive] $archivePath"
Write-Output "[deployer-checksum] $checksumPath"
