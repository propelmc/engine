//! A TCP connection of the guest, joined with a socket of the host.

use super::frame::Key;
use super::{ANSWER, GAME};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;

/// A connection's buffer each way.
const BUFFER: usize = 256 << 10;
/// How often a guest that takes nothing more is asked whether it does again: the frame that said so may
/// have been dropped.
const PROBE: smoltcp::time::Duration = smoltcp::time::Duration::from_secs(1);

/// The guest's side of a new connection.
pub fn socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; BUFFER]);
    let mut s = tcp::Socket::new(buffer(), buffer());
    s.set_nagle_enabled(false);
    s.set_ack_delay(None);
    s
}

/// The host's side of a connection.
#[derive(Debug)]
pub enum Far {
    /// A client of a forwarded port, or a server on the internet.
    Tcp(TcpStream),
    /// The program of another VM: of the guest's proxy, or of its backend.
    Vm(UnixStream),
}

impl From<TcpStream> for Far {
    fn from(s: TcpStream) -> Far {
        Far::Tcp(s)
    }
}

impl AsRawFd for Far {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Far::Tcp(s) => s.as_raw_fd(),
            Far::Vm(s) => s.as_raw_fd(),
        }
    }
}

impl Far {
    /// The game port of the guest whose vsock is at `path`. That side answers for it at once or never.
    pub fn game(path: &Path) -> io::Result<Far> {
        let mut s = UnixStream::connect(path)?;
        s.write_all(GAME.as_bytes())?;
        let s = Far::Vm(s);
        s.prepare()?;
        Ok(s)
    }

    pub fn is_vm(&self) -> bool {
        matches!(self, Far::Vm(_))
    }

    /// Makes it one that nobody waits for and that takes as much as it can.
    pub fn prepare(&self) -> io::Result<()> {
        match self {
            Far::Tcp(s) => {
                let _ = s.set_nodelay(true);
                s.set_nonblocking(true)
            }
            Far::Vm(s) => {
                // macOS gives a Unix socket 8 KiB each way, which would hold up a chunk stream.
                let room = BUFFER as libc::c_int;
                let _ = set(s.as_raw_fd(), libc::SO_SNDBUF, &room);
                let _ = set(s.as_raw_fd(), libc::SO_RCVBUF, &room);
                s.set_nonblocking(true)
            }
        }
    }

    /// Whether it came through, once it can be written to.
    pub fn connected(&self) -> bool {
        match self {
            Far::Tcp(s) => matches!(s.take_error(), Ok(None)) && s.peer_addr().is_ok(),
            Far::Vm(_) => true,
        }
    }

    fn read(&self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Far::Tcp(s) => (&*s).read(b),
            Far::Vm(s) => (&*s).read(b),
        }
    }

    fn write(&self, b: &[u8]) -> io::Result<usize> {
        match self {
            Far::Tcp(s) => (&*s).write(b),
            Far::Vm(s) => (&*s).write(b),
        }
    }

    /// Says that nothing more comes from here.
    fn finish(&self) {
        let _ = match self {
            Far::Tcp(s) => s.shutdown(Shutdown::Write),
            Far::Vm(s) => s.shutdown(Shutdown::Write),
        };
    }

    /// Ends it, with a reset if there is such a thing.
    fn cut(self) {
        if let Far::Tcp(s) = self {
            cut(s);
        }
    }
}

/// Sets the option `name` of the socket `fd`.
pub fn set<T>(fd: RawFd, name: libc::c_int, value: &T) -> io::Result<()> {
    // SAFETY: a live value with its size; a file that isn't open, or no socket, is an error.
    let r = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            name,
            std::ptr::from_ref(value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    };
    match r {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Starts to connect to `to`, without waiting.
pub fn dial(to: SocketAddrV4) -> io::Result<TcpStream> {
    // SAFETY: a new socket, owned by the stream from the next line on; the address outlives the call.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let s = TcpStream::from_raw_fd(fd);
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        s.set_nonblocking(true)?;
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        #[cfg(target_os = "macos")]
        {
            a.sin_len = size_of::<libc::sockaddr_in>() as u8;
        }
        a.sin_family = libc::AF_INET as libc::sa_family_t;
        a.sin_port = to.port().to_be();
        a.sin_addr.s_addr = to.ip().to_bits().to_be();
        if libc::connect(fd, (&raw const a).cast(), size_of_val(&a) as libc::socklen_t) != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(e);
            }
        }
        let _ = s.set_nodelay(true);
        Ok(s)
    }
}

/// Ends `s` with a reset: its other side must not take what it got for all there was.
pub fn cut(s: TcpStream) {
    let l = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    let _ = set(s.as_raw_fd(), libc::SO_LINGER, &l);
}

