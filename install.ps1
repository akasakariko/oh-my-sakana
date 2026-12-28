# Install Oh My Sakana (OMS) CLI on Windows:
#   irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

$repo = 'akasakariko/oh-my-sakana'
$installDir = if ($env:OMS_INSTALL_DIR) { $env:OMS_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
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
$asset = 'oms-windows-x86_64.zip'
$base = "https://github.com/$repo/releases/latest/download"

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("oms-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
$stage = $null
try {
    Write-Host "oms: downloading $asset"
    Invoke-WebRequest -Uri "$base/$asset" -OutFile (Join-Path $tmp $asset)
    Invoke-WebRequest -Uri "$base/$asset.sha256" -OutFile (Join-Path $tmp "$asset.sha256")

    $expected = ((Get-Content (Join-Path $tmp "$asset.sha256") -Raw).Trim() -split '\s+')[0]
    $actual = (Get-FileHash (Join-Path $tmp $asset) -Algorithm SHA256).Hash
    if ($actual -ine $expected) {
        throw "oms: SHA-256 mismatch for $asset"
    }

    Expand-Archive -Path (Join-Path $tmp $asset) -DestinationPath $tmp -Force
    New-Item -ItemType Directory -Force -Path $installDir | Out-Null
    $target = Join-Path $installDir 'oms.exe'
    # Run only the standalone archived member, under its final filename, on
    # the installation volume. Never overwrite a working OMS just to probe it.
    $stage = Join-Path $installDir ('.oms-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $stage | Out-Null
    $candidate = Join-Path $stage 'oms.exe'
    Copy-Item (Join-Path $tmp 'oms.exe') $candidate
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
        # Copy-Item treats an existing directory as a container rather than
        # the executable to replace. Refuse it while holding the writer lock.
        if (Test-Path -LiteralPath $target -PathType Container) {
            throw "oms: target is a directory: $target"
        }
        try {
            Copy-Item -LiteralPath $candidate -Destination $target -Force
        } catch {
            # A running oms.exe cannot be overwritten; rename it aside first.
            $old = "$target.old"
            if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
            [IO.File]::Move($target, $old)
            try {
                Copy-Item -LiteralPath $candidate -Destination $target -Force
            } catch {
                # Never leave the install directory without an oms.exe.
                Remove-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
                [IO.File]::Move($old, $target)
                throw
            }
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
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
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
