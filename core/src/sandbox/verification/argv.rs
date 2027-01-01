//! POSIX execvp may treat an unrecognized executable as a shell script.
//! Verification needs exec errors, not the possible fallback shell's exit.
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::raw::c_char;
use std::os::unix::{ffi::OsStrExt as _, process::CommandExt as _};
use std::process::Command;

struct Strings {
    _values: Vec<CString>,
    pointers: Vec<*const c_char>,
}
// SAFETY: the pointers refer only to immutable, separately allocated CString
// bytes owned by the same object; moving the object cannot move those bytes.
unsafe impl Send for Strings {}
// SAFETY: no mutation or exposure of the strings or pointers after build.
unsafe impl Sync for Strings {}
impl Strings {
    fn new(values: impl IntoIterator<Item = CString>) -> Self {
        let values: Vec<_> = values.into_iter().collect();
        let mut pointers: Vec<_> = values.iter().map(|x| x.as_ptr()).collect();
        pointers.push(std::ptr::null());
        Self {
            _values: values,
            pointers,
        }
    }
    fn pointers(&self) -> *const *const c_char {
        self.pointers.as_ptr()
    }
}
fn cstr(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(io::Error::other)
}

/// Install *last*, after every cwd, environment and sandbox hook. Only used
/// for the actual selected target, never a wrapper. These callers inherit
/// the environment except for their explicit Command::env*/env_remove edits.
pub(super) fn install(cmd: &mut Command) -> io::Result<()> {
    let program = cmd.get_program();
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (k, v) in cmd.get_envs() {
        if let Some(v) = v {
            env.insert(k.into(), v.into());
        } else {
            env.remove(k);
        }
    }
    let mut paths = Vec::new();
    if program.as_bytes().contains(&b'/') {
        paths.push(cstr(program)?);
    } else {
        let path = env
            .get(OsStr::new("PATH"))
            .map_or_else(|| OsStr::new("/bin:/usr/bin"), OsString::as_os_str);
        for dir in std::env::split_paths(path) {
            paths.push(cstr(dir.join(program).as_os_str())?);
        }
    }
    let args = Strings::new(
        std::iter::once(program)
            .chain(cmd.get_args())
            .map(cstr)
            .collect::<io::Result<Vec<_>>>()?,
    );
    let env = Strings::new(
        env.into_iter()
            .map(|(mut key, val)| {
                key.push("=");
                key.push(val);
                cstr(&key)
            })
            .collect::<io::Result<Vec<_>>>()?,
    );
    // SAFETY: the child only invokes execve and reads errno. All C
    // strings and NULL-terminated pointer arrays were built before forking.
    unsafe {
        cmd.pre_exec(move || {
            let mut error = libc::ENOENT;
            for path in &paths {
                libc::execve(path.as_ptr(), args.pointers(), env.pointers());
                let failed = io::Error::last_os_error();
                match failed.raw_os_error() {
                    Some(libc::ENOENT | libc::ENOTDIR) => (),
                    Some(libc::EACCES) => error = libc::EACCES,
                    _ => return Err(failed), // In particular, never use /bin/sh on ENOEXEC.
                }
            }
            Err(io::Error::from_raw_os_error(error))
        });
    }
    Ok(())
}
