//! A minimal offline Minecraft client: the build's warmup join (`snapshot.warmup_join`).
//!
//! A freshly started Paper pays for its first-ever player join — the login and configuration
//! code is loaded and JIT-compiled, the registries are serialised, the first chunks are sent —
//! and a snapshot taken before any join makes every restored instance pay it again on its first
//! join (and on the reconnect of a zero-kick `reset`). [`join`] performs one such join before the
//! snapshot, so restored instances start past it.
//!
//! The exchange, for protocol ≥ [`MIN_PROTOCOL`] (1.20.5, the first with the Configuration
//! phase's known packs):
//!
//! - Handshake (`next_state` 2) → Login Start (name and offline UUID);
//! - Login: `SetCompression` (0x03) switches framing, `LoginFinished` (0x02) is answered by
//!   `LoginAcknowledged` (0x03); custom queries and cookie requests are declined. Since Minecraft 26.4
//!   `SetCompression` only announces the threshold: `LoginFinished` ends with a byte of flags, and with
//!   [`WITH_COMPRESSION`] in it the framing switches after `LoginAcknowledged`. Which of the two it is shows in
//!   the frame after `SetCompression` ([`Conn::is_plain_login`]);
//! - Configuration: `SelectKnownPacks` is echoed (the client "has" the server's packs), a
//!   server resource pack (`resource-pack`) reported loaded, keep-alives and pings answered,
//!   cookie requests declined, `FinishConfiguration` (0x03) acknowledged;
//! - Play: the first packet means the player is in; the client reads what the server sends (the
//!   chunks around the spawn) for a [`Dwell`], gives its caller time to do something while the player is
//!   there, and closes.
//!
//! The packet ids it relies on are the ones every protocol from 1.20.5 to 26.4 shares; the
//! clientbound packets that moved between versions (`SelectKnownPacks`, Add Resource Pack, the code of
//! conduct, the chunks) are recognised by their shape, not their id, so a newer server's protocol
//! number comes from its own Server List Ping. Everything is bounded: one deadline for the whole
//! join (every read and write gets what is left of it), [`MAX_FRAME`] per packet and
//! [`MAX_INFLATED`] per decompressed packet.

use crate::mc::slp::{handshake_payload, read_varint, write_string, write_varint};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// The throwaway player of the warmup join.
pub const WARMUP_PLAYER: &str = "PropelWarmup";
/// The whole warmup join may take this long.
pub const JOIN_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the build's player stays: it often has the chunks around the spawn generated, which takes some
/// machines seconds.
pub const DWELL: Dwell = Dwell {
    min: Duration::from_secs(1),
    chunks: 65,
    max: Duration::from_secs(3),
};

/// The client's stay in Play: at least `min`, then until it has `chunks`, at most `max`.
///
/// Not until the chunks stop coming: where they are generated first, a second can pass without one. And
/// Fabric sends 9 and then waits for an answer whose id differs between versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dwell {
    pub min: Duration,
    pub chunks: u32,
    pub max: Duration,
}

impl Dwell {
    /// This stay where there are at most `chunks` to wait for.
    pub fn with_at_most(self, chunks: u32) -> Dwell {
        Dwell {
            chunks: self.chunks.min(chunks),
            ..self
        }
    }

    /// How long it is with `chunks` so far.
    fn with(&self, chunks: u32) -> Duration {
        if chunks < self.chunks { self.max } else { self.min }
    }
}

/// Minecraft 1.20.5: the oldest protocol this client speaks.
pub const MIN_PROTOCOL: i32 = 766;
/// The longest frame the protocol allows (a 3-byte VarInt length).
pub const MAX_FRAME: usize = (1 << 21) - 1;
/// The largest packet vanilla inflates.
pub const MAX_INFLATED: usize = 8 << 20;

const LOGIN: i32 = 2;

