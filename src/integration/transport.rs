use super::{
    Action, Capability, Error, FRAME_LIMIT, Frame, Id, MAJOR, MINOR, Outcome, Status, distinct,
};
use crate::fs_ops::Control;
use rustix::{
    net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt},
    process::geteuid,
    time::{ClockId, clock_gettime},
};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

fn now() -> u64 {
    let ts = clock_gettime(ClockId::Monotonic);
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}
fn check(deadline: u64, cancel: &Control) -> Result<(), Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if now() >= deadline {
        return Err(Error::Timeout);
    }
    Ok(())
}
fn step(
    deadline: u64,
    cancel: &Control,
    mut attempt: impl FnMut() -> io::Result<usize>,
) -> Result<usize, Error> {
    loop {
        check(deadline, cancel)?;
        match attempt() {
            Ok(0) => return Err(Error::Disconnected),
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(4))
            }
            Err(e) => return Err(e.into()),
        }
    }
}
fn packet(frame: &Frame) -> Result<Vec<u8>, Error> {
    let body = serde_json::to_vec(frame).map_err(|_| Error::Protocol)?;
    if body.len() > FRAME_LIMIT {
        return Err(Error::Protocol);
    }
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend(body);
    Ok(out)
}
fn write(
    stream: &mut UnixStream,
    frame: &Frame,
    deadline: u64,
    cancel: &Control,
) -> Result<(), Error> {
    let packet = packet(frame)?;
    let mut sent = 0;
    while sent < packet.len() {
        sent += step(deadline, cancel, || stream.write(&packet[sent..]))?
    }
    Ok(())
}
fn read(stream: &mut UnixStream, deadline: u64, cancel: &Control) -> Result<Frame, Error> {
    let mut fill = |dst: &mut [u8]| -> Result<(), Error> {
        let mut pos = 0;
        while pos < dst.len() {
            pos += step(deadline, cancel, || stream.read(&mut dst[pos..]))?
        }
        Ok(())
    };
    let mut be = [0u8; 4];
    fill(&mut be)?;
    let size = u32::from_be_bytes(be) as usize;
    if !(2..=FRAME_LIMIT).contains(&size) {
        return Err(Error::Protocol);
    }
    let mut data = vec![0u8; size];
    fill(&mut data)?;
    serde_json::from_slice(&data).map_err(|_| Error::Protocol)
}

fn private(path: &Path, socket: bool) -> Result<(), Error> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || if socket {
            !meta.file_type().is_socket()
        } else {
            !meta.is_dir()
        }
    {
        return Err(Error::Untrusted);
    }
    Ok(())
}

#[derive(Clone)]
pub struct Client {
    runtime: PathBuf,
    display: String,
    instance: Id,
}

impl Client {
    pub fn current() -> Result<Self, Error> {
        let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or(Error::Unavailable)?);
        let display = env::var("WAYLAND_DISPLAY").map_err(|_| Error::Unavailable)?;
        Self::for_display(runtime, display)
    }
    pub fn for_display(runtime: PathBuf, display: String) -> Result<Self, Error> {
        if !runtime.is_absolute()
            || !matches!(display.len(), 1..=64)
            || !display
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || matches!(display.as_str(), "." | "..")
        {
            return Err(Error::Untrusted);
        }
        Ok(Self {
            runtime,
            display,
            instance: Id::random()?,
        })
    }
    pub fn connect(&self, cancel: &Control) -> Result<Connection, Error> {
        let deadline = now() + 500;
        check(deadline, cancel)?;
        let dir = self.runtime.join("sky-mirror");
        let endpoint = dir.join(format!("{}.harbor-v1.sock", self.display));
        private(&self.runtime, false)?;
        private(&dir, false)?;
        private(&endpoint, true)?;
        let addr = SocketAddrUnix::new(endpoint).map_err(|_| Error::Untrusted)?;
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .map_err(io::Error::from)?;
        // A full listen queue must not block the UI or a worker.
        net::connect(&fd, &addr).map_err(io::Error::from)?;
        if sockopt::socket_peercred(&fd).map_err(io::Error::from)?.uid != geteuid() {
            return Err(Error::Untrusted);
        }
        let mut stream = UnixStream::from(fd);
        let nonce = Id::random()?;
        write(
            &mut stream,
            &Frame::Hello {
                nonce: nonce.clone(),
                major: MAJOR,
                minor: MINOR,
                client: self.instance.clone(),
            },
            deadline,
            cancel,
        )?;
        let Frame::Welcome {
            major,
            nonce: reply,
            session,
            capabilities,
            ..
        } = read(&mut stream, deadline, cancel)?
        else {
            return Err(Error::Protocol);
        };
        check(deadline, cancel)?;
        if nonce != reply {
            return Err(Error::Changed);
        }
        if major != MAJOR {
            return Err(Error::Incompatible);
        }
        if capabilities.len() > 64 || capabilities.iter().any(|c| c.len() > 64) {
            return Err(Error::Protocol);
        }
        Ok(Connection {
            stream,
            session,
            capabilities,
            client: self.instance.clone(),
            usable: true,
        })
    }
    pub fn perform(&self, action: Action, cancel: &Control) -> Result<Outcome, Error> {
        let mut c = self.connect(cancel)?;
        let t = c.ticket(action, Duration::from_millis(1400))?;
        c.execute(&t, cancel, || {})
    }
}

