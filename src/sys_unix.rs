//! POSIX pty, via our own externs against the platform C library, with no
//! `libc` crate. The master comes from `posix_openpt`; the child is spawned
//! with `std::process::Command` whose stdio is the slave, made the
//! controlling terminal in `pre_exec` (`setsid` + `TIOCSCTTY`). Timeouts
//! use `poll` on the master, resize is `ioctl(TIOCSWINSZ)`.

use std::ffi::{c_char, c_int, c_void};
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::time::Duration;

#[cfg(target_os = "linux")]
mod plat {
    pub const O_NOCTTY: i32 = 0o400;
    pub const O_CLOEXEC: i32 = 0o2_000_000;
    pub const TIOCSCTTY: u64 = 0x540E;
    pub const TIOCSWINSZ: u64 = 0x5414;
    pub const F_DUPFD_CLOEXEC: i32 = 1030;
    pub type Nfds = u64;
}

#[cfg(target_os = "macos")]
mod plat {
    pub const O_NOCTTY: i32 = 0x20000;
    pub const O_CLOEXEC: i32 = 0x100_0000;
    pub const TIOCSCTTY: u64 = 0x2000_7461;
    pub const TIOCSWINSZ: u64 = 0x8008_7467;
    pub const F_DUPFD_CLOEXEC: i32 = 67;
    pub type Nfds = u32;
}

use plat::*;

const O_RDWR: i32 = 2;
const POLLIN: i16 = 0x0001;
const POLLHUP: i16 = 0x0010;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    // `open` is variadic in C (the mode follows when O_CREAT is set). Rust 1.100 rejects a
    // fixed-arity declaration of it outright (invalid_runtime_symbol_definitions).
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: i32) -> i32;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout_ms: i32) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    // Variadic, exactly as C declares it. As a plain `(i32, i32, i32)` the
    // flag is passed in a register while the callee (on Apple ARM64, where
    // variadic arguments travel on the stack) reads it from somewhere else
    // entirely, and `fcntl` reports success on a call that set nothing. That is
    // how every pane child came to inherit its master. `ioctl` above is
    // declared variadic for the same reason.
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn setsid() -> i32;
    #[cfg(target_os = "linux")]
    fn ptsname_r(fd: i32, buf: *mut u8, len: usize) -> i32;
    #[cfg(target_os = "macos")]
    fn ptsname(fd: i32) -> *const u8;
}