// Login.
const L_DISCONNECT: i32 = 0x00;
const L_HELLO: i32 = 0x01;
const L_FINISHED: i32 = 0x02;
const L_COMPRESSION: i32 = 0x03;
const L_CUSTOM_QUERY: i32 = 0x04;
const L_COOKIE_REQUEST: i32 = 0x05;
/// Minecraft 26.4's last clientbound login packet, `ApplyOptions` (only in online mode).
const L_LAST: i32 = 0x06;
const LS_HELLO: i32 = 0x00;
const LS_CUSTOM_QUERY_ANSWER: i32 = 0x02;
const LS_ACKNOWLEDGED: i32 = 0x03;
const LS_COOKIE_RESPONSE: i32 = 0x04;
/// The flag in the last byte of 26.4's `LoginFinished`: what comes after `LoginAcknowledged` is compressed.
const WITH_COMPRESSION: u8 = 2;
// Configuration.
const C_COOKIE_REQUEST: i32 = 0x00;
const C_DISCONNECT: i32 = 0x02;
const C_FINISH: i32 = 0x03;
const C_KEEP_ALIVE: i32 = 0x04;
const C_PING: i32 = 0x05;
const CS_COOKIE_RESPONSE: i32 = 0x01;
const CS_FINISH: i32 = 0x03;
const CS_KEEP_ALIVE: i32 = 0x04;
const CS_PONG: i32 = 0x05;
const CS_RESOURCE_PACK: i32 = 0x06;
const CS_KNOWN_PACKS: i32 = 0x07;
const CS_ACCEPT_CODE_OF_CONDUCT: i32 = 0x09;

/// The first id that the code of conduct had (Minecraft 1.21.9). It has only moved up since, and so have the packets
/// after the dialogs, which came with it or later.
const C_CODE_OF_CONDUCT_FROM: i32 = 0x13;

/// Whether a configuration packet is the code of conduct: one text and nothing else. A server that has one waits
/// until it is accepted.
fn is_code_of_conduct(id: i32, payload: &[u8]) -> bool {
    let mut cur = payload;
    id >= C_CODE_OF_CONDUCT_FROM && take_string(&mut cur).is_some_and(|s| !s.is_empty()) && cur.is_empty()
}

/// Where the join was when it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Connect,
    Login,
    Configuration,
    Play,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Stage::Connect => "connect",
            Stage::Login => "login",
            Stage::Configuration => "configuration",
            Stage::Play => "play",
        })
    }
}

#[derive(Debug)]
pub enum JoinError {
    /// The server speaks an older protocol than [`MIN_PROTOCOL`].
    Unsupported(i32),
    /// The server asked for encryption: it is in online mode.
    OnlineMode,
    /// The server disconnected the player, with its reason.
    Kicked {
        stage: Stage,
        reason: String,
    },
    /// The deadline passed.
    Timeout(Stage),
    /// The server closed the connection.
    Closed(Stage),
    Protocol {
        stage: Stage,
        message: String,
    },
    Io {
        stage: Stage,
        error: io::Error,
    },
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JoinError::Unsupported(p) => write!(
                f,
                "the server speaks protocol {p}; the warmup join needs {MIN_PROTOCOL} (Minecraft 1.20.5) or newer"
            ),
            JoinError::OnlineMode => f.write_str("the server is in online mode (it asked for encryption)"),
            JoinError::Kicked { stage, reason } => write!(f, "disconnected during {stage}: {reason}"),
            JoinError::Timeout(stage) => write!(f, "no progress within the deadline (during {stage})"),
            JoinError::Closed(stage) => write!(f, "the server closed the connection during {stage}"),
            JoinError::Protocol { stage, message } => write!(f, "protocol error during {stage}: {message}"),
            JoinError::Io { stage, error } => write!(f, "{error} (during {stage})"),
        }
    }
}

impl std::error::Error for JoinError {}

impl JoinError {
    /// Whether the server itself ended the connection before the player was in its world. It is then done with it:
    /// nothing was loaded for the player, and no connection is left half open.
    pub fn is_turned_away(&self) -> bool {
        use Stage::{Configuration, Login};
        use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
        match self {
            JoinError::Kicked { stage, .. } | JoinError::Closed(stage) => {
                matches!(stage, Login | Configuration)
            }
            JoinError::Io { stage, error } => {
                matches!(stage, Login | Configuration)
                    && matches!(error.kind(), BrokenPipe | ConnectionAborted | ConnectionReset)
            }
            _ => false,
        }
    }
}

