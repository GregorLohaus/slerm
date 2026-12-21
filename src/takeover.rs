//! Moving every tab of one Slerm window into another. Windows are separate
//! processes, so each listens on a socket that only its user can reach, and hands
//! over the PTYs themselves. Programs keep running and notice nothing.
//!
//! The window giving its tabs away pauses them, sends copies, and lets go only
//! when the other has rebuilt them all. If anything fails before that, it resumes.
use crate::{
    layout::{PaneId, Tab},
    pane::{Details, Session},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

/// Change this with anything that is sent, including `Tab`.
const PROTOCOL: u32 = 1;
/// For a window to answer.
const TIMEOUT: Duration = Duration::from_secs(5);
/// For each step once it has. Copying a million lines of scrollback takes seconds.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE: u64 = 1 << 30;

#[derive(Deserialize, Serialize)]
struct Request {
    protocol: u32,
    /// Ask for the tabs, rather than only what they are called.
    take: bool,
}

/// What is sent ahead of the panes.
#[derive(Deserialize, Serialize)]
pub struct Window {
    pub tabs: Vec<Tab>,
    pub current: usize,
    /// The widget pane, and whether it is shown.
    pub widget: Option<(PaneId, bool)>,
    /// Floating panes the user placed: position, then size.
    pub placed: Vec<(PaneId, [f32; 4])>,
    /// The panes that follow, in order.
    pub panes: Vec<PaneId>,
}

/// Another window.
#[derive(Debug)]
pub struct Peer {
    path: PathBuf,
    /// The titles of its tabs.
    pub tabs: Vec<String>,
}

/// Answers other windows on behalf of this one.
pub struct Server {
    path: PathBuf,
    tabs: Arc<Mutex<Vec<String>>>,
    requests: Receiver<UnixStream>,
}

impl Server {
    pub fn start(dir: &Path, ctx: &egui::Context) -> Result<Self> {
        secure(dir)?;
        let path = dir.join(format!("{}.sock", std::process::id()));
        // Left by a crashed process that had the same PID.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("Cannot listen on {}", path.display()))?;
        let tabs = Arc::new(Mutex::new(vec![]));
        let (sender, requests) = mpsc::channel();
        let (titles, ctx) = (tabs.clone(), ctx.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let answer = || -> Result<bool> {
                    limit(&stream, TIMEOUT)?;
                    let request: Request = receive(&mut stream)?;
                    if request.protocol != PROTOCOL {
                        let refusal = "That window runs a different version of Slerm";
                        send(&mut stream, &Err::<(), _>(refusal))?;
                        return Ok(false);
                    }
                    if !request.take {
                        let titles: Vec<String> = titles.lock().unwrap().clone();
                        send(&mut stream, &Ok::<_, String>(titles))?;
                    }
                    Ok(request.take)
                }();
                if matches!(answer, Ok(true)) {
                    if sender.send(stream).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            }
        });
        Ok(Self {
            path,
            tabs,
            requests,
        })
    }

    /// This window as others see it, which `others` leaves out.
    #[cfg(test)]
    pub fn peer(&self) -> Peer {
        Peer {
            path: self.path.clone(),
            tabs: vec![],
        }
    }

    /// Update what other windows see.
    pub fn describe(&self, tabs: Vec<String>) {
        *self.tabs.lock().unwrap() = tabs;
    }

    /// A window waiting to be handed the tabs.
    pub fn poll(&self) -> Option<UnixStream> {
        self.requests.try_recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Where windows find each other. Not `$TMPDIR` or `$XDG_RUNTIME_DIR`, which can
/// differ between a window opened from the Dock and one from a shell.
pub fn dir() -> PathBuf {
    // SAFETY: geteuid has no preconditions and cannot fail.
    PathBuf::from(format!("/tmp/slerm-{}", unsafe { libc::geteuid() }))
}

/// Anyone who can connect can take the terminals, so only the user may.
fn secure(dir: &Path) -> Result<()> {
    if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e).with_context(|| format!("Cannot create {}", dir.display()));
    }
    let found = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let user = unsafe { libc::geteuid() };
    ensure!(
        found.is_dir() && found.uid() == user && found.mode() & 0o077 == 0,
        "{} must be a directory only you can access",
        dir.display()
    );
    Ok(())
}

