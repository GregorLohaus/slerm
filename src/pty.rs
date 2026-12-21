use crate::config::Config;
use anyhow::{Context, Result, ensure};
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

/// How long a paused pane's output must be quiet to count as complete, and how
/// long to wait for that. Programs write whole sequences at once, but a PTY hands
/// them out in pieces.
const SETTLE: Duration = Duration::from_millis(10);
const SETTLE_LIMIT: Duration = Duration::from_millis(100);

pub struct Pty {
    pub output: Receiver<Vec<u8>>,
    pub input: SyncSender<Vec<u8>>,
    pub errors: Receiver<String>,
    pub exited: Receiver<()>,
    // Not portable-pty's: its writer types a newline and Ctrl+D when dropped,
    // which would end a shell that has moved to another window.
    master: Arc<OwnedFd>,
    pid: Option<i32>,
    /// Whether dropping this ends the process. Not so before a process from
    /// another window is taken for good, or after one is given away.
    owned: bool,
    io: Option<Io>,
    /// The input queue and unwritten bytes while paused.
    parked: Option<Parked>,
    error_tx: Sender<String>,
    ctx: egui::Context,
    end: Sender<End>,
    reaper: Option<thread::JoinHandle<()>>,
}

type Parked = (Receiver<Vec<u8>>, Vec<u8>);

/// The threads moving bytes. Closing `wake` stops them without losing any.
struct Io {
    wake: Option<OwnedFd>,
    reader: Option<thread::JoinHandle<()>>,
    /// Returns nothing once the PTY cannot be written to.
    writer: Option<thread::JoinHandle<Option<Parked>>>,
}

enum End {
    Kill,
    Release,
}

enum Process {
    Child(Box<dyn Child + Send + Sync>),
    /// A shell that another window started, so not a child to wait for.
    Adopted(Option<i32>),
}

impl Process {
    fn exited(&mut self) -> bool {
        match self {
            Self::Child(child) => matches!(child.try_wait(), Ok(Some(_))),
            // Shells lead their own session, unlike nearly any process that
            // could have been given the same PID since.
            // SAFETY: getsid only reads process state.
            Self::Adopted(pid) => pid.is_none_or(|pid| unsafe { libc::getsid(pid) } != pid),
        }
    }

    fn kill(&mut self) {
        match self {
            Self::Child(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Adopted(Some(pid)) => {
                let pid = *pid;
                // As for children: ask first, then insist.
                for signal in [libc::SIGHUP, libc::SIGKILL] {
                    for attempt in 0..5 {
                        if self.exited() {
                            return;
                        }
                        if attempt == 0 {
                            // SAFETY: `exited` just saw the process alive.
                            unsafe { libc::kill(pid, signal) };
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            Self::Adopted(None) => {}
        }
    }
}

impl Pty {
    pub fn spawn(config: &Config, ctx: &egui::Context, cwd: Option<&Path>) -> Result<Self> {
        let pair = native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
        })?;
        let mut cmd = CommandBuilder::new(&config.shell[0]);
        cmd.args(&config.shell[1..]);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "slerm");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        for (name, value) in &config.env {
            cmd.env(name, value);
        }
        #[cfg(unix)]
        configure_utf8_locale(&mut cmd);
        if let Some(dir) = cwd.or(config.working_directory.as_deref()) {
            cmd.cwd(dir);
        }
        let master = pair.master.as_raw_fd().context("PTY has no descriptor")?;
        // SAFETY: `pair.master` keeps the descriptor open while it is duplicated.
        let master = unsafe { BorrowedFd::borrow_raw(master) }.try_clone_to_owned()?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .context("Cannot spawn shell")?;
        drop(pair.slave);
        let pid = child.process_id().and_then(|pid| pid.try_into().ok());
        let mut pty = Self::paused(master, pid, Process::Child(child), vec![], ctx);
        pty.owned = true;
        pty.resume()?;
        Ok(pty)
    }

    /// Take over a PTY from another window, with the PID of its shell unless that
    /// has exited. It stays paused, and the other window's, until `resume`.
    pub fn adopt(master: OwnedFd, pid: Option<i32>, input: Vec<u8>, ctx: &egui::Context) -> Self {
        Self::paused(master, pid, Process::Adopted(pid), input, ctx)
    }

    fn paused(
        master: OwnedFd,
        pid: Option<i32>,
        mut process: Process,
        unwritten: Vec<u8>,
        ctx: &egui::Context,
    ) -> Self {
        let (input, input_rx) = mpsc::sync_channel(64);
        let (error_tx, errors) = mpsc::channel();
        let (exit_tx, exited) = mpsc::channel();
        let (end, end_rx) = mpsc::channel();
        let exit_ctx = ctx.clone();
        let reaper = thread::spawn(move || {
            let mut released = false;
            while !process.exited() {
                let tick = Duration::from_millis(25);
                if released {
                    // Until this window closes, its children are still its to reap.
                    thread::sleep(tick);
                    continue;
                }
                match end_rx.recv_timeout(tick) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(End::Release) if matches!(process, Process::Adopted(_)) => return,
                    Ok(End::Release) => released = true,
                    // The worker owns the unreaped child, so shutdown cannot signal a reused PID.
                    Ok(End::Kill) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        process.kill();
                        break;
                    }
                }
            }
            let _ = exit_tx.send(());
            exit_ctx.request_repaint();
        });
        Self {
            output: mpsc::channel().1,
            input,
            errors,
            exited,
            master: Arc::new(master),
            pid,
            owned: false,
            io: None,
            parked: Some((input_rx, unwritten)),
            error_tx,
            ctx: ctx.clone(),
            end,
            reaper: Some(reaper),
        }
    }

