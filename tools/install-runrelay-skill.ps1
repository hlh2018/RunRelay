<#
.SYNOPSIS
Install or update the two managed RunRelay skill files for the current user.
.DESCRIPTION
Run again after updating the repository. Keep edits in skills/runrelay.
The installer never reads or writes the private connection settings.
For remote use, put client (absolute executable path), client_home (paired
directory) and server (host:port) in %LOCALAPPDATA%\RunRelay\config.json.
.EXAMPLE
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\tools\install-runrelay-skill.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$source = Join-Path (Split-Path -Parent $PSScriptRoot) 'skills\runrelay'
$codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HOME '.codex' }
$target = Join-Path $codexHome 'skills\runrelay'

# Publish the entry point last. Never copy a whole working directory.
$files = @('agents\openai.yaml', 'SKILL.md')
foreach ($relative in $files) {
    $item = Get-Item -LiteralPath (Join-Path $source $relative)
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular skill file: $relative"
    }
}
foreach ($path in $target, (Join-Path $target 'agents')) {
    if (Test-Path -LiteralPath $path) {
        $item = Get-Item -LiteralPath $path
        if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected a regular skill directory: $path"
        }
    }
}
[IO.Directory]::CreateDirectory((Join-Path $target 'agents')) | Out-Null
foreach ($relative in $files) {
    $from = Join-Path $source $relative
    $to = Join-Path $target $relative
    $hash = (Get-FileHash -LiteralPath $from -Algorithm SHA256).Hash
    if (Test-Path -LiteralPath $to) {
        $item = Get-Item -LiteralPath $to
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected a regular destination file: $relative"
        }
        if ((Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash -eq $hash) { continue }
    }
    Copy-Item -LiteralPath $from -Destination $to
    if ((Get-FileHash -LiteralPath $to -Algorithm SHA256).Hash -ne $hash) {
        throw "Skill file verification failed: $relative"
    }
}
Write-Output 'RunRelay skill installed and verified. Open a new Codex session to use it.'
