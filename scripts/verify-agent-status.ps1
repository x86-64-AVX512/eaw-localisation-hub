$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'agent-status.ps1')

$expectedVersion = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
$metadata = Get-EawHubClientStatusMetadata -ProjectRoot $projectRoot
if ($metadata.Protocol -ne 21) { throw "Unexpected protocol: $($metadata.Protocol)" }
if ($metadata.Version -ne $expectedVersion) { throw "Unexpected version: $($metadata.Version)" }
if ((Compare-EawHubDisplayVersion -Installed '0.8.9F3' -Recommended '0.8.9-beta.4') -ne -1 -or
    (Compare-EawHubDisplayVersion -Installed '0.8.9-beta.4' -Recommended '0.8.9F4') -ne 0 -or
    (Compare-EawHubDisplayVersion -Installed '0.8.9-beta.7-rs' -Recommended '0.8.9-beta.6') -ne 1 -or
    (Compare-EawHubDisplayVersion -Installed '0.8.9-beta.7-rs' -Recommended '0.8.9-beta.7') -ne 0) {
    throw 'Legacy and beta version comparisons disagree.'
}
if ((Compare-EawHubDisplayVersion -Installed '0.8.4F2' -Recommended '0.8.8F2') -ne -1) {
    throw 'Version comparison did not detect an update.'
}
if ((Compare-EawHubDisplayVersion -Installed '0.8.8F2' -Recommended '0.7.0F1') -ne 1) {
    throw 'Version comparison did not detect a newer client fix level.'
}
if ((Compare-EawHubDisplayVersion -Installed '0.8.8F2' -Recommended '0.8.8F2') -ne 0) {
    throw 'Equal versions must compare as equal.'
}
if ($null -ne (Compare-EawHubDisplayVersion -Installed 'broken' -Recommended '0.8.8F2')) {
    throw 'Malformed versions must not be ordered.'
}
Write-Output "[agent-status-smoke] local=$($metadata.Version), protocol=$($metadata.Protocol)"
