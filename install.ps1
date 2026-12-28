# Install Oh My Sakana (OMS) CLI on Windows:
#   irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

# Do not interpret a requested Nightly as ordinary Stable. Managed Windows
# enrollment remains unavailable until its transaction and role checks exist.
if ($args.Count -ne 0) { throw 'oms: use OMS_CHANNEL=stable or OMS_CHANNEL=nightly (no arguments)' }
$channel = if (Test-Path Env:OMS_CHANNEL) { $env:OMS_CHANNEL } else { 'stable' }
if ($channel -ceq 'nightly') {
    throw 'oms: managed Nightly installation is not yet supported on Windows; no files changed'
}
if ($channel -cne 'stable') {
    throw 'oms: invalid OMS_CHANNEL; use stable or nightly'
}

$repo = 'akasakariko/oh-my-sakana'
$installDir = if ($env:OMS_INSTALL_DIR) { $env:OMS_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
function Assert-LegacyTarget {
    foreach ($name in @('.oms-generations-v2', '.oms-updates-v1')) {
        $marker = Join-Path $installDir $name
        # Get-Item observes a dangling link itself as well as regular paths.
        if (Get-Item -LiteralPath $marker -Force -ErrorAction SilentlyContinue) {
            throw 'oms: managed installation exists; use its coordinator to update it'
        }
    }
}
Assert-LegacyTarget
$asset = 'oms-windows-x86_64.zip'
$base = "https://github.com/$repo/releases/latest/download"

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("oms-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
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
    Assert-LegacyTarget
    $target = Join-Path $installDir 'oms.exe'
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
        try {
            Copy-Item (Join-Path $tmp 'oms.exe') $target -Force
        } catch {
            # A running oms.exe cannot be overwritten; rename it aside first.
            $old = "$target.old"
            if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }
            Rename-Item $target $old
            try {
                Copy-Item (Join-Path $tmp 'oms.exe') $target -Force
            } catch {
                # Never leave the install directory without an oms.exe.
                Remove-Item $target -Force -ErrorAction SilentlyContinue
                Rename-Item $old $target
                throw
            }
            Remove-Item $old -Force -ErrorAction SilentlyContinue
        }
    } finally {
        $lock.Dispose()
    }
    Write-Host "oms: installed to $target"
    if (($env:PATH -split ';') -notcontains $installDir) {
        Write-Host "oms: add $installDir to your PATH"
    }
    & $target --version
} finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
