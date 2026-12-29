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
        let (w, h) = window(0)?;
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
        if control != *b"I" || window(0)? != INITIAL {
            return Err(io::Error::other("initial PTY setup mismatch"));
        }
        let old_mode = termios()?;
        terminal::enable_raw_mode()?;
        let restore = Restore;
        let raw = termios()?;
        if raw.c_lflag & libc::ICANON != 0
            || raw.c_cc[libc::VMIN] != 1
            || raw.c_cc[libc::VTIME] != 0
        {
            return Err(io::Error::other("raw PTY did not select VMIN=1, VTIME=0"));
        }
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

    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, OwnedFd},
            unix::ffi::OsStrExt as _,
        },
        sync::mpsc,
        thread,
    };

    fn failure(reason: &'static str) -> io::Error {
        io::Error::other(reason)
    }

    fn open_fd(raw: RawFd) -> OwnedFd {
        unsafe { OwnedFd::from_raw_fd(raw) }
    }

    // There is only one non-ignored test in this binary, which is the
    // sole creator of pipes and processes. On Darwin, pipe() has no
    // CLOEXEC variant; both ends are set before any possible fork below.
    fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut raw = [-1, -1];
        #[cfg(target_os = "linux")]
        let result = unsafe { libc::pipe2(raw.as_mut_ptr(), libc::O_CLOEXEC) };
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::pipe(raw.as_mut_ptr()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let pair = (open_fd(raw[0]), open_fd(raw[1]));
        if raw.iter().any(|&fd| fd <= 2) {
            return Err(failure("fixture requires ordinary stdio descriptor slots"));
        }
        #[cfg(target_os = "macos")]
        for fd in raw {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(pair)
    }

    fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn window(fd: RawFd) -> io::Result<(u16, u16)> {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((size.ws_col, size.ws_row))
    }

    // Don't use terminal::size() as a probe: its fallback could spawn
    // tput. Public Crossterm poll/read and raw-mode APIs remain unchanged.

    fn resize_pty(fd: RawFd, dims: (u16, u16)) -> io::Result<()> {
        let size = libc::winsize {
            ws_col: dims.0,
            ws_row: dims.1,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn allocated_pair() -> io::Result<(OwnedFd, OwnedFd)> {
        // Master and slave are explicitly opened without claiming a
        // terminal for the parent. A live master pins this freshly
        // allocated slave. This is the only ptsname caller in this test.
        let master = unsafe {
            libc::open(
                c"/dev/ptmx".as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = open_fd(master);
        let fd = master.as_raw_fd();
        if unsafe { libc::grantpt(fd) } < 0 || unsafe { libc::unlockpt(fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let name = unsafe { libc::ptsname(fd) };
        if name.is_null() {
            return Err(io::Error::last_os_error());
        }
        let slave = unsafe { libc::open(name, libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if slave < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = open_fd(slave);
        if fd <= 2 || slave.as_raw_fd() <= 2 {
            return Err(failure("private PTY overlapped stdio"));
        }
        resize_pty(fd, INITIAL)?;
        Ok((master, slave))
    }

    fn private_pty(deadline: Instant) -> io::Result<(OwnedFd, OwnedFd)> {
        // If an allocator syscall itself stalls, time out without waiting
        // for a thread join. This thread never spawns a process or touches
        // the ambient terminal. If it completes late, its FDs drop.
        let (send, recv) = mpsc::sync_channel(1);
        thread::Builder::new().spawn(move || {
            let _ = send.send(allocated_pair());
        })?;
        recv.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| failure("isolated PTY allocation deadline expired"))?
    }

    fn require_reapable_child() -> io::Result<()> {
        let mut sigchld = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), sigchld.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let sigchld = unsafe { sigchld.assume_init() };
        if sigchld.sa_sigaction != libc::SIG_DFL || sigchld.sa_flags & libc::SA_NOCLDWAIT != 0 {
            return Err(failure(
                "direct fixture requires an owned, explicitly reapable child",
            ));
        }
        Ok(())
    }

    // Parent gets a PID as soon as fork returns. Child performs only POSIX
    // async-signal-safe operations; all strings, pointers and FDs preexist.
    fn launch(
        executable: &std::path::Path,
        args: &[&str],
        vars: &[(&str, String)],
        inherited: &[RawFd],
        terminal_input: RawFd,
        isolated_output: RawFd,
    ) -> io::Result<libc::pid_t> {
        let exe = CString::new(executable.as_os_str().as_bytes())?;
        let args: Vec<_> = args
            .iter()
            .map(|s| CString::new(*s))
            .collect::<Result<_, _>>()?;
        let env: Vec<_> = vars
            .iter()
            .map(|(key, value)| CString::new(format!("{key}={value}")))
            .collect::<Result<_, _>>()?;
        let mut argv = vec![exe.as_ptr()];
        argv.extend(args.iter().map(|s| s.as_ptr()));
        argv.push(std::ptr::null());
        let mut envp: Vec<_> = env.iter().map(|s| s.as_ptr()).collect();
        envp.push(std::ptr::null());
        if terminal_input <= 2 || isolated_output <= 2 || inherited.iter().any(|&fd| fd <= 2) {
            return Err(failure("fixture descriptor overlaps stdio"));
        }
        // Set a fresh default/unblocked alarm in the child before exec,
        // so even a stalled child bootstrap has an independent bound.
        let mut alarm_signal: libc::sigaction = unsafe { std::mem::zeroed() };
        alarm_signal.sa_sigaction = libc::SIG_DFL;
        let mut alarm_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut alarm_signal.sa_mask);
            libc::sigemptyset(&mut alarm_mask);
            libc::sigaddset(&mut alarm_mask, libc::SIGALRM);
        }
        // The standalone test binary has no other child lifetimes or
        // SIGCHLD changes; reject automatically reaping launchers.
        require_reapable_child()?;
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            unsafe {
                if libc::sigaction(libc::SIGALRM, &alarm_signal, std::ptr::null_mut()) < 0
                    || libc::sigprocmask(libc::SIG_UNBLOCK, &alarm_mask, std::ptr::null_mut()) < 0
                {
                    libc::_exit(124);
                }
                libc::alarm(6);
                if libc::setsid() < 0 {
                    libc::_exit(125);
                }
                if libc::dup2(terminal_input, 0) < 0
                    || libc::dup2(isolated_output, 1) < 0
                    || libc::dup2(isolated_output, 2) < 0
                {
                    libc::_exit(126);
                }
                for &fd in inherited {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        libc::_exit(126);
                    }
                }
                libc::execve(exe.as_ptr(), argv.as_ptr(), envp.as_ptr());
                libc::_exit(127);
            }
        }
        Ok(pid)
    }

    fn wait_status(pid: libc::pid_t) -> io::Result<Option<i32>> {
        let mut status = 0;
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        match result {
            0 => Ok(None),
            actual if actual == pid => Ok(Some(status)),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    struct OwnedChild {
        pid: Option<libc::pid_t>,
    }

    impl OwnedChild {
        fn wait_until(&mut self, until: Instant) -> io::Result<Option<i32>> {
            let Some(pid) = self.pid else {
                return Err(failure("direct child already reaped or no longer owned"));
            };
            while Instant::now() < until {
                match wait_status(pid) {
                    Ok(Some(status)) => {
                        self.pid = None;
                        return Ok(Some(status));
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(3)),
                    Err(err) => {
                        if err.raw_os_error() == Some(libc::ECHILD) {
                            self.pid = None;
                        }
                        return Err(err);
                    }
                }
            }
            Ok(None)
        }

        fn stop(&mut self) -> io::Result<Option<i32>> {
            let Some(pid) = self.pid else { return Ok(None) };
            // Check that this is still our unreaped direct child. There
            // is no other waiter; even if it exits before kill, its PID
            // cannot be reused until we've reaped it.
            if let Some(status) = self.wait_until(Instant::now() + Duration::from_millis(4))? {
                return Ok(Some(status));
            }
            if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            self.wait_until(Instant::now() + Duration::from_millis(250))
        }
    }

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if self.pid.is_some() {
                let _ = self.stop();
            }
        }
    }

    fn worker_pipe(raw: RawFd, deadline: Instant) -> io::Result<bool> {
        loop {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(false);
            };
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = left.as_millis().clamp(1, 25) as libc::c_int;
            let r = unsafe { libc::poll(&mut pfd, 1, millis) };
            if r > 0 {
                return Ok(true);
            }
            if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::last_os_error());
            }
        }
    }

    fn row(file: &mut File, deadline: Instant) -> io::Result<String> {
        let mut bytes = Vec::with_capacity(64);
        let mut next = [0];
        while bytes.len() < 128 && worker_pipe(file.as_raw_fd(), deadline)? {
            match file.read(&mut next) {
                Ok(0) => return Err(failure("report EOF")),
                Ok(_) if next[0] == b'\n' => {
                    return String::from_utf8(bytes).map_err(|_| failure("invalid fixed report"))
                }
                Ok(_) => bytes.push(next[0]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Err(failure("bounded report timeout or oversized row"))
    }

    const PAYLOAD: &[u8] = b"\x1b[A\r\x1b[200~draft-after-resize\x1b[201~";

    fn command_checked(
        name: &str,
        control: &mut File,
        report: &mut File,
        deadline: Instant,
        dims: (u16, u16),
        input: bool,
    ) -> io::Result<()> {
        control.write_all(if name == "READY" { b"I" } else { b"C" })?;
        let evidence = row(report, deadline)?;
        let fields: Vec<_> = evidence.split_ascii_whitespace().collect();
        let expected = format!("{name} {} {} {}", dims.0, dims.1, u8::from(input));
        let count = fields.get(4).and_then(|s| s.parse::<usize>().ok());
        if fields.len() != 5
            || !evidence.starts_with(&(expected + " "))
            || count != Some(if input { PAYLOAD.len() } else { 0 })
        {
            return Err(failure(
                "owned raw PTY did not certify the exact ready byte count and window",
            ));
        }
        println!(
            "phase {name} level-ready={} pending={}",
            u8::from(input),
            count.unwrap()
        );
        Ok(())
    }

    fn require_quiet_pty(master: &mut File) -> io::Result<()> {
        // The child has no reason to write to its private PTY: libtest
        // output is isolated and all phase/result traffic is on a pipe.
        // Discard any byte without logging its value; any such output is
        // an infrastructure error, not a terminal event or pass.
        let mut byte = [0];
        match master.read(&mut byte) {
            Ok(0) => Ok(()), // slave closed, no bytes awaiting drain
            Ok(_) => Err(failure("unexpected output queued on private PTY")),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::EIO) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn run_direct(case: &str, budget: Duration) -> io::Result<Option<String>> {
        let start = Instant::now();
        let deadline = start + budget;
        println!("phase {case} open-private-pty");
        let (master, slave) = private_pty(deadline)?;
        let (cmd_r, cmd_w) = pipe()?;
        let (rep_r, rep_w) = pipe()?;
        nonblocking(&cmd_w)?;
        nonblocking(&rep_r)?;
        // Don't put the libtest banner on the controlling PTY. Darwin
        // drains a session leader's tty on exit, even after a signal.
        let isolated_output = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        let path = std::env::current_exe()?;
        if Instant::now() >= deadline {
            return Err(failure("direct start deadline expired"));
        }
        println!("phase {case} start-child");
        let mut child = OwnedChild {
            pid: Some(launch(
                &path,
                &[
                    "--ignored",
                    "--exact",
                    "native::direct_worker",
                    "--nocapture",
                ],
                &[
                    // Crossterm itself calls terminal::size() when
                    // decoding Resize. Its exceptional fallback must
                    // not find tput via libc's default executable PATH.
                    ("PATH", "/dev/null".to_owned()),
                    ("OMS_READY_ROLE", case.to_owned()),
                    ("OMS_WITNESS_COMMAND_FD", cmd_r.as_raw_fd().to_string()),
                    ("OMS_WITNESS_REPORT_FD", rep_w.as_raw_fd().to_string()),
                ],
                &[cmd_r.as_raw_fd(), rep_w.as_raw_fd()],
                slave.as_raw_fd(),
                isolated_output.as_raw_fd(),
            )?),
        };
        drop(slave);
        drop(isolated_output);
        drop(cmd_r);
        drop(rep_w);
        let mut master = File::from(master);
        let mut control = File::from(cmd_w);
        let mut report = File::from(rep_r);

        if case == "pre-ready" {
            if row(&mut report, deadline)? != "PARKED" {
                return Err(failure("watchdog control did not reach finite park"));
            }
            let observation = row(&mut report, deadline);
            if observation.is_ok() || Instant::now() < deadline {
                return Err(failure(
                    "fixture child did not remain parked until deadline",
                ));
            }
            require_quiet_pty(&mut master)?;
            let status = child
                .stop()?
                .ok_or_else(|| failure("fault child was not reaped"))?;
            require_quiet_pty(&mut master)?;
            let mut byte = [0];
            if !libc::WIFSIGNALED(status)
                || libc::WTERMSIG(status) != libc::SIGKILL
                || report.read(&mut byte)? != 0
                || start.elapsed() >= budget + Duration::from_millis(500)
            {
                return Err(failure(
                    "owned child deadline, signal, or report EOF not verified",
                ));
            }
            println!("phase {case} deadline SIGKILL reap EOF PTY-quiet");
            return Ok(None);
        }

        let result = (|| {
            command_checked("READY", &mut control, &mut report, deadline, INITIAL, false)?;
            println!("phase {case} READY");
            let orders: &[bool] = match case {
                "resize-first" => &[true, false],
                "tty-first" => &[false, true],
                "resize-only" => &[true],
                "tty-only" => &[false],
                _ => return Err(failure("unknown fixture order")),
            };
            let (mut resize, mut input) = (false, false);
            for &source in orders {
                if source {
                    resize_pty(master.as_raw_fd(), CHANGED)?;
                    resize = true;
                } else {
                    master.write_all(PAYLOAD)?;
                    input = true;
                }
                command_checked(
                    "CHECK",
                    &mut control,
                    &mut report,
                    deadline,
                    if resize { CHANGED } else { INITIAL },
                    input,
                )?;
                println!("phase {case} CHECK");
            }
            control.write_all(b"G")?;
            println!("phase {case} GO");
            let after = row(&mut report, deadline)?;
            let events = row(&mut report, deadline)?;
            let fields: Vec<_> = events.split_ascii_whitespace().collect();
            if fields.len() != 3
                || fields[0] != "RESULT"
                || fields[2] != "1"
                || !fields[1].bytes().all(|b| b"RUEPX-".contains(&b))
            {
                return Err(failure("bad result or terminal flags not restored"));
            }
            let after_fields: Vec<_> = after.split_ascii_whitespace().collect();
            if after_fields.len() != 5
                || after_fields[0] != "AFTER"
                || after_fields[4].parse::<i32>().is_err()
            {
                return Err(failure("bad final queue counts"));
            }
            let keys = fields[1].replace('R', "");
            let matched = fields[1].matches('R').count() == usize::from(resize)
                && keys == if input { "UEP" } else { "" };
            Ok(format!(
                "result {case} {} {} {}",
                u8::from(matched),
                fields[1],
                after_fields[4]
            ))
        })();
        if result.is_err() {
            child
                .stop()?
                .ok_or_else(|| failure("failed direct worker was not reaped"))?;
            println!("phase {case} failure-child-reaped");
        } else {
            require_quiet_pty(&mut master)?;
            if child.wait_until(deadline)? != Some(0) {
                return Err(failure(
                    "direct worker did not exit by deadline with success",
                ));
            }
            let mut byte = [0];
            if report.read(&mut byte)? != 0 {
                return Err(failure("report not at EOF immediately after direct reap"));
            }
            require_quiet_pty(&mut master)?;
            println!("phase {case} child-reaped EOF PTY-quiet");
        }
        result.map(Some)
    }

    #[test]
    #[ignore = "exec only, with validated private PTY and owned fixture pipes"]
    fn direct_worker() -> io::Result<()> {
        let mut report = File::from(open_fd(fixture_fd(
            "OMS_WITNESS_REPORT_FD",
            libc::O_WRONLY,
        )?));
        let control = File::from(open_fd(fixture_fd(
            "OMS_WITNESS_COMMAND_FD",
            libc::O_RDONLY,
        )?));
        let role = std::env::var("OMS_READY_ROLE").map_err(|_| failure("missing worker role"))?;
        let me = unsafe { libc::getpid() };
        if unsafe { libc::getsid(0) != me || libc::getpgrp() != me }
            || unsafe { libc::ioctl(0, libc::TIOCSCTTY as _, 0) } < 0
            || unsafe { libc::tcsetpgrp(0, me) } < 0
        {
            return Err(failure(
                "worker did not acquire its own foreground terminal",
            ));
        }
        let tty = File::open("/dev/tty")?;
        for fd in [0, tty.as_raw_fd()] {
            if unsafe { libc::tcgetsid(fd) != me || libc::tcgetpgrp(fd) != me }
                || window(fd)? != INITIAL
            {
                return Err(failure(
                    "private terminal, foreground group or startup window mismatch",
                ));
            }
        }
        drop(tty);
        if role == "pre-ready" {
            writeln!(report, "PARKED")?;
            report.flush()?;
            thread::sleep(Duration::from_secs(3));
            return Err(failure("fault child not terminated by its parent watchdog"));
        }
        witness(control, report)
    }

    #[test]
    fn direct_native_readiness() {
        require_reapable_child().expect("native witness failed SIGCHLD ownership preflight");
        assert!(run_direct("pre-ready", Duration::from_millis(800))
            .expect("bounded/direct synthetic child watchdog failed")
            .is_none());
        let (mut paired_failed, mut control_failed) = (false, false);
        for case in ["resize-first", "tty-first", "resize-only", "tty-only"] {
            let line = run_direct(case, Duration::from_secs(4))
                .expect("isolated native witness setup or cleanup failed")
                .expect("no native result");
            println!("{line}");
            let failed = line.split_ascii_whitespace().nth(2) != Some("1");
            if case.ends_with("-only") {
                control_failed |= failed;
            } else {
                paired_failed |= failed;
            }
        }
        assert!(
            !control_failed,
            "single-source native witness control failed; paired outcome inconclusive"
        );
        assert!(
            !paired_failed,
            "verified-ready event loss on the locked backend"
        );
    }
}
