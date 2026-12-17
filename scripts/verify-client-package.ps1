param()

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'hash-utils.ps1')
. (Join-Path $PSScriptRoot 'agent-status.ps1')
$expectedVersion = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
$packageRoot = Join-Path $projectRoot "dist\EaW-Hub-Client-$expectedVersion"
$archivePath = Join-Path $projectRoot "dist\EaW-Hub-Client-$expectedVersion.zip"
$checksumPath = "$archivePath.sha256"
$required = @(
    'LICENSE',
    'THIRD_PARTY_NOTICES.md',
    'VERSION',
    'client-metadata.json',
    'Launch EaW Hub Agent.cmd',
    'Launch EaW Hub Review.cmd',
    'eaw-hub.cmd',
    'eaw-agent.exe',
    'eaw-hub.exe',
    'Launch EaW Hub Admin.cmd',
    'Launch EaW Hub Team Management.cmd',
    'packages\shared\src\constants.mts',
    'review\EaWReview.exe',
    'review-web\index.html',
    'review-web\app.js',
    'review-web\app.css',
    'review-web\editor.worker.js',
    'review-web\spellcheck-worker.js',
    'review-web\syntax-worker.js'
)
foreach ($relative in $required) {
    if (-not (Test-Path -LiteralPath (Join-Path $packageRoot $relative))) {
        throw "Client package is missing $relative"
    }
}
$forbidden = @(
    'node.exe',
    'node_modules',
    'THIRD-PARTY-NODE-LICENSE.txt',
    'apps',
    'scripts',
    'Install EaW Hub Client.cmd',
    'packages\shared\src\ui-language.mts',
    'packages\shared\src\merge.mts',
    'packages\shared\locales',
    'plugin',
    'review\WebView2Loader.dll'
)
foreach ($relative in $forbidden) {
    if (Test-Path -LiteralPath (Join-Path $packageRoot $relative)) {
        throw "Client package must not contain obsolete runtime or PowerShell artifact: $relative"
    }
}
$strayPs1 = Get-ChildItem -LiteralPath $packageRoot -Recurse -Filter '*.ps1' -File
if ($strayPs1) {
    throw "Client package must not contain PowerShell scripts: $($strayPs1.FullName -join ', ')"
}
$version = (Get-Content -LiteralPath (Join-Path $packageRoot 'VERSION') -Raw -Encoding utf8).Trim()
if ($version -ne $expectedVersion) { throw "Unexpected client package version: $version" }
$metadata = Get-EawHubClientStatusMetadata -ProjectRoot $packageRoot
if ($metadata.Version -cne $expectedVersion -or $metadata.Protocol -ne 21) {
    throw "Unexpected packaged client metadata: $($metadata.Version) / protocol $($metadata.Protocol)"
}
$legacyConstants = Get-Content -LiteralPath (Join-Path $packageRoot 'packages\shared\src\constants.mts') -Raw -Encoding utf8
if ($legacyConstants -notmatch 'PROTOCOL_VERSION\s*=\s*21') {
    throw 'Transitional packages\shared\src\constants.mts stub is missing PROTOCOL_VERSION = 21.'
}
if (-not (Test-Path -LiteralPath $archivePath -PathType Leaf)) { throw "Client archive is missing: $archivePath" }
if ((Get-Item -LiteralPath $archivePath).Length -lt 1MB) { throw 'Client archive is unexpectedly small.' }
if (-not (Test-Path -LiteralPath $checksumPath -PathType Leaf)) { throw "Client checksum is missing: $checksumPath" }
$expectedHash = ((Get-Content -LiteralPath $checksumPath -Raw) -split '\s+')[0]
$actualHash = Get-EawFileSha256 -LiteralPath $archivePath
if ($expectedHash -ne $actualHash) { throw 'Client archive checksum does not match.' }
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::OpenRead($archivePath)
try {
    foreach ($executable in @('eaw-agent.exe', 'eaw-hub.exe', 'review/EaWReview.exe')) {
        $entry = $archive.Entries | Where-Object { $_.FullName.Replace('\', '/') -ceq $executable }
        if (-not $entry -or $entry.Length -le 0) { throw "Client archive is missing $executable" }
    }
    foreach ($obsolete in @('WebView2Loader.dll', 'node.exe')) {
        if ($archive.Entries | Where-Object { $_.Name -ieq $obsolete }) {
            throw "Client archive contains an obsolete file: $obsolete"
        }
    }
    if ($archive.Entries | Where-Object { $_.FullName.Replace('\', '/') -like 'node_modules/*' }) {
        throw 'Client archive must not contain node_modules.'
    }
    if ($archive.Entries | Where-Object { $_.Name -ilike '*.ps1' }) {
        throw 'Client archive must not contain PowerShell scripts.'
    }
} finally { $archive.Dispose() }

$agentHelp = (& (Join-Path $packageRoot 'eaw-agent.exe') --help | Out-String)
if ($LASTEXITCODE -ne 0 -or $agentHelp -notmatch '^Usage: eaw-agent ') {
    throw 'Packaged eaw-agent.exe failed its help command.'
}
$agentMeta = (& (Join-Path $packageRoot 'eaw-agent.exe') --client-metadata | Out-String) | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $agentMeta.version -cne $expectedVersion -or [int]$agentMeta.protocol -ne 21) {
    throw 'Packaged eaw-agent.exe returned unexpected client metadata.'
}
$help = & (Join-Path $packageRoot 'eaw-hub.exe') --help --json
if ($LASTEXITCODE -ne 0) { throw 'Packaged eaw-hub.exe failed its help command.' }
$payload = $help | ConvertFrom-Json
if (-not $payload.ok -or $payload.data.help -notmatch '^Usage: eaw-hub ') {
    throw 'Packaged eaw-hub.exe returned an unexpected help response.'
}
Write-Output "[client-package-smoke] verified $($required.Count) required artifact(s), 0 Node.js artifacts, 0 PowerShell scripts"
