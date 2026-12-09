param()

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'hash-utils.ps1')
$node = (Get-Command node.exe -ErrorAction Stop).Source
$runtimeCheck = Join-Path $PSScriptRoot 'check-node-runtime.mjs'
& $node $runtimeCheck
if ($LASTEXITCODE -ne 0) { throw 'Refusing to package an unsafe Node.js runtime.' }
$version = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
if ($version -cnotmatch '^\d+\.\d+\.\d+-beta\.\d+$') { throw "Invalid client version: $version" }
$nodeLicense = Join-Path (Split-Path -Parent $node) 'LICENSE'
if (-not (Test-Path -LiteralPath $nodeLicense -PathType Leaf)) { throw "Bundled Node.js license is missing: $nodeLicense" }
$rustRoot = Join-Path $projectRoot 'rust'
$targetRoot = Join-Path $rustRoot 'target'
Push-Location -LiteralPath $rustRoot
try {
    & cargo build --release --locked --target-dir $targetRoot --package eaw-cli
    if ($LASTEXITCODE -ne 0) { throw 'Could not build eaw-hub.exe.' }
} finally { Pop-Location }
$reviewHost = Join-Path $projectRoot 'dist\EawReview\EaWReview.exe'
if (-not (Test-Path -LiteralPath $reviewHost -PathType Leaf)) { throw 'Build EaWReview.exe with npm run build:review first.' }
$distRoot = [System.IO.Path]::GetFullPath((Join-Path $projectRoot 'dist'))
$packageRoot = [System.IO.Path]::GetFullPath((Join-Path $distRoot "EaW-Hub-Client-$version"))
if (-not $packageRoot.StartsWith($distRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to rebuild a package outside dist: $packageRoot"
}
if (Test-Path -LiteralPath $packageRoot) { Remove-Item -LiteralPath $packageRoot -Recurse -Force }
New-Item -ItemType Directory -Path $packageRoot -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $packageRoot 'apps'), (Join-Path $packageRoot 'packages') -Force | Out-Null

Copy-Item -LiteralPath $node -Destination (Join-Path $packageRoot 'node.exe')
& (Join-Path $packageRoot 'node.exe') $runtimeCheck
if ($LASTEXITCODE -ne 0) { throw 'Packaged Node.js failed the security baseline.' }
Copy-Item -LiteralPath $nodeLicense -Destination (Join-Path $packageRoot 'THIRD-PARTY-NODE-LICENSE.txt')
Copy-Item -LiteralPath (Join-Path $projectRoot 'LICENSE') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'THIRD_PARTY_NOTICES.md') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'apps\agent') -Destination (Join-Path $packageRoot 'apps\agent') -Recurse
Copy-Item -LiteralPath (Join-Path $projectRoot 'packages\shared') -Destination (Join-Path $packageRoot 'packages\shared') -Recurse
New-Item -ItemType Directory -Path (Join-Path $packageRoot 'node_modules') -Force | Out-Null
# Agent executes only these production packages. Monaco and build tooling are already
# bundled into review-web and must not inflate the redistributable client.
foreach ($moduleName in @('isomorphic.js', 'lib0', 'ws', 'yjs')) {
    $moduleSource = Join-Path (Join-Path $projectRoot 'node_modules') $moduleName
    if (-not (Test-Path -LiteralPath $moduleSource -PathType Container)) {
        throw "Runtime dependency is missing: $moduleSource"
    }
    Copy-Item -LiteralPath $moduleSource -Destination (Join-Path $packageRoot 'node_modules') -Recurse
}
New-Item -ItemType Directory -Path (Join-Path $packageRoot 'scripts') -Force | Out-Null
foreach ($scriptName in @(
    'start-agent-ui.ps1',
    'start-hub.ps1',
    'agent-status.ps1',
    'agent-network.ps1',
    'cli-access-ui.ps1',
    'hash-utils.ps1',
    'check-node-runtime.mjs',
    'update-client.ps1',
    'client-update-ui.ps1',
    'client-update-transfer.ps1',
    'repository-sync-ui.ps1',
    'ui-language.ps1',
    'start-review.ps1',
    'credential-store.ps1',
    'install-client.ps1',
    'install-codex.ps1',
    'server-admin-ui.ps1',
    'admin-audit-ui.ps1',
    'backup-server.ps1',
    'install-backup-task.ps1',
    'backup-schedule.ps1',
    'set-backup-passphrase.ps1',
    'manage-server.mjs'
)) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $scriptName) `
        -Destination (Join-Path (Join-Path $packageRoot 'scripts') $scriptName)
}
$reviewRoot = Join-Path $packageRoot 'review'
New-Item -ItemType Directory -Path $reviewRoot -Force | Out-Null
Copy-Item -LiteralPath $reviewHost -Destination $reviewRoot
Copy-Item -LiteralPath (Join-Path $targetRoot 'release\eaw-hub.exe') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'VERSION') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Agent.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Review.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'eaw-hub.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Admin.cmd') -Destination $packageRoot
Copy-Item -LiteralPath (Join-Path $projectRoot 'Launch EaW Hub Team Management.cmd') -Destination $packageRoot
[System.IO.File]::WriteAllText(
    (Join-Path $packageRoot 'Install EaW Hub Client.cmd'),
    "@echo off`r`npowershell.exe -NoProfile -ExecutionPolicy Bypass -File `"%~dp0scripts\install-client.ps1`"`r`npause`r`n",
    [System.Text.Encoding]::ASCII)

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
