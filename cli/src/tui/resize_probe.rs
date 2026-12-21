//! One-use diagnostic for the disposable startup-update PTY. No terminal I/O.
#[cfg(unix)]
use anyhow::ensure;
use anyhow::{bail, Result};
use crossterm::event::{Event, KeyCode};
use ratatui::{buffer::Buffer, layout::Position};
use std::{
    ptr::NonNull,
    sync::{
        atomic::{AtomicU8, Ordering::Relaxed},
        Arc,
    },
};

const ENV: &str = "OMS_SYNTHETIC_RESIZE_PROBE_FD";
const PAGE: usize = 4096;
const START: usize = 64;
#[cfg(unix)]
const MAGIC: &[u8] = b"OMS synthetic resize probe 430dbba v1\0";
pub(super) const DRAFT: &str = "draft-after-resize";

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Read = 0,
    Sent = 7,
    Received = 14,
    Intercepted = 21,
}

#[derive(Clone, Copy)]
pub(super) struct Shape(usize, bool);

impl Shape {
    pub(super) fn of(ev: &Event) -> Self {
        match ev {
            Event::Resize(_, _) => Self(0, false),
            Event::Key(k) if k.code == KeyCode::Up => Self(1, false),
            Event::Key(k) if k.code == KeyCode::Enter => Self(2, false),
            Event::Paste(value) => Self(3, value == DRAFT),
            Event::Key(_) => Self(5, false),
            _ => Self(6, false),
        }
    }
}

pub(super) struct Probe {
    page: NonNull<AtomicU8>,
}

// The mapping is owned by the last Arc. Counter access uses atomic bytes only;
// the fixture writes the magic before launch and only reads counters afterward.
unsafe impl Send for Probe {}
unsafe impl Sync for Probe {}

impl Probe {
    pub(super) fn from_env() -> Result<Option<Arc<Self>>> {
        let Some(value) = std::env::var_os(ENV) else {
            return Ok(None);
        };
        #[cfg(unix)]
        {
            Self::open(value).map(|p| Some(Arc::new(p)))
        }
        #[cfg(not(unix))]
        {
            let _ = value;
            bail!("synthetic resize probe needs Unix")
        }
    }

    #[cfg(unix)]
    fn open(value: std::ffi::OsString) -> Result<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let text = value
            .to_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| anyhow::anyhow!("invalid synthetic resize probe fd"))?;
        let fd = text.parse::<libc::c_int>()?;
        ensure!(fd > 2, "unsafe synthetic resize probe fd");
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        ensure!(
            unsafe { libc::fstat(fd, st.as_mut_ptr()) } == 0,
            "probe fstat failed"
        );
        let st = unsafe { st.assume_init() };
        ensure!(
            st.st_mode & libc::S_IFMT == libc::S_IFREG
                && st.st_nlink == 0
                && st.st_size == PAGE as libc::off_t,
            "probe fd must be the fixture's unlinked page"
        );
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && flags & libc::O_ACCMODE == libc::O_RDWR,
            "probe fd is not read/write"
        );
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("map synthetic resize probe failed");
        }
        let Some(page) = NonNull::new(ptr.cast::<AtomicU8>()) else {
            unsafe { libc::munmap(ptr, PAGE) };
            bail!("null synthetic resize probe mapping");
        };
        let mapping = Self { page };
        let alignment = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        ensure!(
            alignment > 0
                && ptr.cast::<u8>().align_offset(alignment as usize) == 0
                && MAGIC
                    .iter()
                    .enumerate()
                    .all(|(i, b)| mapping.byte(i).load(Relaxed) == *b),
            "invalid synthetic resize probe page"
        );
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        mapping.slot(35).store(1, Relaxed); // armed
        Ok(mapping)
    }

    fn byte(&self, offset: usize) -> &AtomicU8 {
        assert!(offset < PAGE);
        unsafe { &*self.page.as_ptr().add(offset) }
    }

    fn slot(&self, index: usize) -> &AtomicU8 {
        self.byte(START + index)
    }

    fn increase(&self, index: usize) {
        let _ = self
            .slot(index)
            .try_update(Relaxed, Relaxed, |n| n.checked_add(1));
    }

    pub(super) fn event(&self, phase: Phase, Shape(kind, exact): Shape) {
        let offset = phase as usize;
        self.increase(offset + kind);
        if exact {
            self.increase(offset + 4);
        }
    }

    pub(super) fn input_error(&self, polling: bool) {
        self.increase(if polling { 28 } else { 29 });
    }

    pub(super) fn draft(&self, exact: bool) {
        self.slot(30).store(u8::from(exact), Relaxed);
        if exact {
            self.slot(31).store(1, Relaxed);
        }
    }

    pub(super) fn deferred_paint(&self) {
        self.increase(32);
    }

    pub(super) fn painted(&self, buf: &Buffer, cursor: Option<Position>) {
        self.increase(33);
        let exact = cursor.is_some_and(|p| {
            let len = DRAFT.len() as u16;
            p.x.checked_sub(len).is_some_and(|start| {
                (start..p.x).zip(DRAFT.bytes()).all(|(x, ch)| {
                    buf.cell((x, p.y))
                        .is_some_and(|cell| cell.symbol().as_bytes() == [ch])
                })
            })
        });
        if exact {
            self.slot(34).store(1, Relaxed);
        }
    }
}

#[cfg(unix)]
impl Drop for Probe {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.page.as_ptr().cast(), PAGE) };
    }
}
