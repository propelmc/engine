//! The `host` address forwarder (spec §4.3): it listens on an instance's ports on `127.0.0.1`, and
//! a [`Gate`] decides what a connection gets. The gate is its slot's and outlives the listening.
//!
//! - **Idle** (no instance): the connection is closed at once.
//! - **Starting**: it is held until the slot goes live or the deadline passes, so no client
//!   traffic can reach a guest before its clock step.
//! - **Live**: it is proxied to the guest's `direct` address; [`GateHandle::idle`] shuts every
//!   proxied connection down, so a reset slot never carries a previous guest's sessions.
//! - **Draining** (a zero-kick `reset`): the live players' sessions stay up so the old guest can
//!   send them `ClientboundTransferPacket`, every other session ends, and new connections — the
//!   transferred players coming back — are held as in `Starting`. Either side closing ends a
//!   game-port session at once, whatever the gate (Paper keeps its half open a while after a
//!   client leaves; a client may never send again after Paper dropped it), so
//!   [`GateHandle::wait_drained`] returns as soon as the last player left.
//!   [`GateHandle::hand_off`] then holds them across the old guest's teardown until the new guest
//!   goes live.
//!
//! - **Sleeping** (a volume-backed instance asleep, its wake-on-join gateway): no VM. Status pings
//!   (and legacy `0xFE` ones) are answered from the server's cached status ([`Sleep`]) without
//!   waking anything; the first login whose name the policy admits turns the gate `Starting` and
//!   calls [`Sleep::wake`] once — every login meanwhile joins that one wake — and is held as in
//!   `Starting`, for at most [`Sleep::hold`]: past it, it gets a Login `Disconnect` with the
//!   cold-boot message instead of a client timeout. A name the policy refuses gets a
//!   `Disconnect` and wakes nothing. While that wake runs, status pings get the `Starting…`
//!   status. Once the woken guest is live the held logins' prefixes are replayed to it as for any
//!   held client: encryption (`online-mode`) starts only after, end to end.
//!
//! A forwarder bound with [`Options::GAME`] reads each game-port (listener 0) client's
//! [`handshake`](crate::mc::handshake) before it admits it: garbage is refused at once and a
//! silent client at the sniff deadline, and the prefix is replayed to the guest verbatim — but
//! for a transfer's intent, rewritten to a login ([`Options::rewrite_transfer`]). A login counts
//! as a [`ConnectedPlayer`] only once the guest has sent it [`JOINED_AFTER`] bytes: `Login Start`'s
//! name is unauthenticated, and a client that can't finish `online-mode` encryption never gets
//! that far, so it can't have a real player's name transferred to its own host. Every other port
//! is raw TCP.
//!
//! Threads, not async: one accept thread per forwarder, one per live session direction. A dev
//! box holds a handful of connections per slot; [`MAX_SESSIONS`] bounds the threads a local
//! client can make it spawn.

use crate::mc::handshake::{self, Prefix, Sniffed};
use propel_proto::api::{WakePolicy, WakeStats};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
/// What wakes the accept thread: one end of a socket pair its `poll` watches. Windows (where
/// only tests run a forwarder) has no pair: its accept loop polls the stop flag instead.
#[cfg(not(unix))]
#[derive(Debug)]
struct UnixStream;
#[cfg(not(unix))]
impl UnixStream {
    fn pair() -> io::Result<(UnixStream, UnixStream)> {
        Ok((UnixStream, UnixStream))
    }
}
#[cfg(not(unix))]
impl Write for &UnixStream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Sessions (held or proxied) per forwarder; beyond it a connection is closed at once.
pub const MAX_SESSIONS: usize = 256;
/// Back-off after a failed `accept` (e.g. `EMFILE`), which would otherwise spin: the pending
/// connection keeps the listener readable.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
/// Guest → client bytes after which a login is a player: past the `online-mode` encryption
/// request (a few hundred bytes) and anything else a server sends before it trusts the name;
/// a joining player gets the configuration phase's tags and its first chunks, far more.
pub const JOINED_AFTER: usize = 16 << 10;

/// What a sleeping gate's wake hook answers: the wake is on its way, or refused (the daemon is
/// shutting down…) with the message the login gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeDecision {
    Waking,
    Refuse(String),
}

/// Called once per wake with the name of the login that started it; must not block (it runs
/// on that login's connection thread).
pub type WakeHook = Arc<dyn Fn(&str) -> WakeDecision + Send + Sync>;

/// A sleeping gate: what it answers without a server, and whom it wakes.
pub struct Sleep {
    /// The status JSON served while asleep (nobody online).
    pub status: String,
    /// The status JSON served while a wake runs (the MOTD prefixed `Starting… `).
    pub starting: String,
    legacy: Vec<u8>,
    legacy_starting: Vec<u8>,
    /// How long a login waits for the woken server before it is sent [`Sleep::cold_boot`].
    pub hold: Duration,
    policy: WakePolicy,
    /// The Login `Disconnect` reasons (JSON) for a hold that ran out and for a refused name.
    pub cold_boot: String,
    pub not_known: String,
    pub wake: WakeHook,
}