/// What a join did; times are from the start of the connect.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinReport {
    pub protocol: i32,
    /// The player's UUID as the server assigned it (`LoginFinished`), lowercase hyphenated.
    pub uuid: String,
    pub name: String,
    pub login_ms: f64,
    pub configured_ms: f64,
    pub play_ms: f64,
    /// Until the end of its stay.
    pub total_ms: f64,
    /// Packets read in Play (the first one included), and how many were chunks.
    pub play_packets: u32,
    pub chunks: u32,
    pub play_bytes: u64,
}

/// MD5 (RFC 1321): Java's `UUID.nameUUIDFromBytes`, which offline UUIDs are made with.
pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15,
        21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i: i32| ((f64::from(i + 1)).sin().abs() * 4_294_967_296.0) as u32)
        .collect();
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    let mut h = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in msg.as_chunks::<64>().0 {
        let m: Vec<u32> = block
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 16];
    for (o, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        o.copy_from_slice(&w.to_le_bytes());
    }
    out
}

/// The UUID an offline-mode server gives `name`: version 3 of `OfflinePlayer:<name>`.
pub fn offline_uuid(name: &str) -> [u8; 16] {
    let mut h = md5(format!("OfflinePlayer:{name}").as_bytes());
    h[6] = (h[6] & 0x0f) | 0x30;
    h[8] = (h[8] & 0x3f) | 0x80;
    h
}

/// `8-4-4-4-12` lowercase hex.
pub fn uuid_string(u: &[u8; 16]) -> String {
    let hex = hex::encode(u);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// A string field at the front of `cur`, advancing it; `None` if it isn't one.
fn take_string<'a>(cur: &mut &'a [u8]) -> Option<&'a str> {
    let n = usize::try_from(read_varint(cur).ok()?).ok()?;
    let s = std::str::from_utf8(cur.get(..n)?).ok()?;
    *cur = &cur[n..];
    Some(s)
}

/// Whether a configuration packet's payload is `SelectKnownPacks`: a list of (namespace, id,
/// version) that names `minecraft:core` and nothing after it.
pub fn is_known_packs(payload: &[u8]) -> bool {
    let mut cur = payload;
    let Ok(n) = read_varint(&mut cur) else {
        return false;
    };
    if !(1..=64).contains(&n) {
        return false;
    }
    let mut core = false;
    for _ in 0..n {
        let (Some(ns), Some(id), Some(_)) = (
            take_string(&mut cur),
            take_string(&mut cur),
            take_string(&mut cur),
        ) else {
            return false;
        };
        core |= ns == "minecraft" && id == "core";
    }
    core && cur.is_empty()
}

/// The pack id of a configuration packet's payload if it is Add Resource Pack: a UUID, the
/// pack's URL, its SHA-1 (hex, or empty), `forced` and an optional prompt (NBT text).
pub fn resource_pack_id(payload: &[u8]) -> Option<[u8; 16]> {
    let (id, mut cur) = payload.split_first_chunk::<16>()?;
    let url = take_string(&mut cur)?;
    let sha1 = take_string(&mut cur)?;
    if !url.contains("://") || sha1.len() > 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match cur {
        [0 | 1, 0] => Some(*id),
        [0 | 1, 1, _, ..] => Some(*id),
        _ => None,
    }
}

/// What is told of a reason without a word in it.
const NO_REASON: &str = "no reason given";

/// The text of a disconnect reason: a JSON text component (login) or an NBT one
/// (configuration), reduced to its readable runs. Minecraft's own reasons are the key of a translation.
pub fn reason_text(payload: &[u8]) -> String {
    let mut cur = payload;
    if let Some(s) = take_string(&mut cur)
        && cur.is_empty()
    {
        let Ok(v) = serde_json::from_str(s) else {
            return s.to_owned();
        };
        let text = crate::mc::slp::flatten_text(&v);
        return if text.trim().is_empty() {
            translation(&v).unwrap_or(NO_REASON).to_owned()
        } else {
            text
        };
    }
    // An NBT string alone.
    if let [8, a, b, text @ ..] = payload
        && text.len() == usize::from(u16::from_be_bytes([*a, *b]))
        && !text.trim_ascii().is_empty()
    {
        return String::from_utf8_lossy(text).into_owned();
    }
    let runs: Vec<String> = payload
        .split(|b| !(0x20..0x7f).contains(b))
        .filter(|r| r.len() >= 3)
        .map(|r| String::from_utf8_lossy(r).into_owned())
        .filter(|r| r != "text" && r != "translate" && r != "extra")
        .collect();
    if runs.is_empty() {
        NO_REASON.to_owned()
    } else {
        runs.join(" ")
    }
}