/// The user's other windows, except any too old or too new to take from.
pub fn others(dir: &Path) -> Result<Vec<Peer>> {
    secure(dir)?;
    let mut peers = vec![];
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let Some(pid) = path
            .file_stem()
            .and_then(|name| name.to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != std::process::id())
        else {
            continue;
        };
        match connect::<Vec<String>>(&path, false) {
            Ok((_, tabs)) if !tabs.is_empty() => peers.push((pid, Peer { path, tabs })),
            Ok(_) => {}
            // SAFETY: signal 0 only checks whether the process exists.
            Err(_) if unsafe { libc::kill(pid as i32, 0) } != 0 => {
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
    peers.sort_by_key(|(pid, _)| *pid);
    Ok(peers.into_iter().map(|(_, peer)| peer).collect())
}

fn connect<T: DeserializeOwned>(path: &Path, take: bool) -> Result<(UnixStream, T)> {
    let mut stream = UnixStream::connect(path).context("That window has closed")?;
    limit(&stream, TIMEOUT)?;
    let protocol = PROTOCOL;
    send(&mut stream, &Request { protocol, take })?;
    let answer: Result<T, String> =
        receive(&mut stream).context("That window did not answer; try bringing it to the front")?;
    match answer {
        Ok(answer) => Ok((stream, answer)),
        Err(refusal) => bail!(refusal),
    }
}

fn limit(stream: &UnixStream, timeout: Duration) -> Result<()> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(())
}

/// Ask a window for its tabs. Then `receive_session` for each pane, and `accept`.
pub fn request(peer: &Peer) -> Result<(UnixStream, Window)> {
    let (stream, window) = connect(&peer.path, true)?;
    limit(&stream, STEP_TIMEOUT)?;
    Ok((stream, window))
}

/// Start giving the tabs to a window. Then `send_session` for each pane, and
/// `finish`.
pub fn offer(stream: &mut UnixStream, window: &Window) -> Result<()> {
    limit(stream, STEP_TIMEOUT)?;
    send(stream, &Ok::<_, String>(window))
}

/// Tell the other window that everything arrived. On success the panes are ours.
pub fn accept(stream: &mut UnixStream) -> Result<()> {
    send(stream, &())?;
    receive(stream).context("The other window kept its tabs")
}

/// Wait for the other window to have everything. On success the panes are its.
pub fn finish(stream: &mut UnixStream) -> Result<()> {
    receive::<()>(stream).context("The other window did not take the tabs")?;
    send(stream, &())
}

pub fn send_session(stream: &mut UnixStream, session: &Session) -> Result<()> {
    send(stream, &session.details)?;
    send_fd(stream, &session.master)?;
    for bytes in [
        &session.details.recording.output,
        &session.output,
        &session.input,
    ] {
        send_bytes(stream, bytes)?;
    }
    if let Some(covered) = &session.covered {
        send_session(stream, covered)?;
    }
    Ok(())
}

pub fn receive_session(stream: &mut UnixStream) -> Result<Session> {
    let mut details: Details = receive(stream)?;
    let master = receive_fd(stream)?;
    details.recording.output = receive_bytes(stream)?;
    let output = receive_bytes(stream)?;
    let input = receive_bytes(stream)?;
    let covered = match details.scrollback_file {
        Some(_) => Some(Box::new(receive_session(stream)?)),
        None => None,
    };
    Ok(Session {
        details,
        master,
        output,
        input,
        covered,
    })
}

fn send(stream: &mut UnixStream, message: &impl Serialize) -> Result<()> {
    send_bytes(stream, &serde_json::to_vec(message)?)
}

fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    Ok(serde_json::from_slice(&receive_bytes(stream)?)?)
}

