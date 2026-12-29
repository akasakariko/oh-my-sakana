//! A short, cooperative publication gate for OMS file-tool writes. Key it by
//! the pinned directory, not the original inode: both creation and replacement
//! change what that name denotes. The guard stays alive through the rename.
//! Shell commands and external editors do not participate.
use std::io;

use cap_std::fs::Dir;

#[derive(Clone, Copy)]
pub enum Operation {
    Ordinary,
    Checked,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn busy() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "file update in progress; retry")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub struct Gate(Option<std::fs::File>);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Gate {
    pub fn acquire(dir: &Dir, operation: Operation) -> io::Result<Self> {
        use std::fs::TryLockError;
        let acquire = || -> io::Result<std::fs::File> {
            let file = dir.open(".")?.into_std();
            match operation {
                Operation::Checked => file.try_lock(),
                Operation::Ordinary => file.try_lock_shared(),
            }
            .map_err(|err| match err {
                TryLockError::WouldBlock => busy(),
                TryLockError::Error(err) => err,
            })?;
            Ok(file)
        };
        match acquire() {
            Ok(file) => Ok(Self(Some(file))),
            // Preserve legacy operations in a non-readable directory or on
            // an FS without flock. A checked edit must never silently opt out.
            Err(err)
                if matches!(operation, Operation::Ordinary)
                    && matches!(
                        err.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
                    ) =>
            {
                Ok(Self(None))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Gate {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

// Windows does not provide byte-range locking on a directory. A local named
// mutex binds the critical section to a volume and directory file ID,
// including case aliases and replaced files, without leaving a lock file.
#[cfg(windows)]
mod windows {
    use std::marker::PhantomData;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::ptr;
    use std::rc::Rc;

    use cap_fs_ext::MetadataExt as _;
    use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    use super::*;

    pub struct Gate {
        handle: OwnedHandle,
        // A Windows mutex must be released by the thread that acquired it.
        _thread: PhantomData<Rc<()>>,
    }

    impl Gate {
        pub fn acquire(dir: &Dir, _: Operation) -> io::Result<Self> {
            let id = dir.dir_metadata()?;
            let name: Vec<_> = format!(r"Local\OMS.FileCommit.1.{:x}.{:x}", id.dev(), id.ino())
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: name is NUL-terminated and valid for this call.
            let raw = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateMutexW returned an owned, valid handle.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            // SAFETY: handle is open throughout the wait.
            match unsafe { WaitForSingleObject(handle.as_raw_handle(), 2_000) } {
                WAIT_ABANDONED | WAIT_OBJECT_0 => Ok(Self {
                    handle,
                    _thread: PhantomData,
                }),
                WAIT_TIMEOUT => Err(busy()),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            // SAFETY: the guard owns this mutex on the current thread.
            unsafe { ReleaseMutex(self.handle.as_raw_handle()) };
        }
    }
}

#[cfg(windows)]
pub use windows::Gate;

// A new checked editor must not advertise a protected commit on platforms
// without a native gate. Existing file tools retain their old behavior.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub struct Gate;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl Gate {
    pub fn acquire(_: &Dir, op: Operation) -> io::Result<Self> {
        match op {
            Operation::Ordinary => Ok(Self),
            Operation::Checked => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "checked file updates are not supported on this platform",
            )),
        }
    }
}