impl Sleep {
    /// A sleeping gate serving `status` (the server's own, as captured; made asleep here) under
    /// `policy`, waking through `wake`.
    pub fn new(status: &Value, policy: &WakePolicy, wake: WakeHook) -> Sleep {
        let asleep = handshake::asleep_status(status);
        let starting = handshake::starting_status(&asleep, policy.starting_motd());
        Sleep {
            legacy: handshake::legacy_status(&asleep),
            legacy_starting: handshake::legacy_status(&starting),
            status: asleep.to_string(),
            starting: starting.to_string(),
            hold: Duration::from_millis(policy.hold_ms),
            cold_boot: handshake::text_json(policy.cold_boot_message()),
            not_known: handshake::text_json(propel_proto::api::NOT_KNOWN_MESSAGE),
            policy: policy.clone(),
            wake,
        }
    }

    /// Whether a login as `name` may wake the server: a valid player name the policy admits.
    pub fn admits(&self, name: &str) -> bool {
        propel_proto::control::is_player_name(name) && self.policy.admits(name)
    }

    pub fn policy(&self) -> &WakePolicy {
        &self.policy
    }
}

impl std::fmt::Debug for Sleep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sleep")
            .field("hold", &self.hold)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Sleep {
    /// The same answers and policy (the hook isn't comparable).
    fn eq(&self, o: &Sleep) -> bool {
        self.status == o.status && self.starting == o.starting && self.policy == o.policy
    }
}

impl Eq for Sleep {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Idle,
    Starting {
        until: Instant,
    },
    /// Listener `i` forwards to `targets[i]`; `None` closes the connection (unused port).
    Live {
        targets: Vec<Option<SocketAddr>>,
    },
    /// The players' live sessions stay; new connections are held as in `Starting`.
    Draining {
        until: Instant,
    },
    /// No VM: status pings answered from the cache, the first admitted login wakes it.
    Sleeping(Arc<Sleep>),
}

/// How a forwarder treats its listeners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Listener 0 is a Minecraft game port: its clients' handshakes are sniffed.
    pub game_port: bool,
    /// How long a game-port client has to send its handshake (and `Login Start`).
    pub sniff_timeout: Duration,
    /// Rewrite a transfer's handshake intent (3) to a login's (2) on the way to the guest, so a
    /// transferred player needs no `accepts-transfers=true`.
    pub rewrite_transfer: bool,
    /// Guest → client bytes before a login counts as a player ([`JOINED_AFTER`]).
    pub joined_after: usize,
}

impl Options {
    /// Every port raw TCP.
    pub const RAW: Options = Options {
        game_port: false,
        ..Options::GAME
    };
    /// Listener 0 the game port, the rest raw.
    pub const GAME: Options = Options {
        game_port: true,
        sniff_timeout: handshake::SNIFF_TIMEOUT,
        rewrite_transfer: true,
        joined_after: JOINED_AFTER,
    };
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub accepted: u64,
    pub proxied: u64,
    pub refused: u64,
    /// Answered by the forwarder itself (a sleeping or waking gate's cached status).
    pub answered: u64,
}

/// A player in a live game-port session, as its handshake and `Login Start` said (once the
/// guest has accepted it: [`JOINED_AFTER`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedPlayer {
    pub name: String,
    /// The server address the client connected to, raw (suffixes included).
    pub host: String,
    pub port: u16,
    pub protocol: i32,
}

impl ConnectedPlayer {
    /// The console line (`verb`: see [`handshake::transfer_command`]) that transfers this player
    /// back to the address it used, or `None` when it can't be transferred (an older client, an
    /// unsafe name or host).
    pub fn transfer_command(&self, verb: &str) -> Option<String> {
        handshake::transfer_command(verb, self.protocol, &self.host, self.port, &self.name)
    }

    /// Whether this player could follow a transfer: its client protocol, name and host allow
    /// one. Not whether the server has a transfer command — `transfer_verb` decides that (a
    /// Velocity proxy has none), so callers ask it first.
    pub fn transferable(&self) -> bool {
        self.transfer_command(handshake::TRANSFER_PLAIN).is_some()
    }
}

/// Both ends of one proxied session, so a gate change can end it from either side.
struct Session {
    client: TcpStream,
    upstream: TcpStream,
    /// Set once the guest has sent the login [`Options::joined_after`] bytes.
    player: Option<ConnectedPlayer>,
    /// Kept through a `Draining` gate: it ends when its client leaves (or at the drain timeout).
    draining: bool,
}

impl Session {
    fn end(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
        let _ = self.upstream.shutdown(Shutdown::Both);
    }
}