/// The first key of a translation in a text component.
fn translation(v: &serde_json::Value) -> Option<&str> {
    match v {
        serde_json::Value::Array(all) => all.iter().find_map(translation),
        serde_json::Value::Object(o) => {
            let key = o.get("translate").and_then(serde_json::Value::as_str);
            key.or_else(|| o.get("extra").and_then(translation))
        }
        _ => None,
    }
}

/// Whether packets are compressed, with the size from which on they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    Off,
    /// `SetCompression` came. The next frame shows whether it is on.
    Announced(usize),
    /// It starts after `LoginAcknowledged`, if `LoginFinished` says so.
    AfterLogin(usize),
    On(usize),
}

/// A connection: framing (with compression once the server enables it) under one deadline.
struct Conn {
    s: TcpStream,
    until: Instant,
    compression: Compression,
    stage: Stage,
    read_bytes: u64,
}

fn io_error(stage: Stage, e: io::Error) -> JoinError {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => JoinError::Timeout(stage),
        _ => JoinError::Io { stage, error: e },
    }
}

impl Conn {
    fn err(&self, e: io::Error) -> JoinError {
        io_error(self.stage, e)
    }

    fn protocol(&self, message: impl Into<String>) -> JoinError {
        JoinError::Protocol {
            stage: self.stage,
            message: message.into(),
        }
    }

