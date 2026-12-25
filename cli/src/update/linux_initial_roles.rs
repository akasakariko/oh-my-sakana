//! Initial equal-image role handoff only. The actual active source receipt is
//! still the *launcher* receipt. This must not be used to authorize an upgrade
//! or infer the identity of a later, different worker. No CLI entry point,
//! spawn, inherited-FD conversion or legacy migration is exposed.
//!
//! Both sides independently resolve the owner-controlled physical install and
//! receipt namespace with existing runtime policy. Hold the install read lock
//! and real image descriptors while checking the handoff. The coordinator
//! must keep the launcher's guard until its owned child has completed its
//! entry check. This is a cooperative install protocol, not a same-user
//! adversary or executable-signature boundary.

use super::*;
use std::os::{fd::AsRawFd, unix::net::UnixDatagram};

const WORKER: &str = "oms-managed-v1";
const MARKER: &[u8] = b"OMS-INITIAL-WORKER/1\0";
const FRAME_LEN: usize = MARKER.len() + 4 * 8;

pub(in crate::update) struct InitialImages {
    launcher: File,
    worker: File,
    _reader: HeldLock,
}

fn image_id(file: &File) -> Result<FileId> {
    let m = file.metadata()?;
    ensure!(m.is_file(), "expected regular OMS image");
    Ok(FileId(m.dev(), m.ino()))
}

/// A real launcher must retain both the private parent endpoint and shared
/// transaction lock until it has established the child entry outcome. An
/// endpoint alone does not identify or own a spawned process.
pub(in crate::update) struct LaunchGuard<'a> {
    _issuer: UnixDatagram,
    _images: &'a InitialImages,
}

impl InitialImages {
    /// Read-only: does not create or repair the worker. Its fixed leaf must
    /// be an independent copy, not a link to the public launcher/anchor.
    pub(in crate::update) fn open(
        install: &Dir,
        resolve: impl FnOnce(&Dir, bool) -> Result<Option<Dir>>,
        installed: &Version,
    ) -> Result<Self> {
        validate_parent(install)?;
        let state = private_child(install, STATE, false)?.context("missing OMS managed state")?;
        let reader = lock(&state, false)?.context("missing OMS transaction lock")?;
        // Keep our reader across the normal validated read (its shared lock
        // is compatible) and the independent copy's hash. No writer gap.
        let snap = read(install, resolve, Some(installed))?;
        ensure!(
            snap.configured == Some(Channel::Stable),
            "initial role pair requires Stable"
        );
        let receipt = snap
            .official
            .context("missing active official OMS source")?;
        let launcher = snap.observed.context("missing public OMS image")?.handle;
        let mut worker = open_file(install, WORKER)?.into_std();
        let lm = launcher.metadata()?;
        let wm = worker.metadata()?;
        ensure!(
            owned_std(&lm)
                && owned_std(&wm)
                && lm.mode() & 0o100 != 0
                && wm.mode() & 0o100 != 0
                && wm.nlink() == 1
                && image_id(&launcher)? != image_id(&worker)?,
            "initial OMS role images must be independent owner-controlled executables"
        );
        receipt.check_initial_replica(wm.len(), &mut worker)?;
        ensure!(
            image_id(&open_file(install, WORKER)?.into_std())? == image_id(&worker)?
                && image_id(&open_file(install, BIN)?.into_std())? == image_id(&launcher)?,
            "initial OMS role paths changed"
        );
        Ok(Self {
            launcher,
            worker,
            _reader: reader,
        })
    }

