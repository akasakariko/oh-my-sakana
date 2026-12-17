//! Build the trusted Windows PowerShell command line. The container cannot
//! read the host's policy registry, so mirror it read-only. Never select an
//! execution policy less restrictive than RemoteSigned or the host's own.
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winreg::{RegKey, HKEY};

/// Use the Windows installation's executable, not one found via the working
/// directory or PATH. No user command is ever run to discover the policy.
pub(crate) fn powershell_prefix() -> anyhow::Result<String> {
    const CAPACITY: u32 = 512;
    let mut buf = [0u16; CAPACITY as usize];
    // SAFETY: buf is writable for exactly the supplied capacity.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), CAPACITY) } as usize;
    anyhow::ensure!(
        len != 0 && len < buf.len(),
        "cannot locate the Windows system directory; refusing to start PowerShell"
    );
    let exe = PathBuf::from(OsString::from_wide(&buf[..len]))
        .join(r"WindowsPowerShell\v1.0\powershell.exe");
    let policy = host_policy().unwrap_or("Restricted");
    Ok(format!(
        "\"{}\" -ExecutionPolicy {policy} -NoLogo -NoProfile -NonInteractive -OutputFormat Text",
        exe.display()
    ))
}

fn optional<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn group_policy(hive: HKEY) -> io::Result<Option<String>> {
    let Some(key) = optional(
        RegKey::predef(hive).open_subkey(r"Software\Policies\Microsoft\Windows\PowerShell"),
    )?
    else {
        return Ok(None);
    };
    match optional(key.get_value::<u32, _>("EnableScripts"))? {
        None => Ok(None),
        Some(1) => Ok(Some(key.get_value("ExecutionPolicy")?)),
        Some(_) => Ok(Some("Restricted".to_owned())),
    }
}

fn local_policy(hive: HKEY) -> io::Result<Option<String>> {
    let Some(key) = optional(
        RegKey::predef(hive)
            .open_subkey(r"Software\Microsoft\PowerShell\1\ShellIds\Microsoft.PowerShell"),
    )?
    else {
        return Ok(None);
    };
    optional(key.get_value("ExecutionPolicy"))
}

fn bounded(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("AllSigned") {
        "AllSigned"
    } else if ["RemoteSigned", "Unrestricted", "Bypass"]
        .iter()
        .any(|p| value.eq_ignore_ascii_case(p))
    {
        "RemoteSigned"
    } else {
        "Restricted"
    }
}

// Windows PowerShell 5.1 precedence: machine GPO, user GPO, process,
// current user, local machine. Unknown, unreadable or unset => Restricted.
fn host_policy() -> io::Result<&'static str> {
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        if let Some(value) = group_policy(hive)? {
            return Ok(bounded(&value));
        }
    }
    if let Some(value) = std::env::var_os("PSExecutionPolicyPreference") {
        return Ok(bounded(&value.to_string_lossy()));
    }
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(value) = local_policy(hive)? {
            return Ok(bounded(&value));
        }
    }
    Ok("Restricted")
}

#[cfg(test)]
mod tests {
    use super::bounded;

    #[test]
    fn caps_script_policy_without_weakening_strict_hosts() {
        assert_eq!(bounded("AllSigned"), "AllSigned");
        assert_eq!(bounded("Restricted"), "Restricted");
        assert_eq!(bounded("unexpected"), "Restricted");
        assert_eq!(bounded("RemoteSigned"), "RemoteSigned");
        assert_eq!(bounded("Unrestricted"), "RemoteSigned");
    }
}
