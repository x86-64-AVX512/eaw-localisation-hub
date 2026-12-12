param(
    [Parameter(Mandatory = $true)][string]$Server,
    [TimeSpan]$At = '03:00:00',
    [string]$Destination = (Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'EaW Hub Backups'),
    [ValidateRange(1, 365)][int]$Keep = 14,
    [string]$TaskName = 'EaW Localisation Hub Backup'
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$agent = @('eaw-agent.exe', 'rust\target\release\eaw-agent.exe', 'rust\target\debug\eaw-agent.exe') |
    ForEach-Object { Join-Path $root $_ } |
    Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if (-not $agent) { throw 'Build or reinstall eaw-agent.exe.' }
. (Join-Path $PSScriptRoot 'backup-schedule.ps1')
[void](Get-EawBackupTriggerTime -At $At)
& $agent backup-schedule --server $Server --at $At.ToString('hh\:mm\:ss') --destination $Destination --keep $Keep --task-name $TaskName
if ($LASTEXITCODE -ne 0) { throw 'Could not schedule backup.' }