    fn frame(&self) -> Result<[u8; FRAME_LEN]> {
        let l = image_id(&self.launcher)?;
        let w = image_id(&self.worker)?;
        let mut frame = [0; FRAME_LEN];
        frame[..MARKER.len()].copy_from_slice(MARKER);
        for (field, id) in frame[MARKER.len()..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([l.0, l.1, w.0, w.1])
        {
            field.copy_from_slice(&id.to_le_bytes());
        }
        Ok(frame)
    }

    /// The frame is not a secret, and the name/bytes alone do not establish a
    /// role. Only code actually executing the pinned launcher may mint this
    /// anonymous endpoint. Its CLOEXEC default remains intact: a future
    /// process-owning launcher must explicitly pass this one FD only.
    pub(in crate::update) fn inherited_endpoint(&self) -> Result<(LaunchGuard<'_>, UnixDatagram)> {
        ensure!(
            image_id(&File::open("/proc/self/exe")?)? == image_id(&self.launcher)?,
            "current process is not the pinned OMS launcher"
        );
        let (issuer, inherited) = UnixDatagram::pair()?;
        issuer.send(&self.frame()?)?;
        Ok((
            LaunchGuard {
                _issuer: issuer,
                _images: self,
            },
            inherited,
        ))
    }

    /// Called only by the proposed private worker entry, before CLI/config
    /// initialization. Consume the single endpoint. No input-controlled PID,
    /// image pathname, env flag or version string supplies role authority.
    pub(in crate::update) fn accept_worker(&self, inherited: UnixDatagram) -> Result<()> {
        ensure!(
            image_id(&File::open("/proc/self/exe")?)? == image_id(&self.worker)?,
            "current process is not the pinned OMS worker"
        );
        // SAFETY: getppid has no arguments or Rust memory effects.
        let parent = unsafe { libc::getppid() };
        ensure!(parent > 1, "missing live OMS launcher");
        require_parent_socket(&inherited, parent)?;
        let running_parent = File::open(format!("/proc/{parent}/exe"))?;
        ensure!(
            image_id(&running_parent)? == image_id(&self.launcher)?,
            "parent process is not the pinned OMS launcher"
        );
        receive_frame(&inherited, &self.frame()?)?;
        // Refuse orphan/reparenting while verifying. Cooperative parent must
        // remain alive until its child acknowledges admission.
        // SAFETY: getppid has no arguments or Rust memory effects.
        ensure!(unsafe { libc::getppid() } == parent, "OMS launcher exited");
        Ok(())
    }
}

fn require_parent_socket(socket: &UnixDatagram, expected_pid: libc::pid_t) -> Result<()> {
    ensure!(
        socket.local_addr()?.is_unnamed() && socket.peer_addr()?.is_unnamed(),
        "expected private OMS socketpair"
    );
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: live socket FD and valid writable credential/length buffers.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        len as usize == std::mem::size_of::<libc::ucred>(),
        "missing OMS socket credentials"
    );
    // SAFETY: successful getsockopt initialized a full Linux ucred.
    let cred = unsafe { cred.assume_init() };
    ensure!(
        cred.pid == expected_pid && cred.uid == euid(),
        "OMS role socket was not created by the parent"
    );
    Ok(())
}

fn receive_frame(socket: &UnixDatagram, expected: &[u8; FRAME_LEN]) -> Result<()> {
    socket.set_nonblocking(true)?;
    let mut actual = [0; FRAME_LEN + 1];
    let n = socket.recv(&mut actual)?;
    ensure!(
        &actual[..n] == expected,
        "invalid initial OMS worker role frame"
    );
    Ok(())
}

#[test]
fn local_role_frame_requires_exact_size_and_kernel_creator() -> Result<()> {
    let frame = [42; FRAME_LEN];
    let (issuer, child_end) = UnixDatagram::pair()?;
    let pid = libc::pid_t::try_from(std::process::id())?;
    require_parent_socket(&child_end, pid)?;
    assert!(require_parent_socket(&child_end, pid.saturating_sub(1)).is_err());
    assert!(receive_frame(&child_end, &frame).is_err());
    for message in [
        frame[..1].to_vec(),
        vec![42; FRAME_LEN + 1],
        vec![41; FRAME_LEN],
    ] {
        issuer.send(&message)?;
        assert!(receive_frame(&child_end, &frame).is_err());
    }
    issuer.send(&frame)?;
    receive_frame(&child_end, &frame)?;
    assert!(receive_frame(&child_end, &frame).is_err());
    Ok(())
}