/// Set the terminal size on a pty master (`ioctl(TIOCSWINSZ)`).
fn set_size(master: i32, rows: u16, cols: u16) -> io::Result<()> {
    let ws = WinSize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { ioctl(master, TIOCSWINSZ, &ws as *const WinSize) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn slave_path(master: i32) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = [0u8; 128];
        if unsafe { ptsname_r(master, buf.as_mut_ptr(), buf.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
        let mut out = buf[..len].to_vec();
        out.push(0);
        Ok(out)
    }
    #[cfg(target_os = "macos")]
    {
        let p = unsafe { ptsname(master) };
        if p.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut out = Vec::new();
        let mut i = 0;
        unsafe {
            while *p.add(i) != 0 {
                out.push(*p.add(i));
                i += 1;
            }
        }
        out.push(0);
        Ok(out)
    }
}

pub struct Sys {
    master: i32,
    child: std::process::Child,
    /// Cleared when this `Sys` drops, so a [`Reader`] over a duplicate of the
    /// master stops even if something else still holds the slave open.
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// How often a blocked [`Reader`] checks whether its `Sys` is gone.
const READER_CHECK_MS: i32 = 100;

/// A blocking reader over a duplicate of the master.
pub struct Reader {
    fd: i32,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Reader {
    /// Block until output arrives. `Ok(0)` is end of stream: the slave side is
    /// gone (`EIO`), or the `Sys` this reader came from was dropped.
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(0);
            }
            let mut fds = PollFd {
                fd: self.fd,
                events: POLLIN,
                revents: 0,
            };
            let n = unsafe { poll(&mut fds, 1, READER_CHECK_MS) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 || fds.revents & (POLLIN | POLLHUP) == 0 {
                continue;
            }
            let got = unsafe { read(self.fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if got < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // EIO from a pty master means the slave side is gone: EOF.
                return if e.raw_os_error() == Some(5) {
                    Ok(0)
                } else {
                    Err(e)
                };
            }
            return Ok(got as usize);
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe {
            close(self.fd);
        }
    }
}

impl Sys {
    pub fn spawn_full(
        cmd: &str,
        args: &[&str],
        rows: u16,
        cols: u16,
        env: &[(String, String)],
        cwd: Option<&str>,
        // Only Windows can create a child suspended; see `Pty::spawn_suspended`.
        _suspended: bool,
    ) -> io::Result<Sys> {
        // Fail fast on a nonexistent cwd. `Command::current_dir` defers the
        // chdir to the child, where a failure would surface only as a generic
        // spawn error (and after we have allocated the pty); checking here
        // gives the caller a clear error and honors the no-silent-fallback
        // contract.
        if let Some(dir) = cwd {
            let meta = std::fs::metadata(dir)?;
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("cwd is not a directory: {dir}"),
                ));
            }
        }
        let master = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        let cleanup = |e: io::Error| {
            unsafe { close(master) };
            Err(e)
        };
        if unsafe { grantpt(master) } != 0 || unsafe { unlockpt(master) } != 0 {
            return cleanup(io::Error::last_os_error());
        }
        // The master must not leak into the child.
        if unsafe { fcntl(master, F_SETFD, FD_CLOEXEC) } != 0 {
            return cleanup(io::Error::last_os_error());
        }
        // Sized before the child exists. Sized after the spawn, a child that
        // asked at once (as a terminal UI does to lay out its first frame)
        // could read 0x0, and whether it did was a race with this thread.
        if let Err(e) = set_size(master, rows, cols) {
            return cleanup(e);
        }
        let path = match slave_path(master) {
            Ok(p) => p,
            Err(e) => return cleanup(e),
        };
        // `O_CLOEXEC` at open rather than a second fcntl: there is no window
        // in which this descriptor is inheritable, and `std` clears the flag on
        // 0/1/2 when it dup2s them into the child, so the child keeps its stdio
        // and loses only this spare.
        let slave = unsafe {
            open(
                path.as_ptr().cast::<c_char>(),
                O_RDWR | O_NOCTTY | O_CLOEXEC,
            )
        };
        if slave < 0 {
            return cleanup(io::Error::last_os_error());
        }
        let sys = Sys {
            master,
            alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            // placeholder replaced below; construct after fds are ready
            child: {
                let stdin = unsafe { std::fs::File::from_raw_fd(slave) };
                let stdout = match stdin.try_clone() {
                    Ok(f) => f,
                    Err(e) => {
                        unsafe { close(master) };
                        return Err(e);
                    }
                };
                let stderr = match stdin.try_clone() {
                    Ok(f) => f,
                    Err(e) => {
                        unsafe { close(master) };
                        return Err(e);
                    }
                };
                let mut command = std::process::Command::new(cmd);
                command
                    .args(args)
                    .stdin(stdin)
                    .stdout(stdout)
                    .stderr(stderr);
                // Command inherits the parent environment by default; `envs`
                // layers the overrides on top (merge, not replace) so the
                // child keeps PATH and friends while gaining the injected keys.
                command.envs(env.iter().map(|(k, v)| (k, v)));
                // Per-child working directory. `Some` sets it; `None` leaves
                // the child to inherit the parent's cwd (Command's default).
                // std performs the chdir in the child before our pre_exec
                // hook and before exec, so both env merge and cwd take effect.
                if let Some(dir) = cwd {
                    command.current_dir(dir);
                }
                unsafe {
                    command.pre_exec(|| {
                        if setsid() < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        // fd 0 is the slave: make it the controlling tty.
                        if ioctl(0, TIOCSCTTY, 0u64) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                match command.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        unsafe { close(master) };
                        return Err(e);
                    }
                }
            },
        };
        Ok(sys)
    }

    pub fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
        let mut fds = PollFd {
            fd: self.master,
            events: POLLIN,
            revents: 0,
        };
        let n = unsafe { poll(&mut fds, 1, millis) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(e);
        }
        if n == 0 {
            return Ok(None);
        }
        if fds.revents & (POLLIN | POLLHUP) == 0 {
            return Ok(None);
        }
        let got = unsafe { read(self.master, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
        if got < 0 {
            let e = io::Error::last_os_error();
            // EIO from a pty master means the slave side is gone: EOF.
            return if e.raw_os_error() == Some(5) {
                Ok(Some(0))
            } else {
                Err(e)
            };
        }
        Ok(Some(got as usize))
    }

    /// A blocking reader over the output, for a thread of its own.
    pub fn reader(&self) -> io::Result<Reader> {
        let fd = unsafe { fcntl(self.master, F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Reader {
            fd,
            alive: self.alive.clone(),
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = unsafe { write(self.master, bytes.as_ptr().cast::<c_void>(), bytes.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        set_size(self.master, rows, cols)
    }

    pub fn wait(&mut self) -> io::Result<i32> {
        let status = self.child.wait()?;
        Ok(exit_code(status))
    }

    pub fn try_wait(&mut self) -> io::Result<Option<i32>> {
        Ok(self.child.try_wait()?.map(exit_code))
    }

    /// The child's process id.
    ///
    /// [`Sys::spawn`] runs `setsid()` in `pre_exec`, so every child is a session
    /// leader and its **process-group id equals this pid**. That is what lets a
    /// caller tear down the child's whole tree with `killpg` instead of only the
    /// process itself: an agent CLI's own subprocesses (MCP servers, language
    /// servers, node helpers) are in that group and are otherwise left behind,
    /// reparented to `init`, when the direct child is killed.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn kill(&mut self) -> io::Result<()> {
        match self.child.kill() {
            Ok(()) => Ok(()),
            // Already exited is fine.
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(-1)
}

impl Drop for Sys {
    fn drop(&mut self) {
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
        unsafe {
            close(self.master);
        }
    }
}
