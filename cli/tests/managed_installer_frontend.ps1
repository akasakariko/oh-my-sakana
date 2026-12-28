# Offline installer front-end refusal checks. No external network or existing installs.
param([Parameter(Mandatory=$true)][string]$Installer)
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ("oms-installer-guard-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root | Out-Null
$oldChannel = [Environment]::GetEnvironmentVariable('OMS_CHANNEL')
$oldDir = [Environment]::GetEnvironmentVariable('OMS_INSTALL_DIR')
$script:downloads = 0
function Invoke-WebRequest {
    $script:downloads++
    throw "unexpected synthetic download"
}
function Assert-Refused($channel, [string]$target, [string]$reason) {
    if ($null -eq $channel) {
        Remove-Item Env:OMS_CHANNEL -ErrorAction SilentlyContinue
    } else {
        $env:OMS_CHANNEL = $channel
    }
    $env:OMS_INSTALL_DIR = $target
    try {
        & $Installer
        throw 'unexpected success'
    } catch {
        if ($_ -notlike "*$reason*") { throw }
    }
    if ($script:downloads -ne 0) { throw 'unexpected download' }
}
try {
    $reserved = Join-Path $root 'oms-managed-v2'
    $wrong = Join-Path $root 'ordinary-target'
    Assert-Refused 'typo' $wrong 'invalid OMS_CHANNEL'
    Assert-Refused 'nightly' $wrong 'requires a new directory named'
    Assert-Refused 'stable' $wrong 'requires a new directory named'
    Assert-Refused $null $reserved 'cannot be modified by the legacy installer'
    if (Test-Path -LiteralPath $reserved) { throw 'unexpected reserved target' }
    if (Test-Path -LiteralPath $wrong) { throw 'unexpected ordinary target' }

    # Even a damaged managed root whose namespace/receipt is completely
    # absent cannot be replaced through either legacy or explicit mode.
    New-Item -ItemType Directory -Path $reserved | Out-Null
    $target = Join-Path $reserved 'oms.exe'
    Set-Content -LiteralPath $target -Value 'original incumbent'
    Assert-Refused $null $reserved 'cannot be modified by the legacy installer'
    Assert-Refused 'nightly' $reserved 'requires a new directory'
    Assert-Refused 'stable' $reserved 'requires a new directory'
    if ((Get-Content -LiteralPath $target) -ne 'original incumbent') { throw 'incumbent changed' }

    Assert-Refused $null (Join-Path $reserved 'child') 'cannot be modified by the legacy installer'
    if (Test-Path -LiteralPath (Join-Path $reserved 'child')) { throw 'created reserved child' }

    # Exercise a genuine short-path alias when 8.3 names are enabled.
    Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
using System.Text;
public static class OmsInstallerTestShortPath {
    [DllImport("kernel32.dll", EntryPoint="GetShortPathNameW", CharSet=CharSet.Unicode)]
    public static extern uint Short(string path, StringBuilder result, uint capacity);
}
'@
    $shortBuffer = New-Object Text.StringBuilder 32768
    $n = [OmsInstallerTestShortPath]::Short($reserved, $shortBuffer, 32768)
    $shortPath = $shortBuffer.ToString()
    if ($n -gt 0 -and $n -lt 32768 -and
        ([IO.Path]::GetFileName($shortPath)) -ine 'oms-managed-v2') {
        Assert-Refused $null $shortPath 'cannot be modified by the legacy installer'
        Assert-Refused $null (Join-Path $shortPath 'child') 'cannot be modified by the legacy installer'
        if (Test-Path -LiteralPath (Join-Path $reserved 'child')) { throw 'created short alias child' }
    } else {
        Write-Output '8.3 aliases unavailable on this volume (guard fixture skipped)'
    }

    New-Item -ItemType Directory -Path $wrong | Out-Null
    Set-Content -LiteralPath (Join-Path $wrong '.oms-generations-v2') -Value 'damaged marker'
    Assert-Refused $null $wrong 'managed installation exists'
    Write-Output 'Windows explicit channel and damaged namespace refusal passed'
} finally {
    [Environment]::SetEnvironmentVariable('OMS_CHANNEL', $oldChannel)
    [Environment]::SetEnvironmentVariable('OMS_INSTALL_DIR', $oldDir)
    Remove-Item -LiteralPath $root -Force -Recurse
}
