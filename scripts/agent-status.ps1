
. (Join-Path $PSScriptRoot 'ui-language.ps1')
function Get-EawHubClientStatusMetadata {
    param([Parameter(Mandatory = $true)][string]$ProjectRoot)
    $versionPath = Join-Path $ProjectRoot 'VERSION'
    $version = (Get-Content -LiteralPath $versionPath -Raw -Encoding utf8).Trim()
    $protocol = $null
    $metadataPath = Join-Path $ProjectRoot 'client-metadata.json'
    if (Test-Path -LiteralPath $metadataPath -PathType Leaf) {
        $metadata = Get-Content -LiteralPath $metadataPath -Raw -Encoding utf8 | ConvertFrom-Json
        if ([string]$metadata.version -cne $version) {
            throw (Get-EawUiText -Text 'Не удалось определить локальную версию клиента или протокола.')
        }
        $protocol = [int]$metadata.protocol
    } else {
        $constantsPath = Join-Path $ProjectRoot 'packages\shared\src\constants.mts'
        $constants = Get-Content -LiteralPath $constantsPath -Raw -Encoding utf8
        $protocolMatch = [regex]::Match($constants, 'PROTOCOL_VERSION\s*=\s*(\d+)')
        if ($protocolMatch.Success) { $protocol = [int]$protocolMatch.Groups[1].Value }
    }
    if ($null -eq (ConvertTo-EawHubVersionParts -Version $version) -or $null -eq $protocol -or $protocol -le 0) {
        throw (Get-EawUiText -Text 'Не удалось определить локальную версию клиента или протокола.')
    }
    [pscustomobject]@{
        Version = $version
        Protocol = $protocol
    }
}

function ConvertTo-EawHubVersionParts {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string]$Version)
    $match = [regex]::Match($Version.Trim(), '^(\d+)\.(\d+)\.(\d+)(?:F|-beta\.)(\d+)(?:-rs)?$')
    if (-not $match.Success) { return $null }
    @(
        [int64]$match.Groups[1].Value,
        [int64]$match.Groups[2].Value,
        [int64]$match.Groups[3].Value,
        [int64]$match.Groups[4].Value
    )
}

function Compare-EawHubDisplayVersion {
    param(
        [Parameter(Mandatory = $true)][string]$Installed,
        [Parameter(Mandatory = $true)][string]$Recommended
    )
    $installedParts = ConvertTo-EawHubVersionParts -Version $Installed
    $recommendedParts = ConvertTo-EawHubVersionParts -Version $Recommended
    if ($null -eq $installedParts -or $null -eq $recommendedParts) { return $null }
    for ($index = 0; $index -lt 4; $index++) {
        if ($installedParts[$index] -lt $recommendedParts[$index]) { return -1 }
        if ($installedParts[$index] -gt $recommendedParts[$index]) { return 1 }
    }
    0
}