fn send_bytes(stream: &mut UnixStream, bytes: &[u8]) -> Result<()> {
    stream.write_all(&(bytes.len() as u64).to_le_bytes())?;
    stream.write_all(bytes)?;
    Ok(())
}

fn receive_bytes(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut length = [0; 8];
    stream.read_exact(&mut length)?;
    let length = u64::from_le_bytes(length);
    ensure!(length <= MAX_MESSAGE, "message too long");
    let mut bytes = vec![];
    stream.take(length).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == length, "connection closed");
    Ok(bytes)
}

const FD_SIZE: u32 = size_of::<libc::c_int>() as u32;
/// Room for a control message with one descriptor, aligned for its header.
type Control = [u64; 8];

/// Send a descriptor along with one byte to carry it.
fn send_fd(stream: &UnixStream, fd: &OwnedFd) -> Result<()> {
    let mut byte = [0_u8];
    let mut control: Control = [0; 8];
    // SAFETY: the message points at buffers that outlive the call, and `control`
    // has room for the header and descriptor written to it.
    let sent = unsafe {
        let mut data = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(FD_SIZE) as _;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(FD_SIZE) as _;
        libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .write_unaligned(fd.as_raw_fd());
        retry(|| libc::sendmsg(stream.as_raw_fd(), &raw const message, 0))
    };
    ensure!(
        sent == 1,
        "Cannot send terminal: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn receive_fd(stream: &UnixStream) -> Result<OwnedFd> {
    let mut byte = [0_u8];
    let mut control: Control = [0; 8];
    // SAFETY: the message points at buffers that outlive the call. A descriptor is
    // read only from a control message that carries one, and is then ours.
    unsafe {
        let mut data = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(FD_SIZE) as _;
        let received = retry(|| libc::recvmsg(stream.as_raw_fd(), &raw mut message, 0));
        ensure!(
            received == 1,
            "Cannot receive terminal: {}",
            std::io::Error::last_os_error()
        );
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        ensure!(
            !header.is_null()
                && (*header).cmsg_level == libc::SOL_SOCKET
                && (*header).cmsg_type == libc::SCM_RIGHTS
                && (*header).cmsg_len as usize == libc::CMSG_LEN(FD_SIZE) as usize,
            "expected a terminal"
        );
        let fd = libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .read_unaligned();
        let fd = OwnedFd::from_raw_fd(fd);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        Ok(fd)
    }
}

fn retry(mut call: impl FnMut() -> isize) -> isize {
    loop {
        let result = call();
        if result != -1 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_meet_only_in_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("slerm-meet-{}", std::process::id()));
        let ctx = egui::Context::default();
        let server = Server::start(&dir, &ctx).unwrap();
        server.describe(vec!["1: zsh".into()]);
        let (_, tabs) = connect::<Vec<String>>(&server.path, false).unwrap();
        assert_eq!(tabs, ["1: zsh"]);
        assert!(
            others(&dir).unwrap().is_empty(),
            "a window is not its own peer"
        );

        // Sockets of windows that crashed are cleaned up. No PID is this large.
        let stale = dir.join("999999999.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert!(others(&dir).unwrap().is_empty());
        assert!(!stale.exists());

        // Another version is refused instead of misread.
        let mut stream = UnixStream::connect(&server.path).unwrap();
        let (protocol, take) = (PROTOCOL + 1, true);
        send(&mut stream, &Request { protocol, take }).unwrap();
        let answer: Result<Window, String> = receive(&mut stream).unwrap();
        assert!(answer.is_err_and(|e| e.contains("different version")));
        assert!(server.poll().is_none());

        let path = server.path.clone();
        drop(server);
        assert!(!path.exists());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(others(&dir).is_err());
        assert!(Server::start(&dir, &ctx).is_err());
        std::fs::remove_dir(&dir).unwrap();
    }
}