struct State {
    gate: Gate,
    /// Bumped on every gate change; proxies remember theirs.
    generation: u64,
    /// Bumped on every change to `Idle`, which ends whatever was held then.
    idled: u64,
    conns: HashMap<u64, Session>,
    /// A reset drains the gate or handed it over to its next instance: [`GateHandle::release`]
    /// leaves it be.
    handoff: bool,
    /// The sleeping gate a wake started from, kept while it is `Starting`: status pings get its
    /// `Starting…` status and logins wait at most its hold.
    waking: Option<Arc<Sleep>>,
    /// When a login started the running wake (for [`WakeStats::last_ms`]).
    woke_at: Option<Instant>,
    last_wake_ms: Option<f64>,
    /// When the first login of the instance starting (or live) behind this gate became a player
    /// ([`JOINED_AFTER`]): where a restore's `bytes_before_login` is cut.
    first_joined: Option<Instant>,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    next_id: AtomicU64,
    accepted: AtomicU64,
    proxied: AtomicU64,
    refused: AtomicU64,
    answered: AtomicU64,
    sessions: AtomicUsize,
    opts: Options,
    wakes: AtomicU64,
    coalesced: AtomicU64,
    /// Logins held for a wake right now, and the most at once.
    held: AtomicUsize,
    held_max: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Changes the gate to what `next` decides from the current state, under the lock; `None`
    /// leaves it be. Whether it changed. See [`GateHandle::set`].
    fn set_with(&self, next: impl FnOnce(&State) -> Option<(Gate, bool)>) -> bool {
        let mut st = self.lock();
        let Some((gate, handoff)) = next(&st) else {
            return false;
        };
        apply(&mut st, gate, handoff);
        drop(st);
        self.changed.notify_all();
        true
    }
}

/// Moves `st` to `gate`: every session of the earlier gate ends, except, entering `Draining`,
/// those of players who can be transferred. A `Starting` gate keeps the wake it came from (a
/// sleeping one's, or one already running); a live one records how long a login's wake took.
fn apply(st: &mut State, gate: Gate, handoff: bool) {
    let drain = matches!(gate, Gate::Draining { .. });
    st.waking = match &gate {
        Gate::Starting { .. } => st.waking.clone().or_else(|| match &st.gate {
            Gate::Sleeping(s) => Some(s.clone()),
            _ => None,
        }),
        _ => None,
    };
    match &gate {
        Gate::Starting { .. } => st.first_joined = None,
        Gate::Live { .. } => {
            if let Some(t) = st.woke_at.take() {
                st.last_wake_ms = Some(crate::boot::ms(t.elapsed()));
            }
        }
        _ => st.woke_at = None,
    }
    st.idled += u64::from(gate == Gate::Idle);
    st.gate = gate;
    st.generation += 1;
    st.handoff = handoff;
    st.conns.retain(|_, s| {
        let keep = drain && s.player.as_ref().is_some_and(ConnectedPlayer::transferable);
        if keep {
            s.draining = true;
        } else {
            s.end();
        }
        keep
    });
}

/// The gate side of a [`Forwarder`], shareable: the daemon keeps one per pooled slot, whether
/// something listens for it or not, so a `reset` can drain the slot an instance holds.
#[derive(Clone)]
pub struct GateHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for GateHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GateHandle").field("gate", &self.gate()).finish()
    }
}

pub struct Forwarder {
    handle: GateHandle,
    addrs: Vec<SocketAddr>,
    stop: Arc<AtomicBool>,
    /// Written on drop to wake the accept thread's `poll`.
    wake: UnixStream,
    thread: Option<JoinHandle<Vec<Listener>>>,
}

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forwarder")
            .field("addrs", &self.addrs)
            .field("gate", &self.gate())
            .finish()
    }
}

/// Whether connections to `at` reach a server that listens on every address. On Linux a second listener
/// there is refused; macOS lets it take that server's local connections, without a word to either.
fn served_by_another(at: SocketAddrV4) -> bool {
    cfg!(target_os = "macos")
        && at.port() != 0
        && match TcpStream::connect_timeout(&at.into(), Duration::from_millis(250)) {
            Ok(_) => true,
            // Its backlog is full.
            Err(e) => e.kind() == io::ErrorKind::TimedOut,
        }
}

/// How long a port that this process closed may still be taken by a copy of its own listener: a program it
/// is starting at that moment (another server's VM) has all its open files from the `fork` until the
/// `exec`, 4 ms at most in a measurement with four threads that start programs all the time. On macOS a
/// program started between a socket's making and its close-on-exec flag has it until it closes what it
/// inherited, which is the first thing the VM program does.
const COPY_LIVES: Duration = Duration::from_millis(250);

/// When this process last closed which address, for as long as [`COPY_LIVES`].
static CLOSED: Mutex<Vec<(SocketAddr, Instant)>> = Mutex::new(Vec::new());

fn closed() -> MutexGuard<'static, Vec<(SocketAddr, Instant)>> {
    let mut c = CLOSED.lock().unwrap_or_else(|p| p.into_inner());
    c.retain(|(_, at)| at.elapsed() < COPY_LIVES);
    c
}

/// A listener of ours. Once it is closed, its port still counts as ours for a moment ([`COPY_LIVES`]).
#[derive(Debug)]
pub struct Listener {
    // Dropped in this order: the port is closed before that is noted.
    socket: TcpListener,
    _noted: NoteClosed,
}

#[derive(Debug)]
struct NoteClosed(SocketAddr);

impl Drop for NoteClosed {
    fn drop(&mut self) {
        closed().push((self.0, Instant::now()));
    }
}

impl std::ops::Deref for Listener {
    type Target = TcpListener;

    fn deref(&self) -> &TcpListener {
        &self.socket
    }
}

impl Listener {
    /// All of `ports`, or none of them.
    pub fn open_all(ip: Ipv4Addr, ports: &[u16]) -> io::Result<Vec<Listener>> {
        let open = |&p| Listener::open(SocketAddrV4::new(ip, p));
        ports.iter().map(open).collect()
    }