    /// Start moving bytes, or continue after a pause, as the process's owner.
    pub fn resume(&mut self) -> Result<()> {
        if self.io.is_none() {
            nonblocking(&self.master)?;
            let (stopped, wake) = pipe()?;
            let stopped = Arc::new(stopped);
            let (output_tx, output) = mpsc::sync_channel(64);
            let reader = {
                let (master, stopped) = (self.master.clone(), stopped.clone());
                let (errors, ctx) = (self.error_tx.clone(), self.ctx.clone());
                thread::spawn(move || read(&master, &stopped, &output_tx, &errors, &ctx))
            };
            let writer = self.parked.take().map(|parked| {
                let master = self.master.clone();
                let (errors, ctx) = (self.error_tx.clone(), self.ctx.clone());
                thread::spawn(move || write(&master, &stopped, parked, &errors, &ctx))
            });
            self.output = output;
            self.io = Some(Io {
                wake: Some(wake),
                reader: Some(reader),
                writer,
            });
        }
        self.owned = true;
        Ok(())
    }

    /// Ask the threads to stop. `rest_of_output` and `rest_of_input` then wait for
    /// them; asking every pane first lets them all settle at once.
    pub fn stop(&mut self) {
        if let Some(io) = &mut self.io {
            io.wake = None;
        }
    }

    /// Stop reading, and return what was read. The rest stays in the PTY.
    pub fn rest_of_output(&mut self) -> Vec<u8> {
        self.stop();
        let mut rest = vec![];
        if let Some(reader) = self.io.as_mut().and_then(|io| io.reader.take()) {
            while let Ok(data) = self.output.recv() {
                rest.extend(data);
            }
            let _ = reader.join();
        }
        rest
    }

    /// Stop writing, and return what the process has not been given yet. It is
    /// kept too, for `resume`. Call this after `rest_of_output`.
    pub fn rest_of_input(&mut self) -> Vec<u8> {
        if let Some(mut io) = self.io.take() {
            io.wake = None;
            // Wakes a writer waiting for input. One with a full queue is not.
            let _ = self.input.try_send(vec![]);
            self.parked = io
                .writer
                .take()
                .and_then(|writer| writer.join().ok().flatten());
        }
        let Some((queue, unwritten)) = &mut self.parked else {
            return vec![];
        };
        unwritten.extend(queue.try_iter().flatten());
        unwritten.clone()
    }

