param(
    [Parameter(Mandatory = $true)][string]$Server,
    [string]$Destination = (Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'EaW Hub Backups'),
    [ValidateRange(1, 365)][int]$Keep = 14,
    [string]$CredentialTarget = '',
    [string]$AdminToken = '',
    [string]$PassphraseCredentialTarget = 'EaWLocalisationHub.BackupPassphrase'
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$agent = @('eaw-agent.exe', 'rust\target\release\eaw-agent.exe', 'rust\target\debug\eaw-agent.exe') |
    ForEach-Object { Join-Path $root $_ } |
    Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if (-not $agent) { throw 'Build or reinstall eaw-agent.exe.' }
. (Join-Path $PSScriptRoot 'credential-store.ps1')
$temporary = $null
$encoding = [Console]::OutputEncoding
try {
    # Old automation can still pass -AdminToken. Only the target identifier
    # crosses the process boundary, never the secret or its environment.
    if (-not [string]::IsNullOrWhiteSpace($AdminToken)) {
        $temporary = 'EaWLocalisationHub.Backup.Once.' + [Guid]::NewGuid().ToString('N')
        Set-EawHubCredential -Target $temporary -UserName 'EaW Hub backup' -Secret $AdminToken
        $CredentialTarget = $temporary
    }
    $arguments = @('backup-run', '--server', $Server, '--destination', $Destination,
        '--keep', $Keep, '--passphrase-target', $PassphraseCredentialTarget)
    if ($CredentialTarget) { $arguments += @('--credential-target', $CredentialTarget) }
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $ErrorActionPreference = 'Continue'
    $lines = @(& $agent @arguments 2>&1)
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0) { throw ($lines -join ' ') }
    ($lines -join '') | ConvertFrom-Json
} finally {
    [Console]::OutputEncoding = $encoding
    if ($temporary) { Remove-EawHubCredential -Target $temporary }
}
