param([switch]$Integration, [switch]$PublishedRelease, [switch]$ReinstallCurrent)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'update-client.ps1') -ProjectRoot $projectRoot -OwnerProcessId 2147483647 -OwnerStartedAtTicks 0

function New-TestRelease {
    param([string]$Version, [bool]$Draft = $false, [bool]$Complete = $true)
    $tag = [regex]::Replace($Version, '^(\d+\.\d+\.\d+)F(\d+)$', 'v$1-beta.$2')
    $installerName = "EaW-Localisation-Hub-Setup-$Version.exe"
    $assets = @([pscustomobject]@{
        name = $installerName
        state = 'uploaded'
        browser_download_url = "https://github.com/x86-64-AVX512/eaw-localisation-hub/releases/download/$tag/$installerName"
    })
    if ($Complete) {
        $checksumName = "$installerName.sha256"
        $assets += [pscustomobject]@{
            name = $checksumName
            state = 'uploaded'
            browser_download_url = "https://github.com/x86-64-AVX512/eaw-localisation-hub/releases/download/$tag/$checksumName"
        }
    }
    [pscustomobject]@{ tag_name = $tag; draft = $Draft; assets = $assets }
}

$script:mockReleases = @(
    (New-TestRelease '0.8.8F7'),
    (New-TestRelease '0.8.8F9' -Draft $true),
    (New-TestRelease '0.8.8F8'),
    (New-TestRelease '0.8.8F10' -Complete $false),
    (New-TestRelease '0.8.8F6'),
    ([pscustomobject]@{
        tag_name = 'v.0.8.8F8'
        draft = $false
        assets = (New-TestRelease '0.8.8F8').assets
    })
)
function Get-ClientReleaseList { $script:mockReleases }

$selected = Find-NewClientRelease -InstalledVersion '0.8.8F5'
if ($selected.Version -cne '0.8.8F8') { throw "Wrong installer selected: $($selected.Version)" }
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F8'
if ($null -ne $selected) { throw 'Current release should not be selected for installation.' }
$legacyTagRelease = $script:mockReleases[-1]
$script:mockReleases = @((New-TestRelease '0.8.8F4'))
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F5'
if ($null -ne $selected) { throw 'An older release must not replace a newer local client.' }
$script:mockReleases = @()
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F5'
if ($null -ne $selected) { throw 'An empty release list must not trigger installation.' }
$script:mockReleases = @($legacyTagRelease)
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F5'
if ($selected.Version -cne '0.8.8F8') { throw 'Existing v.X.Y.ZFN release tag was not recognized.' }
$script:mockReleases = @((New-TestRelease '0.8.8F10'), (New-TestRelease '0.8.8F11'))
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F10'
if ($selected.Version -cne '0.8.8F11') { throw 'F11 security update was not offered to an F10 client.' }
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F11'
if ($null -ne $selected) { throw 'F11 must not reinstall itself as a newer release.' }
$script:mockReleases = @((New-TestRelease '0.8.8F11'), (New-TestRelease '0.8.9F1'))
$selected = Find-NewClientRelease -InstalledVersion '0.8.8F11'
if ($selected.Version -cne '0.8.9F1') { throw '0.8.9F1 was not offered after 0.8.8F11.' }
$selected = Find-NewClientRelease -InstalledVersion '0.8.9F1'
if ($null -ne $selected) { throw '0.8.9F1 must not reinstall itself.' }
$f3 = New-TestRelease '0.8.9F3'
$f3.tag_name = 'v0.8.9F3'
$f3.assets | ForEach-Object { $_.browser_download_url = $_.browser_download_url.Replace('v0.8.9-beta.3', $f3.tag_name) }
$script:mockReleases = @($f3, (New-TestRelease '0.8.9F2'))
if ((Find-NewClientRelease -InstalledVersion '0.8.9F1').Version -cne '0.8.9F3') {
    throw 'An F1 client must select F3 directly when its release tag uses v without a dot.'
}
$script:mockReleases += New-TestRelease '0.8.9-beta.4'
if ((Find-NewClientRelease -InstalledVersion '0.8.9F1').Version -cne '0.8.9-beta.4') {
    throw 'An F1 installation must select beta.4 directly when it is available.'
}
if (Find-NewClientRelease -InstalledVersion '0.8.9-beta.4') {
    throw 'An up-to-date beta installation must not select itself.'
}
$script:mockReleases += New-TestRelease '0.8.9-beta.5'
if ((Find-NewClientRelease -InstalledVersion '0.8.9F1').Version -cne '0.8.9-beta.5' -or
    (Find-NewClientRelease -InstalledVersion '0.8.9-beta.4').Version -cne '0.8.9-beta.5') {
    throw 'An older client must select beta.5 directly when it is available.'
}
if (Find-NewClientRelease -InstalledVersion '0.8.9-beta.5') {
    throw 'An up-to-date beta installation must not select itself.'
}
Remove-Item Function:Get-ClientReleaseList
. (Join-Path $PSScriptRoot 'client-update-transfer.ps1')