    /// Leave the process to the window that took it.
    pub fn release(&mut self) {
        self.owned = false;
    }

    pub fn pid(&self) -> Option<i32> {
        self.pid
    }

    pub fn master(&self) -> Result<OwnedFd> {
        Ok(self.master.try_clone()?)
    }

    /// The working directory of the foreground process group. Shells that emit
    /// OSC 7 are reported by the terminal instead; this covers the rest.
    pub fn cwd(&self) -> Option<PathBuf> {
        process_cwd(self.foreground()?)
    }

    /// The process name of the foreground process group's leader.
    pub fn program(&self) -> Option<String> {
        process_name(self.foreground()?)
    }

    fn foreground(&self) -> Option<i32> {
        // SAFETY: the descriptor is open for as long as `self`.
        let pid = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        (pid > 0).then_some(pid)
    }

    pub fn resize(&self, cols: u16, rows: u16, cw: u32, ch: u32) -> Result<()> {
        let size = libc::winsize {
            ws_col: cols,
            ws_row: rows,
            ws_xpixel: (cols as u32 * cw).min(u16::MAX as u32) as u16,
            ws_ypixel: (rows as u32 * ch).min(u16::MAX as u32) as u16,
        };
        // SAFETY: TIOCSWINSZ reads a winsize, which outlives the call.
        let result = unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &raw const size,
            )
        };
        ensure!(
            result == 0,
            "Cannot resize PTY: {}",
            std::io::Error::last_os_error()
        );
        Ok(())
    }
}

fn read(
    master: &OwnedFd,
    stopped: &OwnedFd,
    output: &SyncSender<Vec<u8>>,
    errors: &Sender<String>,
    ctx: &egui::Context,
) {
    let mut buf = [0; 16384];
    let mut deadline: Option<Instant> = None;
    loop {
        match deadline {
            None => {
                if !wait(master, libc::POLLIN, stopped) {
                    deadline = Some(Instant::now() + SETTLE_LIMIT);
                }
            }
            Some(deadline) => {
                if Instant::now() >= deadline || !ready(master, SETTLE) {
                    break;
                }
            }
        }
        match std::fs::File::read(&mut file(master), &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if output.send(buf[..n].to_vec()).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
            Err(e) if again(&e) => {}
            // Linux PTYs report EIO when the slave closes.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
            Err(e) => {
                let _ = errors.send(format!("PTY read: {e}"));
                ctx.request_repaint();
                break;
            }
        }
    }
}

fn write(
    master: &OwnedFd,
    stopped: &OwnedFd,
    (queue, mut unwritten): Parked,
    errors: &Sender<String>,
    ctx: &egui::Context,
) -> Option<Parked> {
    loop {
        while !unwritten.is_empty() {
            if !wait(master, libc::POLLOUT, stopped) {
                return Some((queue, unwritten));
            }
            match std::fs::File::write(&mut file(master), &unwritten) {
                Ok(n) => drop(unwritten.drain(..n)),
                Err(e) if again(&e) => {}
                Err(e) => {
                    let _ = errors.send(format!("PTY write: {e}"));
                    ctx.request_repaint();
                    return None;
                }
            }
        }
        // Nothing sends empty input but `rest_of_input`.
        unwritten = queue.recv().ok()?;
        if unwritten.is_empty() {
            return Some((queue, unwritten));
        }
    }
}

/// Read and write a borrowed descriptor without closing it.
fn file(fd: &OwnedFd) -> std::mem::ManuallyDrop<std::fs::File> {
    // SAFETY: the descriptor outlives the returned file, which never closes it.
    std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) })
}

fn again(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{Interrupted, WouldBlock};
    matches!(error.kind(), Interrupted | WouldBlock)
}

/// Wait until `fd` is ready. Returns false, at once, when told to stop.
fn wait(fd: &OwnedFd, events: i16, stopped: &OwnedFd) -> bool {
    let mut fds = [(fd, events), (stopped, libc::POLLIN)].map(|(fd, events)| libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    });
    while fds.iter().all(|fd| fd.revents == 0) {
        // SAFETY: `fds` is an array of two entries with open descriptors.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
    }
    fds[1].revents == 0
}

