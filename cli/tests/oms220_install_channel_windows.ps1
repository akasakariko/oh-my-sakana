# Synthetic Windows front-end refusal tests (no network).
param([Parameter(Mandatory=$true)][string]$Installer)
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ("oms-installer-dispatch-test-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root | Out-Null
$oldChannel = [Environment]::GetEnvironmentVariable('OMS_CHANNEL')
$oldDir = [Environment]::GetEnvironmentVariable('OMS_INSTALL_DIR')
$script:downloads = 0
function Invoke-WebRequest {
    $script:downloads++
    throw "synthetic download sentinel"
}
function Assert-Refused([string]$channel, [string]$reason) {
    $env:OMS_CHANNEL = $channel
    try {
        & $Installer
        throw 'unexpected success'
    } catch {
        if ($_ -notlike "*$reason*") { throw }
    }
    if ($script:downloads -ne 0) { throw 'unexpected download' }
}
try {
    $env:OMS_INSTALL_DIR = Join-Path $root 'new-install'
    Assert-Refused 'nightly' 'not yet supported on Windows'
    Assert-Refused 'typo' 'invalid OMS_CHANNEL'
    if (Test-Path -LiteralPath $env:OMS_INSTALL_DIR) { throw 'unexpected target' }
    New-Item -ItemType Directory -Path $env:OMS_INSTALL_DIR | Out-Null
    $marker = Join-Path $env:OMS_INSTALL_DIR '.oms-generations-v2'
    Set-Content -LiteralPath $marker -Value 'malformed managed marker'
    $target = Join-Path $env:OMS_INSTALL_DIR 'oms.exe'
    Set-Content -LiteralPath $target -Value 'original incumbent'
    Assert-Refused 'stable' 'managed installation exists'
    if ((Get-Content -LiteralPath $target) -ne 'original incumbent') { throw 'incumbent changed' }
    Write-Output 'Windows installer channel and managed namespace refusal passed'
} finally {
    [Environment]::SetEnvironmentVariable('OMS_CHANNEL', $oldChannel)
    [Environment]::SetEnvironmentVariable('OMS_INSTALL_DIR', $oldDir)
    Remove-Item -LiteralPath $root -Force -Recurse
}
