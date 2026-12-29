# Install Oh My Sakana (OMS) CLI on Windows:
#   irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

if ($args.Count -ne 0) { throw 'oms: use OMS_CHANNEL=stable or OMS_CHANNEL=nightly (no arguments)' }
$explicit = Test-Path Env:OMS_CHANNEL
$channel = if ($explicit) { $env:OMS_CHANNEL } else { 'stable' }
if ($channel -cne 'stable' -and $channel -cne 'nightly') {
    throw 'oms: invalid OMS_CHANNEL; use stable or nightly'
}
$managedLeaf = 'oms-managed-v2'
$defaultManaged = Join-Path $HOME $managedLeaf
$custom = -not [string]::IsNullOrEmpty($env:OMS_INSTALL_DIR)

$repo = 'akasakariko/oh-my-sakana'
$installDir = if ($custom) { $env:OMS_INSTALL_DIR } elseif ($explicit) { $defaultManaged } else { Join-Path $HOME '.local\bin' }
# Cmdlets resolve relative paths against the runspace location; .NET file
# operations resolve against the process current directory. Pin one absolute
# FileSystem path for staging, the lock, the incumbent and the rollback copy.
$installProvider = $null
$installDrive = $null
$installDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath(
    $installDir, [ref]$installProvider, [ref]$installDrive)