    /// A port that is taken is waited for if this process had it a moment ago; somebody else's never is.
    pub fn open(at: SocketAddrV4) -> io::Result<Listener> {
        let copy_until = closed()
            .iter()
            .filter(|(a, _)| *a == at.into())
            .map(|(_, closed)| *closed + COPY_LIVES)
            .max();
        // Longer each time: on macOS every look is a connection to whoever has the port.
        let mut pause = Duration::from_millis(1);
        let socket = loop {
            let taken = match served_by_another(at) {
                true => io::ErrorKind::AddrInUse.into(),
                false => match TcpListener::bind(at) {
                    Ok(l) => break l,
                    Err(e) => e,
                },
            };
            if taken.kind() != io::ErrorKind::AddrInUse || copy_until.is_none_or(|t| Instant::now() >= t) {
                return Err(io::Error::new(taken.kind(), format!("bind {at}: {taken}")));
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(16));
        };
        socket.set_nonblocking(true)?;
        Ok(Listener {
            _noted: NoteClosed(socket.local_addr()?),
            socket,
        })
    }
}

/// Whether nothing else listens on `port` right now.
pub fn is_free(ip: Ipv4Addr, port: u16) -> bool {
    Listener::open(SocketAddrV4::new(ip, port)).is_ok()
}

impl std::ops::Deref for Forwarder {
    type Target = GateHandle;

    fn deref(&self) -> &GateHandle {
        &self.handle
    }
}

impl Forwarder {
    /// Binds every port on `ip` (port 0 picks a free one) and starts accepting, idle; every
    /// port raw TCP.
    pub fn bind(ip: Ipv4Addr, ports: &[u16]) -> io::Result<Forwarder> {
        Forwarder::bind_with(ip, ports, Options::RAW)
    }

    /// [`Forwarder::bind`] with listener 0 a Minecraft game port ([`Options::GAME`]).
    pub fn bind_game(ip: Ipv4Addr, ports: &[u16]) -> io::Result<Forwarder> {
        Forwarder::bind_with(ip, ports, Options::GAME)
    }

    pub fn bind_with(ip: Ipv4Addr, ports: &[u16], opts: Options) -> io::Result<Forwarder> {
        Forwarder::listen(&GateHandle::new(opts), ip, ports)
    }

    /// Listens on `ports` for `gate`, until it is dropped: that idles the gate and closes them.
    pub fn listen(gate: &GateHandle, ip: Ipv4Addr, ports: &[u16]) -> io::Result<Forwarder> {
        let listeners = Listener::open_all(ip, ports)?;
        let mut f = Forwarder {
            handle: gate.clone(),
            addrs: Vec::new(),
            stop: Arc::default(),
            wake: UnixStream::pair()?.0,
            thread: None,
        };
        f.accept(listeners)?;
        Ok(f)
    }

    /// Accepts on `listeners`, from a thread of its own.
    fn accept(&mut self, listeners: Vec<Listener>) -> io::Result<()> {
        self.addrs = listeners
            .iter()
            .map(|l| l.local_addr())
            .collect::<io::Result<_>>()?;
        let (wake, woken) = UnixStream::pair()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (sh, stopped) = (self.handle.shared.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name(format!("fwd-{}", self.addrs.first().map_or(0, SocketAddr::port)))
            .spawn(move || {
                accept_loop(&sh, &stopped, &listeners, &woken);
                listeners
            })?;
        (self.stop, self.wake, self.thread) = (stop, wake, Some(thread));
        Ok(())
    }

    /// Ends the thread, and gives back what it accepted on, still open.
    fn halt(&mut self) -> Vec<Listener> {
        self.stop.store(true, Ordering::SeqCst);
        let _ = (&self.wake).write_all(b"x");
        let ended = self.thread.take().map(JoinHandle::join);
        ended.and_then(std::thread::Result::ok).unwrap_or_default()
    }

    /// Listens on `more` as well, which come after those it has. None of those closes meanwhile, and the gate
    /// keeps whom it holds. (If no thread can be started for them, all are closed.)
    pub fn add(&mut self, more: Vec<Listener>) -> io::Result<()> {
        let mut all = self.halt();
        all.extend(more);
        self.accept(all)
    }

    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }

    /// A handle on this forwarder's gate that outlives no more than its uses need.
    pub fn handle(&self) -> GateHandle {
        self.handle.clone()
    }
}

