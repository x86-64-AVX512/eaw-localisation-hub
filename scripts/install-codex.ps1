param(
    [ValidateSet('english', 'russian')][string]$Language = 'english'
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$agent = @('eaw-agent.exe', 'rust\target\release\eaw-agent.exe', 'rust\target\debug\eaw-agent.exe') |
    ForEach-Object { Join-Path $root $_ } |
    Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if (-not $agent) { throw 'Build or reinstall eaw-agent.exe.' }
& $agent install-codex --language $Language
exit $LASTEXITCODE