if ($installProvider.Name -ne 'FileSystem') {
    throw 'oms: OMS_INSTALL_DIR must name a filesystem directory'
}
function Get-Leaf([string]$path) {
    [IO.Path]::GetFileName($path.TrimEnd([char[]]@('\','/'))).TrimEnd([char[]]@(' ','.'))
}
function Has-Entry([string]$path) {
    $null -ne (Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue)
}
# Inspect the physical long path as well as the spelling passed by the
# caller. A Windows short-name or junction alias must never bypass a damaged
# managed directory's reserved component merely because its marker is absent.
function Test-ReservedComponent([string]$path) {
    $components = @($path -split '[\\/]+')
    foreach ($component in $components) {
        if ($component.TrimEnd([char[]]@(' ','.')) -ieq $managedLeaf) { return $true }
    }
    return $false
}
function Get-PhysicalDirectory([string]$path) {
    if (-not ('OmsInstallerPathV3' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class OmsInstallerPathV3 {
    [DllImport("kernel32.dll", EntryPoint="CreateFileW", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle Open(string path, uint access, uint share,
        IntPtr security, uint disposition, uint flags, IntPtr template);

    [DllImport("kernel32.dll", EntryPoint="GetFinalPathNameByHandleW",
        CharSet=CharSet.Unicode, SetLastError=true)]
    static extern uint Final(SafeFileHandle handle, StringBuilder path,
        uint capacity, uint flags);

    [DllImport("kernel32.dll", EntryPoint="MoveFileExW", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool MoveFile(string source, string destination, uint flags);

    public static int Move(string source, string destination, bool replace) {
        // No MOVEFILE_COPY_ALLOWED: publication is a same-volume rename.
        uint flags = 8 | (replace ? 1u : 0u); // WRITE_THROUGH, optionally REPLACE_EXISTING
        return MoveFile(source, destination, flags) ? 0 : Marshal.GetLastWin32Error();
    }

    public static string PhysicalDirectory(string path) {
        // FILE_READ_ATTRIBUTES, share read/write/delete, OPEN_EXISTING,
        // FILE_FLAG_BACKUP_SEMANTICS. Resolve the actual directory, including
        // any short-name or junction aliases in preceding path components.
        using (var h = Open(path, 0x80, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero)) {
            if (h.IsInvalid)
                throw new Win32Exception(Marshal.GetLastWin32Error());
            var result = new StringBuilder(32768);
            uint n = Final(h, result, (uint)result.Capacity, 0);
            if (n == 0)
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (n >= result.Capacity)
                throw new InvalidOperationException("Unbounded final installation path");
            return result.ToString();
        }
    }
}
'@
    }
    [OmsInstallerPathV3]::PhysicalDirectory($path)
}
function Assert-LegacyTarget {
    if (Test-ReservedComponent $installDir) {
        throw 'oms: managed destination cannot be modified by the legacy installer'
    }
    foreach ($marker in @('.oms-generations-v2', '.oms-coordinator-v2', '.oms-updates-v1')) {
        if (Has-Entry (Join-Path $installDir $marker)) {
            throw 'oms: managed installation exists; use its coordinator to update it'
        }
    }
    $item = Get-Item -LiteralPath $installDir -Force -ErrorAction SilentlyContinue
    if ($item -and (-not $item.PSIsContainer -or
        ($item.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
        throw 'oms: refusing an ambiguous or linked installation directory'
    }
    # With a not-yet-created legacy path, validate its nearest existing
    # ancestor before mkdir. Validate again after mkdir and while locked.
    $ancestor = $installDir
    while (-not (Has-Entry $ancestor)) {
        $parent = [IO.Path]::GetDirectoryName($ancestor)
        if ([string]::IsNullOrEmpty($parent) -or $parent -eq $ancestor) {
            throw 'oms: cannot securely resolve the legacy installation path'
        }
        $ancestor = $parent
    }
    $physical = Get-PhysicalDirectory $ancestor
    if (Test-ReservedComponent $physical) {
        throw 'oms: managed destination cannot be modified by the legacy installer'
    }
}
function Assert-ManagedTarget([string]$path) {
    if ((Get-Leaf $path) -ine $managedLeaf) {
        throw "oms: managed installation requires a new directory named $managedLeaf"
    }
    if (Has-Entry $path) { throw 'oms: managed installation requires a new directory' }
    if (-not ([IO.Directory]::Exists([IO.Path]::GetDirectoryName($path)))) {
        throw 'oms: managed install parent directory must exist'
    }
}
function Assert-RealEntry([string]$path, [bool]$directory) {
    $item = Get-Item -LiteralPath $path -Force
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        [bool]$item.PSIsContainer -ne $directory) {
        throw 'oms: managed installation did not publish the expected entries'
    }
}
if ($explicit) {
    Assert-ManagedTarget $installDir
} else {
    Assert-LegacyTarget
    if (-not $custom -and (Has-Entry $defaultManaged)) {
        throw 'oms: managed installation already exists; use its oms.exe'
    }
}
$eligibleDefault = -not $explicit -and -not $custom -and -not (Has-Entry (Join-Path $installDir 'oms.exe'))
$asset = 'oms-windows-x86_64.zip'
$base = "https://github.com/$repo/releases/latest/download"

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("oms-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
$stage = $null
try {
    Write-Host "oms: downloading $asset"
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile (Join-Path $tmp $asset)
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset.sha256" -OutFile (Join-Path $tmp "$asset.sha256")

    $sidecar = Join-Path $tmp "$asset.sha256"
    if ((Get-Item -LiteralPath $sidecar).Length -gt 1024) { throw 'oms: oversized checksum sidecar' }
    $record = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($sidecar))
    $match = [regex]::Match($record, ('\A([0-9a-fA-F]{64})(?:  | \*)' + [regex]::Escape($asset) + '(?:\r?\n)?\z'))
    if (-not $match.Success) {
        throw 'oms: invalid checksum sidecar'
    }
    $expected = $match.Groups[1].Value
    # Hash the exact archive stream with the built-in .NET implementation.
    # Unlike Get-FileHash this needs no edition-specific PowerShell module.
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::OpenRead((Join-Path $tmp $asset))
        try {
            $actual = [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-', '')
        } finally {
            $stream.Dispose()
        }
    } finally {
        $algorithm.Dispose()
    }
    if ($actual -ine $expected) {
        throw "oms: SHA-256 mismatch for $asset"
    }

    # A ZIP can carry paths or reparse metadata. Read only an exact single
    # regular named member into a new executable under our staging directory.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead((Join-Path $tmp $asset))
    try {
        if ($zip.Entries.Count -ne 1 -or
            $zip.Entries[0].FullName -cne 'oms.exe' -or
            $zip.Entries[0].Length -lt 1 -or $zip.Entries[0].Length -gt 268435456) {
            throw 'oms: expected exactly one bounded oms.exe archive member'
        }
        $inputStream = $zip.Entries[0].Open()
        $outputStream = [IO.File]::Open((Join-Path $tmp 'oms.exe'), [IO.FileMode]::CreateNew)
        try {
            $buffer = New-Object byte[] 65536
            [long]$total = 0
            while (($n = $inputStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
                $total += $n
                if ($total -gt $zip.Entries[0].Length) { throw 'oms: oversized executable member' }
                $outputStream.Write($buffer, 0, $n)
            }
            if ($total -ne $zip.Entries[0].Length) { throw 'oms: truncated executable member' }
            $outputStream.Flush($true)
        } finally { $outputStream.Dispose(); $inputStream.Dispose() }
    } finally { $zip.Dispose() }

    if ($explicit -or $eligibleDefault) {
        $bootstrap = Join-Path $tmp 'oms.exe'
        $versionOutput = & $bootstrap --version
        $identity = [regex]::Match([string]$versionOutput, '\Aoms ((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))\z')
        if ($LASTEXITCODE -ne 0 -or @($versionOutput).Count -ne 1 -or -not $identity.Success) {
            throw 'oms: candidate failed its Stable bootstrap identity check'
        }
        $bootstrapVersion = $identity.Groups[1].Value
        # Older binaries reject the hidden role probe. Only an implicit fresh
        # default install may retain the previous legacy behavior on exit 2.
        $oldNativePref = $PSNativeCommandUseErrorActionPreference
        $oldErrorPref = $ErrorActionPreference
        $PSNativeCommandUseErrorActionPreference = $false
        # Windows PowerShell 5.1 may report stderr from the old Clap parser
        # as NativeCommandError. Suppress that single probe's stderr without
        # treating a failed process launch as an old unsupported bootstrap.
        $ErrorActionPreference = 'Continue'
        try {
            $LASTEXITCODE = -1
            $probe = & $bootstrap --oms-managed-probe-v2 $bootstrapVersion 2>$null
            $probeStatus = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $oldErrorPref
            $PSNativeCommandUseErrorActionPreference = $oldNativePref
        }
        if ($probeStatus -eq 0 -and @($probe).Count -eq 1 -and [string]$probe -ceq "OMS-MANAGED/2 $bootstrapVersion") {
            $managedDir = if ($explicit) { $installDir } else { $defaultManaged }
            Assert-ManagedTarget $managedDir
            $result = & $bootstrap __managed-install-v2 --channel $channel --target $managedDir
            if ($LASTEXITCODE -ne 0 -or @($result).Count -ne 1 -or [string]$result -cne "OMS-MANAGED-INSTALL/2 $channel") {
                throw 'oms: managed installation refused'
            }
            Assert-RealEntry (Join-Path $managedDir 'oms.exe') $false
            Assert-RealEntry (Join-Path $managedDir '.oms-generations-v2') $true
            Assert-RealEntry (Join-Path $managedDir '.oms-generations-v2\config-id') $false
            Assert-RealEntry (Join-Path $managedDir '.oms-generations-v2\coordinator.json') $false
            Write-Host "oms: installed $channel to $managedDir\oms.exe"
            Write-Host "oms: add $managedDir to your PATH"
            return
        }
        if ($explicit -or $probeStatus -ne 2) {
            throw 'oms: compatible managed Stable bootstrap required; nothing installed'
        }
    }
    Assert-LegacyTarget
    New-Item -ItemType Directory -Force -Path $installDir | Out-Null
    Assert-LegacyTarget
    $target = Join-Path $installDir 'oms.exe'
    # Run only the standalone archived member, under its final filename, on
    # the installation volume. Never overwrite a working OMS just to probe it.
    $stage = Join-Path $installDir ('.oms-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $stage | Out-Null
    $candidate = Join-Path $stage 'oms.exe'
    Copy-Item -LiteralPath (Join-Path $tmp 'oms.exe') -Destination $candidate
    $candidateVersion = & $candidate --version
    if ($LASTEXITCODE -ne 0) {
        throw "oms: candidate failed its --version check (exit $LASTEXITCODE); nothing was installed"
    }
    # Share the updater's sidecar lock so install.ps1 and `oms update`
    # cannot replace oms.exe at the same time.
    $lockPath = Join-Path $installDir 'oms.exe.lock'
    try {
        $lock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    } catch {
        throw "oms: another install or update is in progress ($lockPath is locked)"
    }
    try {
        Assert-LegacyTarget
        # Copy-Item treats an existing directory as a container rather than
        # the executable to replace. Refuse it while holding the writer lock.
        if (Test-Path -LiteralPath $target -PathType Container) {
            throw "oms: target is a directory: $target"
        }
        # The candidate has already passed --version on this exact volume.
        # Do not stream/copy it over the incumbent, even if a read handle
        # permits in-place writes. Publish a separate file object instead.
        $hasTarget = Has-Entry $target
        $errorCode = [OmsInstallerPathV3]::Move($candidate, $target, $hasTarget)
        if ($errorCode -ne 0) {
            if (-not $hasTarget -or $errorCode -notin @(5, 32)) {
                throw [ComponentModel.Win32Exception]::new($errorCode)
            }
            # Windows may prohibit replacing a mapped/running image while
            # allowing its original name to be renamed. Retain that exact
            # file outside the disposable staging directory.
            $old = "$target.old-$([Guid]::NewGuid().ToString('N'))"
            $backupError = [OmsInstallerPathV3]::Move($target, $old, $false)
            if ($backupError -ne 0) {
                throw [ComponentModel.Win32Exception]::new($backupError)
            }
            $publishError = [OmsInstallerPathV3]::Move($candidate, $target, $false)
            if ($publishError -ne 0) {
                $restoreError = [OmsInstallerPathV3]::Move($old, $target, $false)
                if ($restoreError -ne 0) {
                    throw "oms: could not publish or restore OMS; original executable retained at $old (Windows errors $publishError/$restoreError)"
                }
                throw [ComponentModel.Win32Exception]::new($publishError)
            }
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
            if (Has-Entry $old) { Write-Host "oms: prior running executable retained at $old" }
        }
    } finally {
        $lock.Dispose()
    }
    Write-Host "oms: installed to $target"
    if (($env:PATH -split ';') -notcontains $installDir) {
        Write-Host "oms: add $installDir to your PATH"
    }
    Write-Output $candidateVersion
} finally {
    if ($stage) { Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue }
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