impl GateHandle {
    /// An idle gate nothing listens for yet ([`Forwarder::listen`]).
    pub fn new(opts: Options) -> GateHandle {
        GateHandle {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    gate: Gate::Idle,
                    generation: 0,
                    idled: 0,
                    conns: HashMap::new(),
                    handoff: false,
                    waking: None,
                    woke_at: None,
                    last_wake_ms: None,
                    first_joined: None,
                }),
                changed: Condvar::new(),
                next_id: AtomicU64::new(0),
                accepted: AtomicU64::new(0),
                proxied: AtomicU64::new(0),
                refused: AtomicU64::new(0),
                answered: AtomicU64::new(0),
                sessions: AtomicUsize::new(0),
                opts,
                wakes: AtomicU64::new(0),
                coalesced: AtomicU64::new(0),
                held: AtomicUsize::new(0),
                held_max: AtomicUsize::new(0),
            }),
        }
    }

    pub fn gate(&self) -> Gate {
        self.shared.lock().gate.clone()
    }

    pub fn stats(&self) -> Stats {
        let sh = &self.shared;
        Stats {
            accepted: sh.accepted.load(Ordering::SeqCst),
            proxied: sh.proxied.load(Ordering::SeqCst),
            refused: sh.refused.load(Ordering::SeqCst),
            answered: sh.answered.load(Ordering::SeqCst),
        }
    }

    /// The wake-on-join counters since the last [`GateHandle::reset_wake_stats`].
    pub fn wake_stats(&self) -> WakeStats {
        let sh = &self.shared;
        WakeStats {
            count: sh.wakes.load(Ordering::SeqCst),
            last_ms: sh.lock().last_wake_ms,
            coalesced: sh.coalesced.load(Ordering::SeqCst),
            held_max: u32::try_from(sh.held_max.load(Ordering::SeqCst)).unwrap_or(u32::MAX),
        }
    }

    /// Forgets the wake-on-join counters (the slot's next keeper starts from zero).
    pub fn reset_wake_stats(&self) {
        let sh = &self.shared;
        sh.wakes.store(0, Ordering::SeqCst);
        sh.coalesced.store(0, Ordering::SeqCst);
        sh.held_max.store(0, Ordering::SeqCst);
        sh.lock().last_wake_ms = None;
    }

    /// Sleeping: the wake-on-join gateway of `s` (see the module docs). Any held connection
    /// re-decides: a login held across a hibernate wakes it; one already waiting on a wake that
    /// failed is told so.
    pub fn sleep(&self, s: Arc<Sleep>) {
        self.set(Gate::Sleeping(s), false);
    }

    /// Whether a wake started from a sleeping gate is still running (its `Starting…` status
    /// served).
    pub fn waking(&self) -> bool {
        self.shared.lock().waking.is_some()
    }

    /// An instance kept the slot while it sleeps and its VM ended: a live gate's sessions end
    /// (idle); a gate holding clients — a hibernate's, a wake retrying — or asleep stays as it is
    /// for whatever comes next.
    pub fn release_kept(&self) {
        self.set_with(|st| matches!(st.gate, Gate::Live { .. }).then_some((Gate::Idle, false)));
    }

    /// Changes the gate. Every session of an earlier gate ends — both ends, so neither pipe
    /// direction is left blocked on a half-open socket — except, entering `Draining`, those of
    /// players who can be transferred.
    /// `handoff` says whether the gate is handed off from now on.
    fn set(&self, gate: Gate, handoff: bool) {
        self.set_with(|_| Some((gate, handoff)));
    }

    /// [`GateHandle::set`] to what `next` decides from the current state, under the same lock;
    /// `None` leaves the gate be. Whether it changed.
    fn set_with(&self, next: impl FnOnce(&State) -> Option<(Gate, bool)>) -> bool {
        self.shared.set_with(next)
    }

    /// Holds new connections until [`GateHandle::live`] or `until`, whichever is first.
    /// Connections held for a hand-off stay held, and the hand-off stays (a restore that fails
    /// and retries keeps them; the reset's `Handoff` idles them if it fails for good). From a
    /// sleeping gate (or during a wake) it keeps serving the `Starting…` status.
    pub fn starting(&self, until: Instant) {
        self.set_with(|st| Some((Gate::Starting { until }, st.handoff)));
    }

    /// `targets[i]` serves listener `i`; missing entries close their connections.
    pub fn live(&self, targets: Vec<Option<SocketAddr>>) {
        self.set(Gate::Live { targets }, false);
    }

    /// Closes every session, held or proxied.
    pub fn idle(&self) {
        self.set(Gate::Idle, false);
    }

    /// Keeps the transferable players' sessions (see the module docs) and holds new
    /// connections until [`GateHandle::live`] or `until`. The reset owns the gate from here: the
    /// old instance dying meanwhile ([`GateHandle::release`]) leaves it be.
    pub fn draining(&self, until: Instant) {
        self.set(Gate::Draining { until }, true);
    }

    /// Waits until every session kept by [`GateHandle::draining`] has ended or `timeout` has
    /// passed, then ends the rest; returns how many it had to end. Held connections stay held.
    pub fn wait_drained(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let sh = &self.shared;
        let mut st = sh.lock();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let draining = st.conns.values().filter(|s| s.draining).count();
            if draining == 0 {
                return 0;
            }
            if left.is_zero() {
                st.conns.retain(|_, s| {
                    if s.draining {
                        s.end();
                    }
                    !s.draining
                });
                return draining;
            }
            st = sh
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// `Starting` until `until`, owned by the next instance: the old instance's teardown
    /// ([`GateHandle::release`]) keeps every held connection for it, and so does the next
    /// instance's restore ([`GateHandle::starting`]) until [`GateHandle::live`] or
    /// [`GateHandle::idle`] ends the hand-off.
    pub fn hand_off(&self, until: Instant) {
        self.set(Gate::Starting { until }, true);
    }

    /// Idles the gate if it is still handed off (nobody took it); whether it did. A gate some
    /// instance owns again is left to it.
    pub fn cancel_hand_off(&self) -> bool {
        self.set_with(|st| st.handoff.then_some((Gate::Idle, false)))
    }

    /// An instance let go of its slot: idle, unless a reset drains it or handed it off to its
    /// successor (checked under the same lock as the change).
    pub fn release(&self) {
        self.set_with(|st| (!st.handoff).then_some((Gate::Idle, false)));
    }

    /// Whether the gate was handed off and not yet taken live or idled.
    pub fn handed_off(&self) -> bool {
        self.shared.lock().handoff
    }

    /// The players in live game-port sessions right now (each joined: [`JOINED_AFTER`]).
    pub fn players(&self) -> Vec<ConnectedPlayer> {
        let st = self.shared.lock();
        let mut v: Vec<(u64, ConnectedPlayer)> = st
            .conns
            .iter()
            .filter_map(|(id, s)| s.player.clone().map(|p| (*id, p)))
            .collect();
        v.sort_by_key(|(id, _)| *id);
        v.into_iter().map(|(_, p)| p).collect()
    }

    /// When the first player joined the instance behind this gate (see [`JOINED_AFTER`]).
    pub fn first_joined(&self) -> Option<Instant> {
        self.shared.lock().first_joined
    }

    /// Connections being proxied right now.
    pub fn active(&self) -> usize {
        self.shared.lock().conns.len()
    }

    /// Connections being served right now: held by a `Starting` gate, connecting, or proxied.
    pub fn sessions(&self) -> usize {
        self.shared.sessions.load(Ordering::SeqCst)
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        drop(self.halt());
        // Whoever came until now, came before this.
        self.idle();
    }
}