    fn left(&self) -> Result<Duration, JoinError> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(JoinError::Timeout(self.stage))
        } else {
            Ok(left)
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), JoinError> {
        let mut at = 0;
        while at < buf.len() {
            let left = self.left()?;
            self.s.set_read_timeout(Some(left)).map_err(|e| self.err(e))?;
            match self.s.read(&mut buf[at..]) {
                Ok(0) => return Err(JoinError::Closed(self.stage)),
                Ok(n) => at += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.err(e)),
            }
        }
        self.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn read_varint(&mut self) -> Result<i32, JoinError> {
        let mut bytes = Vec::with_capacity(5);
        loop {
            let mut b = [0u8; 1];
            self.read_exact(&mut b)?;
            bytes.push(b[0]);
            if b[0] & 0x80 == 0 || bytes.len() == 5 {
                break;
            }
        }
        read_varint(&mut &bytes[..]).map_err(|e| self.protocol(e.to_string()))
    }

    /// One packet: its id and payload.
    fn recv(&mut self) -> Result<(i32, Vec<u8>), JoinError> {
        let len = self.read_varint()?;
        let len = usize::try_from(len)
            .ok()
            .filter(|l| (1..=MAX_FRAME).contains(l))
            .ok_or_else(|| self.protocol(format!("frame length {len}")))?;
        let mut frame = vec![0u8; len];
        self.read_exact(&mut frame)?;
        if let Compression::Announced(t) = self.compression {
            self.compression = if self.is_plain_login(&frame) {
                Compression::AfterLogin(t)
            } else {
                Compression::On(t)
            };
        }
        let body = match self.compression {
            Compression::On(_) => self.unpacked(&frame)?,
            _ => frame,
        };
        let mut cur = &body[..];
        let id = read_varint(&mut cur).map_err(|e| self.protocol(e.to_string()))?;
        Ok((id, cur.to_vec()))
    }

    /// The packet in a compressed connection's frame: its size and the packet deflated, or 0 and the packet as it is.
    fn unpacked(&self, frame: &[u8]) -> Result<Vec<u8>, JoinError> {
        let mut cur = frame;
        let size = read_varint(&mut cur).map_err(|e| self.protocol(e.to_string()))?;
        let size = usize::try_from(size)
            .ok()
            .filter(|s| *s <= MAX_INFLATED)
            .ok_or_else(|| self.protocol(format!("inflated size {size}")))?;
        if size == 0 {
            return Ok(cur.to_vec());
        }
        let mut out = Vec::with_capacity(size);
        flate2::read::ZlibDecoder::new(cur)
            .take(size as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| self.protocol(format!("bad compressed packet: {e}")))?;
        if out.len() != size {
            return Err(self.protocol(format!(
                "compressed packet inflates to {} bytes, not {size}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Whether the frame after `SetCompression` is a login packet as it is. A compressed connection's begins with a
    /// size: as small as a login packet's id is none that inflates to it, and after a 0 comes another id, not the
    /// text that `Disconnect` has.
    fn is_plain_login(&self, frame: &[u8]) -> bool {
        let mut cur = frame;
        match read_varint(&mut cur) {
            Ok(L_DISCONNECT) => {
                take_string(&mut cur).is_some_and(|s| s.starts_with(['{', '"', '['])) && cur.is_empty()
            }
            Ok(1..=L_LAST) => self.unpacked(frame).is_err(),
            _ => false,
        }
    }

    fn send(&mut self, id: i32, payload: &[u8]) -> Result<(), JoinError> {
        let mut body = Vec::with_capacity(payload.len() + 5);
        write_varint(&mut body, id);
        body.extend_from_slice(payload);
        let body = match self.compression {
            Compression::On(t) if body.len() < t => {
                let mut b = vec![0];
                b.extend(body);
                b
            }
            Compression::On(_) => {
                let mut b = Vec::new();
                write_varint(&mut b, body.len() as i32);
                let mut z = flate2::write::ZlibEncoder::new(b, flate2::Compression::fast());
                z.write_all(&body).expect("writing to a Vec never fails");
                z.finish().expect("writing to a Vec never fails")
            }
            _ => body,
        };
        let mut out = Vec::with_capacity(body.len() + 5);
        write_varint(&mut out, body.len() as i32);
        out.extend(body);
        // Each write gets only what is left of the deadline, so a server that drains slowly
        // can't stretch one send past it.
        let mut at = 0;
        while at < out.len() {
            let left = self.left()?;
            self.s.set_write_timeout(Some(left)).map_err(|e| self.err(e))?;
            match self.s.write(&out[at..]) {
                Ok(0) => return Err(JoinError::Closed(self.stage)),
                Ok(n) => at += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.err(e)),
            }
        }
        Ok(())
    }
}

/// Joins `addr` as `name` (offline) speaking `protocol`, stays in Play for the `dwell`, does
/// `before_leaving` while the player is still there, and closes. `timeout` bounds everything but the
/// dwell's own reads, which end it early instead, and `before_leaving`.
pub fn join(
    addr: SocketAddr,
    protocol: i32,
    name: &str,
    timeout: Duration,
    dwell: Dwell,
    before_leaving: impl FnOnce(),
) -> Result<JoinReport, JoinError> {
    if protocol < MIN_PROTOCOL {
        return Err(JoinError::Unsupported(protocol));
    }
    let t0 = Instant::now();
    let until = t0 + timeout;
    let ms = || crate::boot::ms(t0.elapsed());
    let s = TcpStream::connect_timeout(&addr, timeout).map_err(|e| io_error(Stage::Connect, e))?;
    let _ = s.set_nodelay(true);
    let mut c = Conn {
        s,
        until,
        compression: Compression::Off,
        stage: Stage::Login,
        read_bytes: 0,
    };

    // Login.
    c.send(
        0x00,
        &handshake_payload(protocol, &addr.ip().to_string(), addr.port(), LOGIN),
    )?;
    let mut hello = Vec::new();
    write_string(&mut hello, name);
    hello.extend_from_slice(&offline_uuid(name));
    c.send(LS_HELLO, &hello)?;
    let uuid = loop {
        let (id, p) = c.recv()?;
        match id {
            L_COMPRESSION => {
                let t = read_varint(&mut &p[..]).map_err(|e| c.protocol(e.to_string()))?;
                // A negative threshold turns compression off again.
                c.compression = usize::try_from(t).map_or(Compression::Off, Compression::Announced);
            }
            L_FINISHED => {
                let u: [u8; 16] = p
                    .get(..16)
                    .and_then(|u| u.try_into().ok())
                    .ok_or_else(|| c.protocol("LoginFinished without a UUID"))?;
                c.send(LS_ACKNOWLEDGED, &[])?;
                if let Compression::AfterLogin(t) = c.compression
                    && p.last().is_some_and(|flags| flags & WITH_COMPRESSION != 0)
                {
                    c.compression = Compression::On(t);
                }
                break uuid_string(&u);
            }
            L_DISCONNECT => {
                return Err(JoinError::Kicked {
                    stage: Stage::Login,
                    reason: reason_text(&p),
                });
            }
            L_HELLO => return Err(JoinError::OnlineMode),
            L_CUSTOM_QUERY => {
                let mut cur = &p[..];
                let msg = read_varint(&mut cur).map_err(|e| c.protocol(e.to_string()))?;
                let mut a = Vec::new();
                write_varint(&mut a, msg);
                a.push(0); // no answer: "not understood"
                c.send(LS_CUSTOM_QUERY_ANSWER, &a)?;
            }
            L_COOKIE_REQUEST => c.send(LS_COOKIE_RESPONSE, &cookie_answer(&c, &p)?)?,
            other => return Err(c.protocol(format!("unexpected login packet 0x{other:02x}"))),
        }
    };
    let login_ms = ms();

    // Configuration.
    c.stage = Stage::Configuration;
    loop {
        let (id, p) = c.recv()?;
        match id {
            C_FINISH => {
                c.send(CS_FINISH, &[])?;
                break;
            }
            C_KEEP_ALIVE => c.send(CS_KEEP_ALIVE, &p)?,
            C_PING => c.send(CS_PONG, &p)?,
            C_COOKIE_REQUEST => c.send(CS_COOKIE_RESPONSE, &cookie_answer(&c, &p)?)?,
            C_DISCONNECT => {
                return Err(JoinError::Kicked {
                    stage: Stage::Configuration,
                    reason: reason_text(&p),
                });
            }
            _ if is_code_of_conduct(id, &p) => c.send(CS_ACCEPT_CODE_OF_CONDUCT, &[])?,
            _ if is_known_packs(&p) => c.send(CS_KNOWN_PACKS, &p)?,
            _ => {
                // The server waits for a final answer to its resource pack before it finishes
                // configuration (and kicks a player who declines a required one).
                if let Some(pack) = resource_pack_id(&p) {
                    let mut a = pack.to_vec();
                    write_varint(&mut a, 0); // successfully loaded
                    c.send(CS_RESOURCE_PACK, &a)?;
                }
            }
        }
    }
    let configured_ms = ms();

    // Play: the first packet is the join; then whatever comes within the dwell.
    c.stage = Stage::Play;
    c.recv()?;
    let play_ms = ms();
    let played_from = c.read_bytes;
    let (mut play_packets, mut chunks) = (1, 0);
    let start = Instant::now();
    c.until = start + dwell.with(chunks);
    // The dwell is over, or the server let go (or garbled): either way the join happened.
    while let Ok((_, p)) = c.recv() {
        play_packets += 1;
        if is_chunk(&p) {
            chunks += 1;
            c.until = start + dwell.with(chunks);
        }
    }
    let play_bytes = c.read_bytes - played_from;
    let total_ms = ms();
    before_leaving();
    drop(c);
    Ok(JoinReport {
        protocol,
        uuid,
        name: name.to_owned(),
        login_ms,
        configured_ms,
        play_ms,
        total_ms,
        play_packets,
        chunks,
        play_bytes,
    })
}

/// Whether a Play packet looks like a chunk (its id differs between versions): its x and z, two plain ints
/// far smaller than such an int can be, and more than half a kilobyte in all, which even an empty one's
/// heightmaps take. Hardly another packet of a join does, and one or two more don't matter.
fn is_chunk(p: &[u8]) -> bool {
    let near = |b: &[u8]| {
        let at = i32::from_be_bytes(b.try_into().expect("four bytes"));
        // The world border's.
        at.unsigned_abs() <= 30_000_000 / 16
    };
    p.len() > 512 && near(&p[..4]) && near(&p[4..8])
}

/// A cookie request's answer: the same key, no payload.
fn cookie_answer(c: &Conn, request: &[u8]) -> Result<Vec<u8>, JoinError> {
    let mut cur = request;
    let key = take_string(&mut cur).ok_or_else(|| c.protocol("a cookie request without a key"))?;
    let mut a = Vec::new();
    write_string(&mut a, key);
    a.push(0);
    Ok(a)
}

#[cfg(test)]
pub(crate) mod tests;