fn ready(fd: &OwnedFd, timeout: Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one entry with an open descriptor.
    unsafe { libc::poll(&raw mut fd, 1, timeout.as_millis() as i32) > 0 }
}

fn nonblocking(fd: &OwnedFd) -> Result<()> {
    // SAFETY: fcntl changes only the flags of an open descriptor.
    let result = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK)
    };
    ensure!(
        result != -1,
        "Cannot configure PTY: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// A pipe's read and write ends, closed in child processes.
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let (reader, writer) = std::io::pipe()?;
    Ok((reader.into(), writer.into()))
}

/// GUI launches may have no locale at all. In particular, macOS pbcopy then
/// decodes Helix's UTF-8 bytes as a legacy encoding. Configure the child, not
/// the multithreaded parent, and honor an existing, valid UTF-8 locale.
#[cfg(unix)]
fn configure_utf8_locale(cmd: &mut CommandBuilder) {
    let effective = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|key| cmd.get_env(key).filter(|value| !value.is_empty()));
    if effective.is_some_and(locale_is_utf8) {
        return;
    }
    let candidates = if cfg!(target_os = "macos") {
        ["en_US.UTF-8", "C.UTF-8", "UTF-8"]
    } else {
        ["C.UTF-8", "en_US.UTF-8", "UTF-8"]
    };
    let Some(locale) = candidates
        .into_iter()
        .find(|name| locale_is_utf8(name.as_ref()))
    else {
        return;
    };
    if cmd.get_env("LANG").is_none_or(|value| value.is_empty()) {
        cmd.env("LANG", locale);
    }
    cmd.env("LC_CTYPE", locale);
    // LC_ALL overrides LC_CTYPE, including when it is C, POSIX or invalid.
    if cmd.get_env("LC_ALL").is_some_and(|value| !value.is_empty()) {
        cmd.env("LC_ALL", locale);
    }
}

#[cfg(unix)]
fn locale_is_utf8(name: &std::ffi::OsStr) -> bool {
    use std::{
        ffi::{CStr, CString},
        os::unix::ffi::OsStrExt,
    };

    // libc does not expose this POSIX function on macOS yet.
    unsafe extern "C" {
        fn nl_langinfo_l(item: libc::nl_item, locale: libc::locale_t) -> *mut libc::c_char;
    }

    let Ok(name) = CString::new(name.as_bytes()) else {
        return false;
    };
    // SAFETY: newlocale creates an independent locale object and does not
    // change process-global state. Its codeset string lives until freelocale.
    unsafe {
        let locale = libc::newlocale(libc::LC_CTYPE_MASK, name.as_ptr(), std::ptr::null_mut());
        if locale.is_null() {
            return false;
        }
        let codeset = nl_langinfo_l(libc::CODESET, locale);
        let utf8 =
            !codeset.is_null() && matches!(CStr::from_ptr(codeset).to_bytes(), b"UTF-8" | b"UTF8");
        libc::freelocale(locale);
        utf8
    }
}

#[cfg(all(test, unix))]
mod locale_tests {
    use super::*;