/// How often the Windows accept loop looks at its listeners and the stop flag.
#[cfg(not(unix))]
const ACCEPT_POLL: Duration = Duration::from_millis(5);

/// See the Unix variant: the listeners are non-blocking, so this polls them.
#[cfg(not(unix))]
fn accept_loop(sh: &Arc<Shared>, stop: &AtomicBool, listeners: &[Listener], _woken: &UnixStream) {
    while !stop.load(Ordering::SeqCst) {
        let mut any = false;
        for (i, l) in listeners.iter().enumerate() {
            match l.accept() {
                Ok((conn, _)) => {
                    any = true;
                    admit_conn(sh, i, conn);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => std::thread::sleep(ACCEPT_BACKOFF),
            }
        }
        if !any {
            std::thread::sleep(ACCEPT_POLL);
        }
    }
}

#[cfg(unix)]
fn pollfd(fd: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

#[cfg(unix)]
/// Polls every listener plus the wake socket; no timeout, so a dropped forwarder's ports stop
/// listening the moment it is dropped, and a wake socket leaves no TIME_WAIT behind.
fn accept_loop(sh: &Arc<Shared>, stop: &AtomicBool, listeners: &[Listener], woken: &UnixStream) {
    let mut fds: Vec<libc::pollfd> = listeners.iter().map(|l| pollfd(&**l)).collect();
    fds.push(pollfd(woken));
    let nfds = libc::nfds_t::try_from(fds.len()).expect("a few dozen fds");
    while !stop.load(Ordering::SeqCst) {
        for p in &mut fds {
            p.revents = 0;
        }
        // SAFETY: `fds` is a valid array of `nfds` pollfds that outlives the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), nfds, -1) } < 0 {
            // EINTR; anything else (EFAULT, EINVAL) can't happen with this array.
            continue;
        }
        for (i, l) in listeners.iter().enumerate() {
            if fds[i].revents == 0 {
                continue;
            }
            match l.accept() {
                Ok((conn, _)) => admit_conn(sh, i, conn),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => std::thread::sleep(ACCEPT_BACKOFF),
            }
        }
    }
}

/// Counts a session for as long as it lives.
struct SessionSlot(Arc<Shared>);

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A proxied session's entry in the table, removed (and both ends shut) however its thread
/// ends — EOF, an error, a panic — so no stale player outlives its connection.
struct Registered<'a> {
    sh: &'a Shared,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        if let Some(s) = self.sh.lock().conns.remove(&self.id) {
            s.end();
        }
        self.sh.changed.notify_all();
    }
}

fn admit_conn(sh: &Arc<Shared>, i: usize, conn: TcpStream) {
    sh.accepted.fetch_add(1, Ordering::SeqCst);
    if sh.sessions.fetch_add(1, Ordering::SeqCst) >= MAX_SESSIONS {
        sh.sessions.fetch_sub(1, Ordering::SeqCst);
        sh.refused.fetch_add(1, Ordering::SeqCst);
        return;
    }
    let slot = SessionSlot(sh.clone());
    let _ = conn.set_nonblocking(false);
    let came = sh.lock().idled;
    let worker = sh.clone();
    let spawned = std::thread::Builder::new()
        .name("fwd-conn".into())
        .spawn(move || {
            let _slot = slot;
            serve(&worker, i, conn, came);
        });
    if spawned.is_err() {
        // The closure — the session slot and the connection with it — is already dropped.
        sh.refused.fetch_add(1, Ordering::SeqCst);
    }
}

