# Stable and Nightly installations

Requires a published Stable release containing the managed-install bootstrap.
A newer installer alone cannot make an older release role-capable.

For a new installation, the default channel is Stable. A compatible bootstrap
can enroll a fresh default into `~/.oms-managed` (macOS/Linux) or
`$HOME\oms-managed-v2` (Windows). An existing ordinary installation keeps its
legacy Stable updater and directory. An implicit custom install stays legacy.
Installers do not silently migrate or overwrite a managed installation.

## Choose a channel explicitly

Choose a new, nonexistent installation directory. To explicitly enroll
Nightly on macOS/Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.sh | OMS_CHANNEL=nightly sh
export PATH="$HOME/.oms-managed:$PATH"
oms update --check
```

On Windows PowerShell:

```powershell
$env:OMS_CHANNEL = 'nightly'
irm https://raw.githubusercontent.com/akasakariko/oh-my-sakana/main/install.ps1 | iex
Remove-Item Env:OMS_CHANNEL
$env:Path = "$HOME\oms-managed-v2;$env:Path"
oms update --check
```

Replace `nightly` with `stable` to explicitly enroll managed Stable. Set
`OMS_INSTALL_DIR` before running the installer to choose another new directory.
Windows requires the final name `oms-managed-v2`, a fixed local NTFS volume,
a trusted parent, and no reparse-point ancestors. The reserved Windows leaf
is case-insensitive for enrollment; do not use another spelling of it for a
sibling config directory. An old bootstrap or an
existing target causes an explicit managed installation to fail, not silently
install Stable. Add the actual reported installation path to PATH ahead of
other OMS binaries. Verify with `command -v oms` or `Get-Command oms`.

## Check, update and switch

```sh
oms update --check
oms update --check --channel nightly
oms update --check --channel stable
oms update
oms update --channel nightly
oms update --channel stable
```

The saved channel belongs to the managed installation and persists across
runs, independent of later normal application profile selection. Plain
`oms update` follows that channel. The check-only forms fetch release
metadata, not executable assets, and do not change the channel. On supported
builds `oms update --check --channel nightly --verify-metadata` reports the selected release
and platform asset metadata; it does not verify downloaded bytes or install
anything.

Stable follows GitHub Latest Stable, using plain SemVer releases. Nightly
follows the highest canonical published Nightly prerelease
(`vMAJOR.MINOR.PATCH-nightly.YYYYMMDD.N`) by SemVer, not publication date.
An explicit switch can intentionally select a lower SemVer; a same-channel
update never replaces the selected version with an older one. The coordinator
authenticates release assets and validates member identity before activation.
Failed/refused activation does not change the active release or channel.
Restart OMS sessions to use the newly activated worker.

Interactive managed installations can offer manual updates for the saved
channel. Legacy Nightly-stamped builds can query metadata if supported but
cannot self-update or switch without enrollment. Legacy Stable keeps its
existing updater. Source builds require rebuilding, not a release switch.

## Retained versions

Inactive distinct workers are retained because open processes may still use
them. Each successfully activated version may occupy roughly another binary's
worth of disk space. There is no automatic garbage collection or rollback
command. Do not manually remove individual workers or receipts. For cleanup,
stop all OMS processes of that installation, enroll a compatible version into
a new dedicated directory, verify the new path and sessions, then remove
only the retired installation's own directories. Keep shared `~/.sakana`
profiles and other installation namespaces intact.

[中文](RELEASE_CHANNELS_ZH.md) · [日本語](RELEASE_CHANNELS_JA.md)
