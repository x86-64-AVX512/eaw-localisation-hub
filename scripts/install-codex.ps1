param(
    [ValidateSet('english', 'russian')][string]$Language = 'english'
)

$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$agent = @(
    (Join-Path $projectRoot 'eaw-agent.exe'),
    (Join-Path $projectRoot 'rust\target\release\eaw-agent.exe'),
    (Join-Path $projectRoot 'rust\target\debug\eaw-agent.exe')
) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1

function Test-CodexInstalled {
    if ($agent) {
        & $agent --check-codex | Out-Null
        return ($LASTEXITCODE -eq 0)
    }
    $node = Join-Path $projectRoot 'node.exe'
    if (-not (Test-Path -LiteralPath $node -PathType Leaf)) {
        $command = Get-Command node.exe -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($command) { $node = $command.Source } else { return $false }
    }
    $resolver = Join-Path $projectRoot 'apps\agent\src\codex-executable.mjs'
    if (-not (Test-Path -LiteralPath $resolver -PathType Leaf)) { return $false }
    $probe = "import { pathToFileURL } from 'node:url'; try { (await import(pathToFileURL(process.argv[1]).href)).codexExecutable() } catch { process.exitCode = 1 }"
    & $node --input-type=module -e $probe $resolver | Out-Null
    return ($LASTEXITCODE -eq 0)
}

# Probe the same discovery rules Review uses, including an existing npm install.
if (Test-CodexInstalled) { exit 0 }

$winget = Get-Command winget.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if ($winget) {
    try {
        & $winget.Source install --id OpenAI.Codex --exact --source winget --scope user --no-upgrade
    } catch {
        Write-Warning $_.Exception.Message
    }
    # Verify discovery even if WinGet reported success. Conversely, an existing
    # installation can be usable even when WinGet returns a nonzero exit code.
    if (Test-CodexInstalled) { exit 0 }
}

Add-Type -AssemblyName System.Windows.Forms
$message = if ($Language -eq 'russian') {
    'Не удалось установить Codex CLI через WinGet. Hub уже установлен. Открыть инструкцию OpenAI по установке Codex?'
} else {
    'Could not install Codex CLI through WinGet. Hub is already installed. Open the OpenAI instructions for installing Codex?'
}
$choice = [System.Windows.Forms.MessageBox]::Show($message, 'EaW Localisation Hub', 'YesNo', 'Information')
if ($choice -eq [System.Windows.Forms.DialogResult]::Yes) {
    Start-Process -FilePath 'https://learn.chatgpt.com/docs/codex/cli#getting-started'
}
exit 1