    #[test]
    fn gui_and_non_utf8_environments_get_a_working_utf8_locale() {
        for vars in [
            vec![],
            vec![("LANG", "")],
            vec![("LANG", "C")],
            vec![("LC_ALL", "POSIX"), ("LANG", "en_US.UTF-8")],
            vec![("LC_CTYPE", "C"), ("LANG", "en_US.UTF-8")],
            vec![("LC_ALL", "slerm_missing.UTF-8")],
        ] {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.env_clear();
            for (key, value) in vars {
                cmd.env(key, value);
            }
            cmd.env("LC_TIME", "C");
            configure_utf8_locale(&mut cmd);
            let effective = ["LC_ALL", "LC_CTYPE", "LANG"]
                .into_iter()
                .find_map(|key| cmd.get_env(key).filter(|value| !value.is_empty()))
                .unwrap();
            assert!(locale_is_utf8(effective), "{effective:?}");
            assert_eq!(cmd.get_env("LC_TIME"), Some(std::ffi::OsStr::new("C")));
            // Check the same native locale initialization that pbcopy uses,
            // without changing the user's system clipboard in a test.
            #[cfg(target_os = "macos")]
            {
                let output = std::process::Command::new("/usr/bin/locale")
                    .arg("charmap")
                    .env_clear()
                    .envs(cmd.iter_full_env_as_str())
                    .output()
                    .unwrap();
                assert!(output.status.success());
                assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "UTF-8");
            }
        }
        assert!(!locale_is_utf8("slerm_missing.UTF-8".as_ref()));
    }

    #[test]
    fn existing_utf8_locale_and_precedence_are_preserved() {
        let mut base = CommandBuilder::new("/bin/sh");
        base.env_clear();
        configure_utf8_locale(&mut base);
        let utf8 = base.get_env("LC_CTYPE").unwrap().to_owned();
        for key in ["LANG", "LC_CTYPE", "LC_ALL"] {
            let mut cmd = CommandBuilder::new("/bin/sh");
            cmd.env_clear();
            cmd.env("LANG", "C");
            cmd.env(key, &utf8);
            configure_utf8_locale(&mut cmd);
            assert_eq!(cmd.get_env(key), Some(utf8.as_os_str()));
            if key != "LC_CTYPE" {
                assert!(cmd.get_env("LC_CTYPE").is_none());
            }
            if key != "LC_ALL" {
                assert!(cmd.get_env("LC_ALL").is_none());
            }
            if key != "LANG" {
                assert_eq!(cmd.get_env("LANG"), Some(std::ffi::OsStr::new("C")));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// macOS has no /proc, so the current directory comes from `proc_pidinfo`.
#[cfg(target_os = "macos")]
fn process_cwd(pid: i32) -> Option<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};

    // <sys/proc_info.h>. `vinfo_stat` is spelled as its 136 bytes of padding
    // because only the path that follows it is of interest here.
    #[repr(C)]
    struct VnodeInfo {
        stat: [u64; 17],
        vtype: i32,
        pad: i32,
        fsid: [i32; 2],
    }
    #[repr(C)]
    struct VnodeInfoPath {
        info: VnodeInfo,
        path: [std::ffi::c_char; 1024],
    }
    #[repr(C)]
    struct VnodePathInfo {
        cdir: VnodeInfoPath,
        rdir: VnodeInfoPath,
    }
    const PROC_PIDVNODEPATHINFO: i32 = 9;

    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut std::ffi::c_void,
            buffersize: i32,
        ) -> i32;
    }

    let size = size_of::<VnodePathInfo>();
    // SAFETY: the call writes at most `size` bytes into `info`, and reports how
    // many it wrote. A short write leaves the path unset, so it is rejected.
    unsafe {
        let mut info = std::mem::zeroed::<VnodePathInfo>();
        let written = proc_pidinfo(
            pid,
            PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size as i32,
        );
        if written < size as i32 {
            return None;
        }
        let path = CStr::from_ptr(info.cdir.path.as_ptr());
        (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_cwd(_pid: i32) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn process_name(pid: i32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end_matches('\n').to_owned()).filter(|name| !name.is_empty())
}

#[cfg(target_os = "macos")]
fn process_name(pid: i32) -> Option<String> {
    unsafe extern "C" {
        fn proc_name(pid: i32, buffer: *mut std::ffi::c_void, buffersize: u32) -> i32;
    }
    // <sys/proc_info.h> caps names at 2 * MAXCOMLEN bytes.
    let mut buffer = [0u8; 64];
    // SAFETY: the call writes at most `buffer.len()` bytes and returns how many.
    let written = unsafe { proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let name = buffer.get(..usize::try_from(written).ok()?)?;
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_name(_pid: i32) -> Option<String> {
    None
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self
            .end
            .send(if self.owned { End::Kill } else { End::Release });
        if let Some(reaper) = self.reaper.take().filter(|_| self.owned) {
            let _ = reaper.join();
        }
    }
}