/// How a connection's wait at the gate ended.
#[derive(Debug, PartialEq)]
enum Admit {
    /// Proxy to this target, admitted under this gate generation.
    Go(SocketAddr, u64),
    /// Close it.
    Refuse,
    /// A login: send it this Login `Disconnect` reason (JSON), then close it.
    Disconnect(String),
}

/// Counts a login held for a wake while it waits.
struct HeldLogin<'a>(&'a Shared);

impl<'a> HeldLogin<'a> {
    fn new(sh: &'a Shared) -> HeldLogin<'a> {
        let now = sh.held.fetch_add(1, Ordering::SeqCst) + 1;
        sh.held_max.fetch_max(now, Ordering::SeqCst);
        HeldLogin(sh)
    }
}

impl Drop for HeldLogin<'_> {
    fn drop(&mut self) {
        self.0.held.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Waits out a `Starting` or `Draining` gate; a sleeping one wakes for an admitted `login`
/// (the name its `Login Start` gave). Returns where to proxy (and the generation it belongs to),
/// or how to turn the client away. A `ping` (a game-port status or legacy ping) is refused once
/// the gate is asleep or waking, for the gateway to answer ([`answer_cached`]). `came` is
/// [`State::idled`] when it connected.
fn admit(sh: &Shared, i: usize, login: Option<&str>, ping: bool, came: u64) -> Admit {
    let mut st = sh.lock();
    // The wake this login waits on, and until when.
    let mut waited: Option<(Arc<Sleep>, Instant)> = None;
    let mut _held = None;
    let over = |waited: &Option<(Arc<Sleep>, Instant)>| match waited {
        Some((s, _)) => Admit::Disconnect(s.cold_boot.clone()),
        None => Admit::Refuse,
    };
    loop {
        if st.idled != came {
            // Idle since it connected, however short: what the gate does now is for the slot's next
            // instance. A login held for a wake is told, never closed silently.
            return over(&waited);
        }
        match &st.gate {
            Gate::Idle => return over(&waited),
            Gate::Live { targets } => {
                return targets
                    .get(i)
                    .copied()
                    .flatten()
                    .map_or(Admit::Refuse, |t| Admit::Go(t, st.generation));
            }
            Gate::Starting { .. } if ping && st.waking.is_some() => return Admit::Refuse,
            Gate::Starting { until } | Gate::Draining { until } => {
                let mut until = *until;
                if let (Some(_), Some(s), None) = (login, &st.waking, &waited) {
                    // Joins the wake already running.
                    sh.coalesced.fetch_add(1, Ordering::SeqCst);
                    waited = Some((s.clone(), Instant::now() + s.hold));
                    _held = Some(HeldLogin::new(sh));
                }
                if let Some((_, d)) = &waited {
                    until = until.min(*d);
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return over(&waited);
                }
                st = sh
                    .changed
                    .wait_timeout(st, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            Gate::Sleeping(s) => {
                let s = s.clone();
                let Some(name) = login else {
                    // Extra ports, and anything not a login: nothing to wake for.
                    return Admit::Refuse;
                };
                if waited.is_some() {
                    // The wake it waited on went back to sleep: it failed.
                    return over(&waited);
                }
                if !s.admits(name) {
                    return Admit::Disconnect(s.not_known.clone());
                }
                let now = Instant::now();
                apply(&mut st, Gate::Starting { until: now + s.hold }, false);
                st.woke_at = Some(now);
                sh.wakes.fetch_add(1, Ordering::SeqCst);
                waited = Some((s.clone(), now + s.hold));
                _held = Some(HeldLogin::new(sh));
                drop(st);
                sh.changed.notify_all();
                if let WakeDecision::Refuse(why) = (s.wake)(name) {
                    // Back to sleep (unless something else took the gate meanwhile).
                    sh.set_with(|st| {
                        (matches!(st.gate, Gate::Starting { .. })
                            && st.waking.as_ref().is_some_and(|w| Arc::ptr_eq(w, &s)))
                        .then(|| (Gate::Sleeping(s.clone()), false))
                    });
                    return Admit::Disconnect(handshake::text_json(&why));
                }
                st = sh.lock();
            }
        }
    }
}

/// A sleeping (or waking) gate's own answer to a status or legacy ping: whether it answered.
fn answer_cached(sh: &Shared, client: &TcpStream, p: &Prefix) -> bool {
    let cached = {
        let st = sh.lock();
        match (&st.gate, &st.waking) {
            (Gate::Sleeping(s), _) => Some((s.clone(), false)),
            (Gate::Starting { .. }, Some(s)) => Some((s.clone(), true)),
            _ => None,
        }
    };
    let Some((s, starting)) = cached else {
        return false;
    };
    let mut c = client;
    let ok = match &p.sniffed {
        Sniffed::Status(_) => {
            let json = if starting { &s.starting } else { &s.status };
            let _ = c.set_nodelay(true);
            handshake::serve_status(&mut c, p.after_handshake(), json, handshake::ANSWER_TIMEOUT).is_ok()
        }
        Sniffed::Legacy => {
            let bytes = if starting { &s.legacy_starting } else { &s.legacy };
            c.write_all(bytes).is_ok()
        }
        Sniffed::Login { .. } => return false,
    };
    let counter = if ok { &sh.answered } else { &sh.refused };
    counter.fetch_add(1, Ordering::SeqCst);
    let _ = client.shutdown(Shutdown::Write);
    true
}

/// The game port's prefix, read before admission: `None` refuses the client (idle slot,
/// garbage, too slow).
fn sniff(sh: &Shared, client: &TcpStream) -> Option<Prefix> {
    if sh.lock().gate == Gate::Idle {
        return None;
    }
    let mut c = client;
    handshake::sniff(&mut c, sh.opts.sniff_timeout).ok()
}

fn player_of(sniffed: Sniffed) -> Option<ConnectedPlayer> {
    match sniffed {
        Sniffed::Login { handshake, name } => Some(ConnectedPlayer {
            name,
            host: handshake.address,
            port: handshake.port,
            protocol: handshake.protocol,
        }),
        Sniffed::Legacy | Sniffed::Status(_) => None,
    }
}

/// Ends session `id` and drops its entry (a drain waiting on it wakes).
fn end_session(sh: &Shared, id: u64) {
    if let Some(s) = sh.lock().conns.remove(&id) {
        s.end();
    }
    sh.changed.notify_all();
}

fn serve(sh: &Arc<Shared>, i: usize, client: TcpStream, came: u64) {
    let refuse = || {
        sh.refused.fetch_add(1, Ordering::SeqCst);
    };
    let prefix = if i == 0 && sh.opts.game_port {
        match sniff(sh, &client) {
            Some(p) => Some(p),
            None => return refuse(),
        }
    } else {
        None
    };
    if let Some(p) = &prefix
        && answer_cached(sh, &client, p)
    {
        return;
    }
    let login = prefix.as_ref().and_then(|p| match &p.sniffed {
        Sniffed::Login { name, .. } => Some(name.as_str()),
        _ => None,
    });
    let ping = prefix.is_some() && login.is_none();
    let (target, generation) = match admit(sh, i, login, ping, came) {
        Admit::Go(t, g) => (t, g),
        // A ping held across a hibernate: the gateway answers it once it is up.
        Admit::Refuse
            if let Some(p) = &prefix
                && ping
                && answer_cached(sh, &client, p) =>
        {
            return;
        }
        Admit::Refuse => return refuse(),
        Admit::Disconnect(reason) => {
            let _ = handshake::login_disconnect(&mut &client, &reason);
            let _ = client.shutdown(Shutdown::Write);
            return refuse();
        }
    };
    let Ok(mut upstream) = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT) else {
        return refuse();
    };
    let (Ok(c_session), Ok(u_session), Ok(c2), Ok(u2)) = (
        client.try_clone(),
        upstream.try_clone(),
        client.try_clone(),
        upstream.try_clone(),
    ) else {
        return refuse();
    };
    let id = sh.next_id.fetch_add(1, Ordering::SeqCst);
    let registered = {
        let mut st = sh.lock();
        if st.generation != generation {
            // The gate moved while we connected.
            return refuse();
        }
        st.conns.insert(
            id,
            Session {
                client: c_session,
                upstream: u_session,
                player: None,
                draining: false,
            },
        );
        Registered { sh, id }
    };
    sh.proxied.fetch_add(1, Ordering::SeqCst);
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let game = prefix.is_some();
    let mut pending = None;
    if let Some(p) = prefix {
        let bytes = if sh.opts.rewrite_transfer {
            p.login_intent()
        } else {
            p.bytes
        };
        if upstream.write_all(&bytes).is_err() {
            return;
        }
        pending = player_of(p.sniffed);
    }
    let up_sh = sh.clone();
    if let Ok(up) = std::thread::Builder::new().name("fwd-up".into()).spawn(move || {
        pipe(c2, u2, |_| {});
        // A game client left: the session is over, whatever the guest's half does (Paper keeps
        // it open a while) — its record goes now, and a drain needn't wait.
        if game {
            end_session(&up_sh, id);
        }
    }) {
        let mut seen = 0;
        pipe(upstream, client, |n| {
            seen += n;
            if seen >= sh.opts.joined_after
                && let Some(player) = pending.take()
            {
                let mut st = sh.lock();
                if let Some(s) = st.conns.get_mut(&id) {
                    s.player = Some(player);
                    st.first_joined.get_or_insert_with(Instant::now);
                }
            }
        });
        // The guest dropped a game client (a kick, a failed login): nothing more to say to it,
        // and a client that never sends again must not keep its session (or record) alive.
        if game {
            end_session(sh, id);
        }
        let _ = up.join();
    }
    drop(registered);
}

/// Copies until EOF or error, then half-closes the writer (the peer sees EOF). A failed write
/// also shuts the reader down, so its peer stops sending into a dead session. `seen` hears of
/// every chunk before it is written on.
fn pipe(mut from: TcpStream, mut to: TcpStream, mut seen: impl FnMut(usize)) {
    let mut buf = [0u8; 16 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                seen(n);
                if to.write_all(&buf[..n]).is_err() {
                    let _ = from.shutdown(Shutdown::Both);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
pub(crate) mod testutil;

// The forwarders run in the Linux daemon; on Windows, loopback TCP reports a peer's close (and
// its timing) differently.
#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod sleep_tests;