$rejected = $false
try {
    Assert-ReleaseDownloadUrl -Url 'https://example.com/EaW-Localisation-Hub-Setup-0.8.8F8.exe' `
        -ExpectedFileName 'EaW-Localisation-Hub-Setup-0.8.8F8.exe'
} catch { $rejected = $true }
if (-not $rejected) { throw 'Non-GitHub release URL was accepted.' }

$testRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("EaWHubUpdaterTest-" + [Guid]::NewGuid().ToString('N'))
$resolvedTemp = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath()).TrimEnd('\') + '\'
$resolvedTest = [System.IO.Path]::GetFullPath($testRoot)
if (-not $resolvedTest.StartsWith($resolvedTemp, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw 'Refusing to create updater test files outside the temporary directory.'
}
$oldProcess = $null
$oldAgent = ''
try {
    New-Item -ItemType Directory -Path $testRoot -Force | Out-Null
    $stateRoot = $testRoot
    $statusPath = Join-Path $stateRoot 'update-status.json'
    Write-UpdateStatus -Stage 'downloading' -Message 'Загрузка обновления'
    $expectedMessage = 'Автообновление не удалось: версия F5 ещё не опубликована.'
    Write-UpdateStatus -Stage 'error' -Message $expectedMessage
    $status = Get-Content -LiteralPath $statusPath -Raw -Encoding utf8 | ConvertFrom-Json
    if ($status.Stage -cne 'error' -or $status.Message -cne $expectedMessage) {
        throw 'Updater status replacement or Unicode message round-trip failed.'
    }

    $version = '0.8.8F5'
    $installerName = "EaW-Localisation-Hub-Setup-$version.exe"
    $installerPath = Join-Path $testRoot $installerName
    [System.IO.File]::WriteAllBytes($installerPath, [byte[]](1, 2, 3, 4))
    $hash = Get-EawFileSha256 -LiteralPath $installerPath
    $checksumPath = "$installerPath.sha256"
    [System.IO.File]::WriteAllText($checksumPath, "$hash  $installerName`r`n", [System.Text.Encoding]::ASCII)
    $release = [pscustomobject]@{
        Version = $version
        InstallerName = $installerName
        Installer = [pscustomobject]@{ size = 4; digest = "sha256:$hash" }
    }
    Assert-ClientReleaseInstaller -Release $release -InstallerPath $installerPath -ChecksumPath $checksumPath
    [System.IO.File]::WriteAllBytes($installerPath, [byte[]](0, 2, 3, 4))
    $tamperRejected = $false
    try { Assert-ClientReleaseInstaller -Release $release -InstallerPath $installerPath -ChecksumPath $checksumPath }
    catch { $tamperRejected = $true }
    if (-not $tamperRejected) { throw 'Tampered installer passed SHA-256 verification.' }

    $script:installerInvocation = $null
    $script:installerExitCode = 0
    $script:installerUacCancelled = $false
    function Start-Process {
        param($FilePath, $ArgumentList, $Verb, $WindowStyle, [switch]$Wait, [switch]$PassThru)
        if ($script:installerUacCancelled) { throw [System.ComponentModel.Win32Exception]::new(1223) }
        $script:installerInvocation = [pscustomobject]@{
            FilePath = $FilePath; Arguments = @($ArgumentList); Verb = $Verb
            Wait = $Wait.IsPresent; PassThru = $PassThru.IsPresent; WindowStyle = $WindowStyle
        }
        $fakeProcess = [pscustomobject]@{ ExitCode = $script:installerExitCode; Handle = [IntPtr]::Zero }
        $fakeProcess | Add-Member ScriptMethod WaitForExit {}
        $fakeProcess | Add-Member ScriptMethod Dispose {}
        $fakeProcess
    }
    if (-not (Invoke-ClientInstaller -InstallerPath $installerPath -InstallRoot 'C:\Program Files\EaW Localisation Hub')) {
        throw 'A successful installation was not reported as successful.'
    }
    $invocation = $script:installerInvocation
    if ($invocation.Verb -cne 'RunAs' -or $invocation.Wait -or -not $invocation.PassThru -or
        $invocation.WindowStyle -eq 'Hidden' -or
        '/SILENT' -cnotin $invocation.Arguments -or
        '/NOCANCEL' -in $invocation.Arguments -or
        '/NORESTART' -cnotin $invocation.Arguments -or
        '/DIR="C:\Program Files\EaW Localisation Hub"' -cnotin $invocation.Arguments) {
        throw 'Installer was not launched elevated with its cancellable progress window and existing directory.'
    }
    foreach ($script:installerExitCode in @(2, 5)) {
        if (Invoke-ClientInstaller -InstallerPath $installerPath -InstallRoot 'C:\Program Files\EaW Localisation Hub') {
            throw 'A cancelled installation was reported as successful.'
        }
    }
    $script:installerUacCancelled = $true
    if (Invoke-ClientInstaller -InstallerPath $installerPath -InstallRoot 'C:\Program Files\EaW Localisation Hub') {
        throw 'A declined UAC prompt was reported as a successful installation.'
    }
    $script:installerUacCancelled = $false
    $script:installerExitCode = 7
    $failureRejected = $false
    try { Invoke-ClientInstaller -InstallerPath $installerPath -InstallRoot 'C:\Program Files\EaW Localisation Hub' }
    catch { $failureRejected = $_.Exception.Message -match 'exit code 7' }
    if (-not $failureRejected) { throw 'A failed installer was accepted as a successful update.' }
    Remove-Item Function:Start-Process

    if ($Integration) {
        $builtVersion = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
        $builtName = "EaW-Localisation-Hub-Setup-$builtVersion.exe"
        $builtInstaller = Join-Path $projectRoot "dist\$builtName"
        $builtChecksum = "$builtInstaller.sha256"
        if (-not (Test-Path -LiteralPath $builtInstaller -PathType Leaf) -or
            -not (Test-Path -LiteralPath $builtChecksum -PathType Leaf)) {
            throw 'Build the installer before running the update integration test.'
        }
        $builtHash = Get-EawFileSha256 -LiteralPath $builtInstaller
        $builtRelease = [pscustomobject]@{
            Version = $builtVersion
            InstallerName = $builtName
            Installer = [pscustomobject]@{
                size = (Get-Item -LiteralPath $builtInstaller).Length
                digest = "sha256:$builtHash"
            }
        }
        Assert-ClientReleaseInstaller -Release $builtRelease -InstallerPath $builtInstaller -ChecksumPath $builtChecksum
        $packageRoot = Join-Path $projectRoot "dist\EaW-Hub-Client-$builtVersion"
        $oldAgent = Join-Path $packageRoot 'eaw-agent.exe'
        if (-not (Test-Path -LiteralPath $oldAgent -PathType Leaf)) {
            throw 'Build the client package before the process-switch integration test.'
        }
        $fakeRepo = Join-Path $testRoot 'repo'
        New-Item -ItemType Directory -Path $fakeRepo -Force | Out-Null
        & git -C $fakeRepo init -q
        if ($LASTEXITCODE -ne 0) { throw 'Could not initialize temporary Git repository for updater test.' }
        & git -C $fakeRepo -c user.name=Test -c user.email=test@example.invalid commit --allow-empty -q -m init
        if ($LASTEXITCODE -ne 0) { throw 'Could not create initial commit for updater test.' }
        $agentArgs = @(
            '--repo', $fakeRepo,
            '--workspace', 'main',
            '--server', 'ws://127.0.0.1:1',
            '--state', $stateRoot
        ) | ForEach-Object { '"' + $_ + '"' }
        $oldProcess = Start-Process -FilePath $oldAgent -ArgumentList ($agentArgs -join ' ') `
            -WorkingDirectory $packageRoot -WindowStyle Hidden -PassThru
        $instanceFile = Join-Path $stateRoot 'agent-instance.json'
        $sessionFile = Join-Path $stateRoot 'review-session.json'
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while ((-not (Test-Path -LiteralPath $instanceFile -PathType Leaf) -or
                -not (Test-Path -LiteralPath $sessionFile -PathType Leaf)) -and [DateTime]::UtcNow -lt $deadline) {
            if ($oldProcess.HasExited) { throw 'The simulated old Agent exited before registering.' }
            Start-Sleep -Milliseconds 100
        }
        if ($oldProcess.HasExited -or -not (Test-Path -LiteralPath $instanceFile -PathType Leaf) -or
            -not (Test-Path -LiteralPath $sessionFile -PathType Leaf)) {
            throw 'The simulated old Agent did not start.'
        }
        $originalRoot = $projectRoot
        try {
            $projectRoot = $packageRoot
            Stop-CurrentClient
        } finally { $projectRoot = $originalRoot }
        $oldProcess.Refresh()
        if (-not $oldProcess.HasExited) { throw 'The simulated old Agent was not stopped.' }
        Write-Output "[client-updater-integration] installer integrity and simulated Agent stop passed ($builtVersion)"
    }

    if ($PublishedRelease) {
        $liveReleases = Microsoft.PowerShell.Utility\Invoke-RestMethod -Uri $releaseApi -Headers @{
            'Accept' = 'application/vnd.github+json'
            'User-Agent' = 'EaWLocalisationHub-Updater'
            'X-GitHub-Api-Version' = '2022-11-28'
        } -TimeoutSec 20
        Write-Output "[client-updater-published] found $(@($liveReleases).Count) release(s); first tag: $($liveReleases[0].tag_name)"
        $expectedPublishedVersion = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
        $published = Find-NewClientRelease -InstalledVersion '0.0.0F0'
        if (-not $published -or $published.Version -cne $expectedPublishedVersion) {
            throw "The latest complete published installer does not match $expectedPublishedVersion."
        }
        $publishedInstaller = Join-Path $testRoot $published.InstallerName
        $publishedChecksum = "$publishedInstaller.sha256"
        Invoke-WebRequest -Uri $published.Installer.browser_download_url -UseBasicParsing -TimeoutSec 600 -OutFile $publishedInstaller
        Invoke-WebRequest -Uri $published.Checksum.browser_download_url -UseBasicParsing -TimeoutSec 30 -OutFile $publishedChecksum
        Assert-ClientReleaseInstaller -Release $published -InstallerPath $publishedInstaller -ChecksumPath $publishedChecksum
        Write-Output "[client-updater-published] GitHub installer download and SHA-256 verified ($($published.Version))"
    }

    if ($ReinstallCurrent) {
        $installedRoot = Join-Path $env:ProgramFiles 'EaW Localisation Hub'
        $installedBefore = Get-EawHubClientStatusMetadata -ProjectRoot $installedRoot
        $builtVersion = (Get-Content -LiteralPath (Join-Path $projectRoot 'VERSION') -Raw -Encoding utf8).Trim()
        if ($installedBefore.Version -cne $builtVersion) {
            throw 'The installed client must already have the same version for this controlled reinstall test.'
        }
        $builtInstaller = Join-Path $projectRoot "dist\EaW-Localisation-Hub-Setup-$builtVersion.exe"
        $expectedUpdater = Join-Path $projectRoot "dist\EaW-Hub-Client-$builtVersion\scripts\update-client.ps1"
        if (-not (Test-Path -LiteralPath $builtInstaller -PathType Leaf) -or
            -not (Test-Path -LiteralPath $expectedUpdater -PathType Leaf)) {
            throw 'Build the client and installer before a controlled reinstall.'
        }
        Write-Output "[client-updater-reinstall] requesting Windows elevation for $builtVersion"
        if (-not (Invoke-ClientInstaller -InstallerPath $builtInstaller -InstallRoot $installedRoot)) {
            throw 'The controlled reinstall was cancelled.'
        }
        $installedAfter = Get-EawHubClientStatusMetadata -ProjectRoot $installedRoot
        $installedUpdater = Join-Path $installedRoot 'scripts\update-client.ps1'
        if ($installedAfter.Version -cne $builtVersion -or
            (Get-EawFileSha256 -LiteralPath $installedUpdater) -ine
            (Get-EawFileSha256 -LiteralPath $expectedUpdater)) {
            throw 'The installed client does not contain the rebuilt updater.'
        }
        if (Find-NewClientRelease -InstalledVersion $builtVersion) {
            throw 'A newer release appeared; refusing the same-version check because it would start an update.'
        }
        $ownerStartTicks = (Get-Process -Id $PID).StartTime.ToUniversalTime().Ticks
        & $installedUpdater -ProjectRoot $installedRoot -OwnerProcessId $PID -OwnerStartedAtTicks $ownerStartTicks
        $installedStatusPath = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'EaWLocalisationHub\update-status.json'
        $installedStatus = Get-Content -LiteralPath $installedStatusPath -Raw -Encoding utf8 | ConvertFrom-Json
        if ($installedStatus.Stage -cne 'current' -or $installedStatus.Version -cne $builtVersion) {
            throw 'The installed updater did not recognize the published release as current.'
        }
        Write-Output "[client-updater-reinstall] installed updater hash verified ($builtVersion)"
    }
} finally {
    if (Get-Command Start-Process -CommandType Function -ErrorAction SilentlyContinue) {
        Remove-Item Function:Start-Process
    }
    if ($oldProcess) {
        try {
            $oldProcess.Refresh()
            if (-not $oldProcess.HasExited -and
                [string]::Equals($oldProcess.Path, $oldAgent, [System.StringComparison]::OrdinalIgnoreCase)) {
                Stop-Process -Id $oldProcess.Id -Force -ErrorAction SilentlyContinue
            }
        } catch {}
    }
    if (Test-Path -LiteralPath $resolvedTest) {
        Remove-Item -LiteralPath $resolvedTest -Recurse -Force
    }
}
Write-Output '[client-updater-smoke] installer selection, integrity and elevation arguments passed'
