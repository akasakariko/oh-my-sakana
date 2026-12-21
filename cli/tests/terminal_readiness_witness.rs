//! Isolated native diagnostic for readiness at the exact locked terminal backend.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod native {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };
    use std::{
        fs::File,
        io::{self, Read, Write},
        os::fd::{FromRawFd, RawFd},
        time::{Duration, Instant},
    };

    const INITIAL: (u16, u16) = (80, 24);
    const CHANGED: (u16, u16) = (93, 28);
    const DRAFT: &str = "draft-after-resize";

    fn ack(report: &mut File, phase: &str) -> io::Result<()> {
        let (w, h) = terminal::size()?;
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let ready = u8::from(fd.revents & libc::POLLIN != 0);
        let mut count: libc::c_int = -1;
        if unsafe { libc::ioctl(0, libc::FIONREAD, &mut count) } < 0 {
            count = -1;
        }
        writeln!(report, "{phase} {w} {h} {ready} {count}")?;
        report.flush()
    }

    fn termios() -> io::Result<libc::termios> {
        let mut mode = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(0, mode.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { mode.assume_init() })
    }

    fn mode_equivalent(a: &libc::termios, b: &libc::termios) -> bool {
        a.c_iflag == b.c_iflag
            && a.c_oflag == b.c_oflag
            && a.c_cflag == b.c_cflag
            && a.c_lflag == b.c_lflag
            && a.c_cc == b.c_cc
            && unsafe { libc::cfgetispeed(a) == libc::cfgetispeed(b) }
            && unsafe { libc::cfgetospeed(a) == libc::cfgetospeed(b) }
    }

    fn fixture_fd(name: &str, access: libc::c_int) -> io::Result<RawFd> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid fixture IPC fd");
        let fd = std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<RawFd>().ok())
            .filter(|fd| *fd > 2)
            .ok_or_else(invalid)?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, st.as_mut_ptr()) } < 0 {
            return Err(invalid());
        }
        if unsafe { st.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFIFO {
            return Err(invalid());
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || flags & libc::O_ACCMODE != access {
            return Err(invalid());
        }
        Ok(fd)
    }

    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }

    fn witness(mut commands: File, mut report: File) -> io::Result<()> {
        let mut control = [0];
        commands.read_exact(&mut control)?;
        if control != *b"I" || terminal::size()? != INITIAL {
            return Err(io::Error::other("initial PTY setup mismatch"));
        }
        let old_mode = termios()?;
        terminal::enable_raw_mode()?;
        let restore = Restore;
        if event::poll(Duration::ZERO)? {
            return Err(io::Error::other("unexpected startup terminal event"));
        }
        ack(&mut report, "READY")?;
        loop {
            commands.read_exact(&mut control)?;
            match control[0] {
                b'G' => break,
                b'C' => ack(&mut report, "CHECK")?,
                _ => return Err(io::Error::other("unknown witness control byte")),
            }
        }
        let deadline = Instant::now() + Duration::from_millis(420);
        let mut events = String::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if left.is_zero() {
                break;
            }
            if !event::poll(left.min(Duration::from_millis(30)))? {
                continue;
            }
            let kind = match event::read()? {
                Event::Resize(w, h) if (w, h) == CHANGED => 'R',
                Event::Key(k)
                    if k.kind == KeyEventKind::Press && k.modifiers == KeyModifiers::NONE =>
                {
                    match k.code {
                        KeyCode::Up => 'U',
                        KeyCode::Enter => 'E',
                        _ => 'X',
                    }
                }
                Event::Paste(s) if s == DRAFT => 'P',
                _ => 'X',
            };
            if events.len() == 16 {
                return Err(io::Error::other("unexpected terminal event flood"));
            }
            events.push(kind);
        }
        ack(&mut report, "AFTER")?;
        drop(restore);
        let restored = u8::from(mode_equivalent(&old_mode, &termios()?));
        writeln!(
            report,
            "RESULT {} {restored}",
            if events.is_empty() { "-" } else { &events }
        )?;
        report.flush()
    }

    #[test]
    #[ignore = "A controlling PTY and its private test pipes must be supplied by the witness"]
    fn readiness_worker() -> io::Result<()> {
        if std::env::var_os("OMS_SYNTHETIC_PTY_WITNESS").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return Err(io::Error::other(
                "the terminal witness requires its synthetic parent",
            ));
        }
        let command = fixture_fd("OMS_WITNESS_COMMAND_FD", libc::O_RDONLY)?;
        let report = fixture_fd("OMS_WITNESS_REPORT_FD", libc::O_WRONLY)?;
        if command == report {
            return Err(io::Error::other("fixture pipes must be distinct"));
        }
        witness(unsafe { File::from_raw_fd(command) }, unsafe {
            File::from_raw_fd(report)
        })
    }

    #[test]
    fn locked_crossterm_preserves_simultaneous_pty_readiness() {
        let driver = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/terminal_readiness_witness.py");
        let outcome = std::process::Command::new("python3")
            .args(["-B", "-u"])
            .arg(driver)
            .arg(std::env::current_exe().expect("resolve the same Rust test executable"))
            .status()
            .expect("start the private terminal witness");
        match outcome.code() {
            Some(0) => {}
            Some(1) => panic!("locked terminal backend lost an event in a verified ready batch"),
            _ => panic!("terminal witness infrastructure/setup failed: {outcome}"),
        }
    }
}
