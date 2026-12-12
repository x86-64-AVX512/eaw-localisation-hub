param()

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'hash-utils.ps1')
$version = ([IO.File]::ReadAllText((Join-Path $projectRoot 'VERSION'))).Trim()
$packageRoot = Join-Path $projectRoot "dist\EaW-Hub-Deployer-$version"
$archivePath = "$packageRoot.zip"
$checksumPath = "$archivePath.sha256"
$required = @(
    'eaw-deployer.exe',
    'scripts\check-node-runtime.mjs',
    'VERSION', 'LICENSE', 'THIRD_PARTY_NOTICES.md',
    'Launch EaW Hub Deployer.cmd',
    'apps\server\src\main.mjs',
    'packages\shared\src\constants.mts', 'scripts\deploy-server-ui.ps1',
    'packages\shared\src\ui-language.mts', 'packages\shared\src\document-permissions.mts',
    'packages\shared\locales\en.json', 'scripts\ui-language.ps1',
    'apps\server\src\document-actor.mjs',
    'scripts\manage-server.mjs', 'deploy\Dockerfile.incremental'
)
foreach ($relative in $required) {
    if (-not (Test-Path -LiteralPath (Join-Path $packageRoot $relative))) {
        throw "Deployer package is missing $relative"
    }
}
foreach ($forbidden in @(
    'node.exe', 'node_modules', 'THIRD-PARTY-NODE-LICENSE.txt', 'apps\deployer',
    'deploy\.env', 'deploy\backups', 'deploy\rollbacks',
    'deploy\docker-compose.override.yml', 'deploy\docker-compose.override.yaml',
    'deploy\compose.override.yml', 'deploy\compose.override.yaml'
)) {
    if (Test-Path -LiteralPath (Join-Path $packageRoot $forbidden)) {
        throw "Deployer package contains forbidden runtime or private state: $forbidden"
    }
}
if (-not (Test-Path -LiteralPath $archivePath -PathType Leaf)) { throw "Deployer archive is missing: $archivePath" }
if ((Get-Item -LiteralPath $archivePath).Length -lt 500KB) { throw 'Deployer archive is unexpectedly small.' }
if (-not (Test-Path -LiteralPath $checksumPath -PathType Leaf)) { throw "Deployer checksum is missing: $checksumPath" }
$expectedHash = ((Get-Content -LiteralPath $checksumPath -Raw) -split '\s+')[0]
$actualHash = Get-EawFileSha256 -LiteralPath $archivePath
if ($expectedHash -ne $actualHash) { throw 'Deployer archive checksum does not match.' }
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::OpenRead($archivePath)
try {
    $entry = $archive.Entries | Where-Object { $_.FullName.Replace('\', '/') -ceq 'eaw-deployer.exe' }
    if (-not $entry -or $entry.Length -le 0) { throw 'Deployer archive is missing eaw-deployer.exe.' }
    if ($archive.Entries | Where-Object { $_.Name -ieq 'node.exe' }) {
        throw 'Deployer archive must not contain node.exe.'
    }
    if ($archive.Entries | Where-Object { $_.FullName.Replace('\', '/') -like 'node_modules/*' }) {
        throw 'Deployer archive must not contain node_modules.'
    }
} finally { $archive.Dispose() }
$help = (& (Join-Path $packageRoot 'eaw-deployer.exe') --help | Out-String)
if ($LASTEXITCODE -ne 0 -or $help -notmatch '^Usage: eaw-deployer ') {
    throw 'Packaged eaw-deployer.exe failed its help command.'
}
Write-Output "[deployer-package-smoke] verified $($required.Count) required artifact(s), 0 Node.js artifacts"