/// The two sides of a connection. It ends when both said goodbye and everything arrived, or when either
/// is gone: then the other is reset.
#[derive(Debug)]
pub struct Flow {
    pub guest: SocketHandle,
    /// The host's side; `None` once it is gone, while the guest's hears of that.
    pub host: Option<Far>,
    /// Whether that is, or was, another VM's program.
    pub vm: bool,
    /// `None`: a client's, into the guest.
    pub out: Option<Key>,
    /// Since when the guest is to answer: the connection, then its reset.
    pub since: Instant,
    /// The guest's side is established.
    pub up: bool,
    /// The host's side said everything, and the guest's was told; the guest's did, and once all of it
    /// arrived the host's was told.
    host_done: bool,
    guest_done: bool,
    told: bool,
    /// The host's side takes no more right now.
    pub stuck: bool,
    /// What the guest sent last, once its side is over: a socket forgets it a while after that, however
    /// long the host's side takes.
    pub rest: VecDeque<u8>,
    pub over: bool,
}

impl Flow {
    pub fn new(guest: SocketHandle, host: Far, out: Option<Key>) -> Flow {
        Flow {
            guest,
            vm: host.is_vm(),
            host: Some(host),
            out,
            since: Instant::now(),
            up: false,
            host_done: false,
            guest_done: false,
            told: false,
            stuck: false,
            rest: VecDeque::new(),
            over: false,
        }
    }

    /// Whether the guest has to do something for this to go on, which it may never do.
    pub fn waits(&self) -> bool {
        !self.up || self.host.is_none()
    }

    /// Ends both sides at once.
    pub fn reset(&mut self, s: &mut tcp::Socket<'_>) {
        if let Some(h) = self.host.take() {
            h.cut();
        }
        self.rest.clear();
        s.abort();
        self.since = Instant::now();
    }

    /// Moves what can move between `s` and the host's socket; whether anything changed, so that it is
    /// worth another look.
    pub fn turn(&mut self, s: &mut tcp::Socket<'_>) -> bool {
        self.up |= s.may_send();
        if self.host.is_none() {
            // Until its reset has left for the guest, or never will.
            self.over = s.remote_endpoint().is_none() || self.since.elapsed() > ANSWER;
            return self.over;
        }
        if !self.up {
            // Refused, given up, or never answered.
            let on = s.is_open() && self.since.elapsed() <= ANSWER;
            if !on {
                self.reset(s);
            }
            return !on;
        }
        match self.exchange(s) {
            Ok(moved) => moved || self.over,
            Err(_) => {
                self.reset(s);
                true
            }
        }
    }

    /// [`Flow::turn`] for a connection that is up; an error ends it.
    fn exchange(&mut self, s: &mut tcp::Socket<'_>) -> io::Result<bool> {
        let moved = self.guest_says(s)? | self.host_says(s)?;
        s.set_keep_alive((s.send_queue() > 0).then_some(PROBE));
        match s.state() {
            // Without a goodbye from both.
            tcp::State::Closed if !(self.guest_done && self.host_done) => {
                return Err(ErrorKind::ConnectionReset.into());
            }
            tcp::State::Closed | tcp::State::TimeWait => self.over = self.told,
            _ => {}
        }
        Ok(moved)
    }

    /// Hands the host's side what the guest sent.
    fn guest_says(&mut self, s: &mut tcp::Socket<'_>) -> io::Result<bool> {
        let Some(host) = self.host.as_ref() else {
            return Ok(false);
        };
        use tcp::State::{CloseWait, Closed, Closing, LastAck, TimeWait};
        self.guest_done |= matches!(s.state(), CloseWait | LastAck | Closing | TimeWait);
        if matches!(s.state(), TimeWait | Closed) {
            while s.can_recv() {
                let _ = s.recv(|b| {
                    self.rest.extend(&*b);
                    (b.len(), ())
                });
            }
        }
        let mut moved = false;
        self.stuck = false;
        loop {
            let wrote = if s.can_recv() {
                let took = s.recv(|b| match host.write(b) {
                    Ok(n) => (n, Ok(n)),
                    Err(e) => (0, Err(e)),
                });
                took.map_err(io::Error::other)?
            } else if !self.rest.is_empty() {
                let wrote = host.write(self.rest.as_slices().0);
                self.rest.drain(..*wrote.as_ref().unwrap_or(&0));
                wrote
            } else {
                break;
            };
            match wrote {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(_) => moved = true,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.stuck = true;
                    return Ok(moved);
                }
                Err(e) => return Err(e),
            }
        }
        if self.guest_done && !self.told {
            self.told = true;
            host.finish();
        }
        Ok(moved)
    }

    /// Hands the guest what the host's side sent.
    fn host_says(&mut self, s: &mut tcp::Socket<'_>) -> io::Result<bool> {
        let Some(host) = self.host.as_ref() else {
            return Ok(false);
        };
        let mut moved = false;
        let mut more = true;
        while more && !self.host_done && s.can_send() {
            let got = s.send(|b| match host.read(b) {
                Ok(n) => (n, Ok((n, b.len()))),
                Err(e) => (0, Err(e)),
            });
            match got.map_err(io::Error::other)? {
                Ok((0, _)) => {
                    self.host_done = true;
                    s.close();
                    moved = true;
                }
                Ok((n, room)) => {
                    moved = true;
                    more = n == room;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => more = false,
                Err(e) => return Err(e),
            }
        }
        Ok(moved)
    }
}