/// An immutable retry token. Cloning it never extends the deadline or changes
/// the request, owner, or target. Retry only after a fresh handshake.
#[derive(Clone)]
pub struct Ticket {
    client: Id,
    session: Id,
    request: Id,
    action: Action,
    deadline: u64,
}
pub struct Connection {
    stream: UnixStream,
    client: Id,
    session: Id,
    capabilities: BTreeSet<String>,
    usable: bool,
}
impl Connection {
    pub fn supports(&self, cap: Capability) -> bool {
        let Ok(serde_json::Value::String(name)) = serde_json::to_value(cap) else {
            return false;
        };
        self.capabilities.contains(&name)
    }
    pub fn session(&self) -> &Id {
        &self.session
    }
    pub fn ticket(&self, action: Action, timeout: Duration) -> Result<Ticket, Error> {
        action.validate()?;
        if !self.supports(action.capability()) {
            return Err(Error::Unsupported);
        }
        Ok(Ticket {
            client: self.client.clone(),
            session: self.session.clone(),
            request: Id::random()?,
            action,
            deadline: now() + timeout.as_millis().min(5000) as u64,
        })
    }
    pub fn execute(
        &mut self,
        t: &Ticket,
        cancel: &Control,
        accepted: impl FnOnce(),
    ) -> Result<Outcome, Error> {
        if !self.usable {
            return Err(Error::Disconnected);
        }
        if t.session != self.session || t.client != self.client {
            return Err(Error::Changed);
        }
        if !self.supports(t.action.capability()) {
            return Err(Error::Unsupported);
        }
        check(t.deadline, cancel)?;
        self.usable = false;
        let msg = Frame::Request {
            session: t.session.clone(),
            request: t.request.clone(),
            deadline_ms: t.deadline,
            action: t.action.clone(),
        };
        write(&mut self.stream, &msg, t.deadline, cancel)?;
        let result = self.replies(t, cancel, accepted);
        if matches!(result, Err(Error::Cancelled | Error::Timeout)) {
            let cancel = Frame::Cancel {
                session: t.session.clone(),
                request: t.request.clone(),
            };
            if let Ok(bytes) = packet(&cancel) {
                let _ = self.stream.write(&bytes);
            }
        }
        self.usable = result.is_ok();
        result
    }
    fn replies(
        &mut self,
        t: &Ticket,
        cancel: &Control,
        accepted: impl FnOnce(),
    ) -> Result<Outcome, Error> {
        let mut notify = Some(accepted);
        loop {
            let Frame::Reply {
                session,
                request,
                status,
                cards,
            } = read(&mut self.stream, t.deadline, cancel)?
            else {
                return Err(Error::Protocol);
            };
            check(t.deadline, cancel)?;
            if session != t.session || request != t.request {
                return Err(Error::Changed);
            }
            if status == Status::Accepted {
                if !cards.is_empty() {
                    return Err(Error::Protocol);
                }
                notify.take().ok_or(Error::Protocol)?();
                continue;
            }
            let outcome = Outcome { status, cards };
            if (status == Status::Partial && outcome.cards.is_empty())
                || (!outcome.cards.is_empty()
                    && (!matches!(t.action, Action::Restore { .. } | Action::Pending { .. })
                        || !outcome.success()
                        || !distinct(outcome.cards.iter().map(|c| c.card))))
            {
                return Err(Error::Protocol);
            }
            return Ok(outcome);
        }
    }
}
