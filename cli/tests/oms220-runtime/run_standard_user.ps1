# Isolated #220 synthetic witness: no ACL, identity or runner changes.
[CmdletBinding()]
param(
    [string] $SourceDir = $PSScriptRoot,
    [string] $ScratchRoot = [IO.Path]::GetTempPath(),
    [string] $RustcPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Stop-Unsupported([string] $Reason) {
    Write-Output "UNSUPPORTED (NOT VERIFIED): $Reason"
    exit 78
}

if ($env:OS -ne 'Windows_NT') { Stop-Unsupported 'Windows required' }
if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString() -ne 'X64') {
    Stop-Unsupported 'native AMD64 OS and PowerShell process required'
}

# Do not count an IsInRole false on a filtered administrator as ordinary user.
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class Oms220TokenProbe {
    [DllImport("advapi32.dll", EntryPoint="GetTokenInformation", SetLastError=true)]
    private static extern bool ReadScalar(
        SafeAccessTokenHandle handle, int infoClass, out uint value,
        uint valueSize, out uint returned);

    [DllImport("advapi32.dll", EntryPoint="GetTokenInformation", SetLastError=true)]
    private static extern bool ReadBuffer(
        SafeAccessTokenHandle handle, int infoClass, IntPtr value,
        uint valueSize, out uint returned);

    [DllImport("advapi32.dll", EntryPoint="GetTokenInformation", SetLastError=true)]
    private static extern bool ReadAlignedScalar(
        SafeAccessTokenHandle handle, int infoClass, ref uint value,
        uint valueSize, out uint returned);

    public sealed class RestrictionResult {
        public string State;
        public uint Length;
        public int Win32;
        public bool Filtered;
    }

    public static RestrictionResult ReadRestrictions(SafeAccessTokenHandle handle) {
        // The class requires DWORD-aligned storage even on builds that return
        // a one-byte BOOLEAN. On AMD64 that byte is the low byte.
        uint value = 0, returned;
        bool ok = ReadAlignedScalar(handle, 21, ref value, 4, out returned);
        int error = ok ? 0 : Marshal.GetLastWin32Error();
        var result = new RestrictionResult {
            State = "win32-error", Length = returned, Win32 = error
        };
        if (!ok) return result;
        if (returned == 1) value &= 0xffU;
        else if (returned != 4) { result.State = "unknown-length"; return result; }
        if (value > 1) { result.State = "noncanonical-boolean"; return result; }
        result.State = "known";
        result.Filtered = (value == 1);
        return result;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Luid { public uint Low; public int High; }

    [DllImport("advapi32.dll", EntryPoint="LookupPrivilegeValueW", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern bool LookupPrivilege(string host, string name, out Luid luid);

    public static uint ReadDword(SafeAccessTokenHandle handle, int infoClass) {
        uint value, returned;
        if (!ReadScalar(handle, infoClass, out value, 4, out returned))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        if (returned != 4) throw new InvalidOperationException("unexpected token result size");
        return value;
    }

    public static bool HasAdministrativePrivilege(SafeAccessTokenHandle handle) {
        uint length;
        bool empty = ReadBuffer(handle, 3, IntPtr.Zero, 0, out length);
        if (empty || Marshal.GetLastWin32Error() != 122 || length < 4 || length > 65536)
            throw new InvalidOperationException("unexpected privilege buffer size");
        IntPtr buffer = Marshal.AllocHGlobal((int)length);
        try {
            uint used;
            if (!ReadBuffer(handle, 3, buffer, length, out used))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (used < 4 || used > length)
                throw new InvalidOperationException("invalid privilege buffer");
            int count = Marshal.ReadInt32(buffer);
            if (count < 0 || (uint)count > (used - 4) / 12)
                throw new InvalidOperationException("invalid privilege array size");
            string[] names = { "SeBackupPrivilege", "SeRestorePrivilege", "SeTakeOwnershipPrivilege",
                "SeDebugPrivilege", "SeImpersonatePrivilege", "SeAssignPrimaryTokenPrivilege",
                "SeLoadDriverPrivilege", "SeTcbPrivilege", "SeSecurityPrivilege", "SeManageVolumePrivilege" };
            foreach (string name in names) {
                Luid luid;
                if (!LookupPrivilege(null, name, out luid))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                for (int i=0; i<count; i++) {
                    int slot=4+12*i;
                    if (unchecked((uint)Marshal.ReadInt32(buffer,slot))==luid.Low
                        && Marshal.ReadInt32(buffer,slot+4)==luid.High) return true;
                }
            }
            return false;
        } finally { Marshal.FreeHGlobal(buffer); }
    }
}
'@

$proof = $false
$token = $null
$phase = 'current Windows identity'
try {
    $token = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($null -eq $token.User -or $null -eq $token.Groups) {
        throw 'incomplete user/token groups'
    }
    $phase = 'TokenElevationType'
    $elevationType = [Oms220TokenProbe]::ReadDword($token.AccessToken, 18)
    $phase = 'TokenElevation'
    $elevated = [Oms220TokenProbe]::ReadDword($token.AccessToken, 20)
    $phase = 'TokenHasRestrictions'
    $restriction = [Oms220TokenProbe]::ReadRestrictions($token.AccessToken)
    Write-Output "Token probe phase=TokenHasRestrictions status=$($restriction.State) returned-bytes=$($restriction.Length) Win32=$($restriction.Win32)"
    if ($restriction.State -ne 'known') {
        throw 'TokenHasRestrictions result did not verify'
    }
    $everFiltered = $restriction.Filtered
    $phase = 'standard-user account and groups'
    $principal = [Security.Principal.WindowsPrincipal]::new($token)
    $operatorOrAdmin = @('S-1-5-32-544', 'S-1-5-32-547', 'S-1-5-32-548', 'S-1-5-32-549',
                         'S-1-5-32-550', 'S-1-5-32-551', 'S-1-5-32-578')
    $groupOverlap = @($token.Groups | Where-Object { $_.Value -in $operatorOrAdmin }).Count -ne 0
    # S-1-5-21 plus three domain or machine subauthorities and the final RID.
    # Read no identity outside this process and never emit the SID.
    $accountSid = $token.User.Value
    $ordinaryShape = $accountSid -cmatch '\AS-1-5-21(?:-(?:0|[1-9][0-9]{0,9})){4}\z'
    if ($ordinaryShape) {
        foreach ($part in (($accountSid -split '-') | Select-Object -Last 4)) {
            [uint32] $bounded = 0
            if (![uint32]::TryParse($part, [ref]$bounded)) { $ordinaryShape = $false; break }
        }
    }
    $account = !$token.IsAnonymous -and !$token.IsGuest -and !$token.IsSystem -and
        $ordinaryShape -and !$accountSid.EndsWith('-500') -and !$accountSid.EndsWith('-501')
    $adminRole = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    $knownStandard = $account -and $elevationType -eq 1 -and $elevated -eq 0 -and
        !$everFiltered -and !$groupOverlap -and !$adminRole
    if ($knownStandard) {
        $phase = 'TokenPrivileges'
        $hasAdminPrivilege = [Oms220TokenProbe]::HasAdministrativePrivilege($token.AccessToken)
        $proof = !$hasAdminPrivilege
        if ($hasAdminPrivilege) { Write-Output 'Token eligibility criteria refused: selected-administrative-privilege=True' }
    } else {
        Write-Output "Token eligibility criteria refused: elevation-type=$elevationType elevated=$elevated filtered=$everFiltered ordinary-account=$account privileged-group=$groupOverlap admin-role=$adminRole"
    }
} catch {
    $failed = $_.Exception
    $detail = if ($failed -is [ComponentModel.Win32Exception]) { $failed.NativeErrorCode }
        elseif ($failed.InnerException -is [ComponentModel.Win32Exception]) { $failed.InnerException.NativeErrorCode }
        else { 'n/a' }
    Write-Output "Token probe unavailable at $phase; exception=$($failed.GetType().Name); Win32=$detail"
} finally {
    if ($null -ne $token) { $token.Dispose() }
}
if (!$proof) {
    Stop-Unsupported 'ordinary Windows standard-user token not verified; no active test was executed'
}
Write-Output 'Observed: ordinary Windows user token, not elevated, no linked admin token or selected administrative privileges'

$scratch = [IO.Path]::GetFullPath($ScratchRoot)
if ($scratch -notmatch '^[A-Za-z]:\\' -or !(Test-Path -LiteralPath $scratch -PathType Container)) {
    Stop-Unsupported 'scratch must be an existing drive-absolute local directory'
}
$drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($scratch))
if ($drive.DriveType -ne [IO.DriveType]::Fixed -or $drive.DriveFormat -ne 'NTFS') {
    Stop-Unsupported 'scratch drive is not fixed NTFS'
}
# Runtime still verifies the actual mounted volume GUID, path chain and DACL.
Write-Output 'Observed: fixed NTFS scratch drive; runtime ownership admission is still required'

$localSources = @{
    'runtime_native.rs' = 'a8da8e16cc60105f3882d51a048a363c1473ecad7c11e2486a1418d479e105fb'
    'windows_runtime.rs' = '430ec61ee4ba48899123bf9cda499e45a76a4057a68fa006a45e4c265bf7e9a4'
    'windows_transaction.rs' = 'f78280677ccd5f3d37342e158b79323198c0f3893f3999c05cc44bc053e5998e'
}
foreach ($f in ($localSources.Keys | Sort-Object)) {
    $source = Join-Path $SourceDir $f
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $source).Hash.ToLowerInvariant()
    Write-Output "Source SHA-256: $f $actual"
    if ($actual -ne $localSources[$f]) { throw "Wrong fixture bytes: $f" }
}
# Caller supplies an already-installed compiler directly, not a rustup
# shim that could provision an absent toolchain. This harness never uses rustup.
if ([string]::IsNullOrWhiteSpace($RustcPath) -or $RustcPath -notmatch '^[A-Za-z]:\\' -or
    !(Test-Path -LiteralPath $RustcPath -PathType Leaf) -or
    [IO.Path]::GetFileName($RustcPath) -ne 'rustc.exe') {
    Stop-Unsupported 'provide the absolute path to a preinstalled real MSVC rustc.exe'
}
$rustc = [IO.Path]::GetFullPath($RustcPath)
if ($rustc -match '[\\/]\.cargo[\\/]bin[\\/]rustc\.exe$') {
    Stop-Unsupported 'the rustup proxy is not accepted in place of the real compiler'
}
$version = & $rustc -vV
if ($LASTEXITCODE -ne 0 -or $version -notcontains 'host: x86_64-pc-windows-msvc') {
    Stop-Unsupported 'existing rustc is not native x64 Windows MSVC'
}
$version

$work = Join-Path $scratch ('oms220-runtime-build-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $work
$oldTemp = $env:TEMP
$oldTmp = $env:TMP
try {
    # Build outputs go in our own unique subdir. Native tests create their own
    # fixtures under scratch, to avoid arbitrary inherited ACL configuration.
    $env:TEMP = $scratch
    $env:TMP = $scratch
    $exe = Join-Path $work 'runtime-native.exe'
    $testExe = Join-Path $work 'runtime-tests.exe'
    & $rustc --edition 2024 -D warnings (Join-Path $SourceDir 'runtime_native.rs') -o $exe
    if ($LASTEXITCODE -ne 0) { throw 'native driver did not compile/link' }
    & $rustc --edition 2024 -D warnings --test (Join-Path $SourceDir 'windows_runtime.rs') -o $testExe
    if ($LASTEXITCODE -ne 0) { throw 'native cleanup witness did not compile/link' }

    $run = @(& $exe 2>&1 | ForEach-Object { $_.ToString() })
    $code = $LASTEXITCODE
    $run
    $expected = @(
        'PASS native owned fixed NTFS capability and install-specific physical keys',
        'PASS native shared/exclusive mode, stale installed identity, and channel mismatch refuse with no preparation',
        'PASS exact Nightly preparation writes only one unused per-install receipt; legacy binary/channel remain active'
    )
    if ($code -ne 0) {
        $runText = $run -join [Environment]::NewLine
        if ($runText -match 'ownership admission at temp:|install ownership admission:|owned config namespace admission:' -and
            $runText -match 'untrusted Windows owner|DACL admits an untrusted trustee|unsupported Windows ACE|supported absolute DOS path|scope component changed volumes|requires NTFS|redirected or non-directory scope component') {
            Stop-Unsupported 'runtime refused the standard-user scratch namespace on an explicit scope check; not a pass'
        }
        throw "native driver failed ($code)"
    }
    foreach ($line in $expected) { if ($run -notcontains $line) { throw "Missing native witness: $line" } }

    # A regular rustc of the standalone driver does NOT execute this function.
    $cleanup = @(& $testExe partial_new_receipt_discard_by_handle_then_same_name_retry --nocapture 2>&1 |
        ForEach-Object { $_.ToString() })
    $code = $LASTEXITCODE
    $cleanup
    if ($code -ne 0 -or $cleanup -notcontains 'PASS exact new handle cleanup removed synthetic partial receipt, safely retried same name, and protected existing pending/old Stable') {
        throw "native cleanup control failed or skipped ($code)"
    }
    Write-Output 'VERIFIED: isolated standard-user owned namespace, inactive Nightly preparation and exact-handle cleanup'
} finally {
    $env:TEMP = $oldTemp
    $env:TMP = $oldTmp
    # Only the wrapper's own unique synthetic build-output directory.
    Remove-Item -LiteralPath $work -Recurse
}
