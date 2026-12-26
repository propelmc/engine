//! Minecraft Server List Ping: handshake (next state = status) → status request → status JSON →
//! ping → pong. This is readiness for every Propel instance (spec §6.4 step 6): a server that
//! answers a real SLP is serving the game protocol, not merely listening.
//!
//! Framing: each packet is `VarInt length ‖ VarInt packet id ‖ payload`. VarInts are 7-bit
//! little-endian groups, at most 5 bytes for an `i32`. Strings are `VarInt byte length ‖ UTF-8`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Protocol version in the handshake: `-1` is the convention for "pinging to find the version";
/// servers answer status regardless.
pub const PING_PROTOCOL: i32 = -1;
/// Largest status response accepted (a favicon is a base64 PNG; vanilla caps strings at 32 KiB
/// chars, i.e. ≤ 128 KiB of UTF-8).
pub const MAX_PACKET: usize = 256 << 10;

#[derive(Debug)]
pub enum SlpError {
    Io(io::Error),
    Protocol(String),
}

impl fmt::Display for SlpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlpError::Io(e) => write!(f, "{e}"),
            SlpError::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for SlpError {}

impl From<io::Error> for SlpError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            SlpError::Protocol("connection closed mid-packet".into())
        } else {
            SlpError::Io(e)
        }
    }
}

fn proto<T>(m: impl Into<String>) -> Result<T, SlpError> {
    Err(SlpError::Protocol(m.into()))
}

pub fn write_varint(out: &mut Vec<u8>, v: i32) {
    let mut u = v as u32;
    loop {
        let b = (u & 0x7f) as u8;
        u >>= 7;
        if u == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn read_varint(r: &mut impl Read) -> Result<i32, SlpError> {
    let mut v: u32 = 0;
    for i in 0..5 {
        let mut b = [0u8; 1];
        r.read_exact(&mut b)?;
        if i == 4 && b[0] & 0xf0 != 0 {
            return proto("VarInt overflows 32 bits");
        }
        v |= u32::from(b[0] & 0x7f) << (7 * i);
        if b[0] & 0x80 == 0 {
            return Ok(v as i32);
        }
    }
    proto("VarInt longer than 5 bytes")
}

pub(crate) fn write_string(out: &mut Vec<u8>, s: &str) {
    write_varint(out, s.len() as i32);
    out.extend_from_slice(s.as_bytes());
}

pub(crate) fn frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut body, id);
    body.extend_from_slice(payload);
    let mut out = Vec::with_capacity(body.len() + 5);
    write_varint(&mut out, body.len() as i32);
    out.extend(body);
    out
}

/// The Handshake packet's (id 0) payload: the protocol, the address the client dialled and the
/// state it continues in (1 status, 2 login).
pub(crate) fn handshake_payload(protocol: i32, host: &str, port: u16, next_state: i32) -> Vec<u8> {
    let mut hs = Vec::new();
    write_varint(&mut hs, protocol);
    write_string(&mut hs, host);
    hs.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut hs, next_state);
    hs
}

/// Handshake (id 0) with next state 1 (status), followed by the empty status request (id 0).
pub fn handshake_and_status_request(host: &str, port: u16) -> Vec<u8> {
    status_request_of(PING_PROTOCOL, host, port)
}

/// [`handshake_and_status_request`] of a client that speaks `protocol`.
fn status_request_of(protocol: i32, host: &str, port: u16) -> Vec<u8> {
    let mut out = frame(0, &handshake_payload(protocol, host, port, 1));
    out.extend(frame(0, &[]));
    out
}

pub fn ping_request(token: i64) -> Vec<u8> {
    frame(1, &token.to_be_bytes())
}

/// Reads one packet: its id and payload.
pub fn read_packet(r: &mut impl Read) -> Result<(i32, Vec<u8>), SlpError> {
    let len = read_varint(r)?;
    if len < 1 || len as usize > MAX_PACKET {
        return proto(format!("packet length {len}"));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    let mut cur = &body[..];
    let id = read_varint(&mut cur)?;
    let id_len = body.len() - cur.len();
    body.drain(..id_len);
    Ok((id, body))
}

/// The status JSON from a status response payload (`String`).
pub fn decode_status(payload: &[u8]) -> Result<Value, SlpError> {
    let mut cur = payload;
    let n = read_varint(&mut cur)?;
    if n < 0 || n as usize != cur.len() {
        return proto(format!(
            "status string length {n}, payload has {} bytes",
            cur.len()
        ));
    }
    let text = std::str::from_utf8(cur).map_err(|_| SlpError::Protocol("status JSON is not UTF-8".into()))?;
    serde_json::from_str(text).map_err(|e| SlpError::Protocol(format!("status JSON: {e}")))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlpVersion {
    pub name: String,
    pub protocol: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlpPlayers {
    pub max: i64,
    pub online: i64,
}

/// `propel-engine ping`'s result: `{version, protocol, players, latency_ms}` (spec §5.1) plus the
/// server's MOTD and how long the whole exchange took.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlpResult {
    pub address: String,
    pub version: String,
    pub protocol: i64,
    /// `None` when the server hides its player counts (the field is optional in the protocol).
    pub players: Option<SlpPlayers>,
    /// The MOTD as plain text (a chat component's `text`/`extra` flattened).
    pub motd: String,
    /// Ping → pong round trip.
    pub latency_ms: f64,
    /// Connect → pong.
    pub total_ms: f64,
}

/// A chat component (string, object with `text`/`extra`, or array) flattened to plain text.
pub fn flatten_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(flatten_text).collect(),
        Value::Object(o) => {
            let mut s = o.get("text").map(flatten_text).unwrap_or_default();
            if let Some(extra) = o.get("extra") {
                s.push_str(&flatten_text(extra));
            }
            s
        }
        _ => String::new(),
    }
}

/// The fields `propel-engine ping` reports, from a status JSON. `version` is required; `players`
/// may be absent, but is checked when present.
pub fn summarize(status: &Value) -> Result<(SlpVersion, Option<SlpPlayers>, String), SlpError> {
    let version: SlpVersion = serde_json::from_value(status.get("version").cloned().unwrap_or(Value::Null))
        .map_err(|e| SlpError::Protocol(format!("status.version: {e}")))?;
    let players = status
        .get("players")
        .filter(|p| !p.is_null())
        .map(|p| serde_json::from_value::<SlpPlayers>(p.clone()))
        .transpose()
        .map_err(|e| SlpError::Protocol(format!("status.players: {e}")))?;
    let motd = status.get("description").map(flatten_text).unwrap_or_default();
    Ok((version, players, motd))
}

/// Runs the whole exchange: requests go to `w`, replies come from `r` (the same connection).
pub fn exchange(
    r: &mut impl Read,
    w: &mut impl Write,
    host: &str,
    port: u16,
) -> Result<(Value, Duration), SlpError> {
    w.write_all(&handshake_and_status_request(host, port))?;
    let (id, payload) = read_packet(r)?;
    if id != 0 {
        return proto(format!("expected status response (0x00), got 0x{id:02x}"));
    }
    let status = decode_status(&payload)?;
    let token = 0x5052_4f50_454c_0001_i64; // "PROPEL" + 1
    let t = Instant::now();
    w.write_all(&ping_request(token))?;
    let (id, payload) = read_packet(r)?;
    let rtt = t.elapsed();
    if id != 1 || payload.len() != 8 {
        return proto(format!(
            "expected pong (0x01, 8 bytes), got 0x{id:02x} with {} bytes",
            payload.len()
        ));
    }
    if i64::from_be_bytes(payload.try_into().expect("8 bytes")) != token {
        return proto("pong echoed the wrong token");
    }
    Ok((status, rtt))
}

/// A connection whose every read and write shares one deadline, so a server that dribbles
/// bytes can't stretch the exchange past it (a socket timeout alone bounds each call).
struct Deadline<'a> {
    s: &'a TcpStream,
    until: Instant,
}

impl Deadline<'_> {
    fn left(&self) -> io::Result<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the ping's deadline passed",
            ))
        } else {
            Ok(left)
        }
    }
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.s.set_read_timeout(Some(self.left()?))?;
        (&mut &*self.s).read(buf)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.s.set_write_timeout(Some(self.left()?))?;
        (&mut &*self.s).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How long a server gets to answer one status ping, wherever it has to: a loaded one may take a while,
/// and one that is saved because it answered within this has to count as awake again by it.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// Pings `addr`; `timeout` bounds the whole exchange (connect and both round trips).
pub fn ping(addr: SocketAddr, timeout: Duration) -> Result<SlpResult, SlpError> {
    ping_with(addr, timeout, timeout)
}

/// [`ping`] with its own connect timeout: a readiness poll gives up on a connect quickly (a
/// restoring guest either accepts at once or not yet) but gives a connected server the whole
/// `timeout` to answer.
pub fn ping_with(
    addr: SocketAddr,
    connect_timeout: Duration,
    timeout: Duration,
) -> Result<SlpResult, SlpError> {
    let t0 = Instant::now();
    let until = t0 + timeout.max(connect_timeout);
    let s = TcpStream::connect_timeout(&addr, connect_timeout.min(timeout))?;
    s.set_nodelay(true)?;
    let mut r = BufReader::new(Deadline { s: &s, until });
    let mut w = Deadline { s: &s, until };
    let (status, rtt) = exchange(&mut r, &mut w, &addr.ip().to_string(), addr.port())?;
    let (version, players, motd) = summarize(&status)?;
    Ok(SlpResult {
        address: addr.to_string(),
        version: version.name,
        protocol: version.protocol,
        players,
        motd,
        latency_ms: rtt.as_secs_f64() * 1e3,
        total_ms: t0.elapsed().as_secs_f64() * 1e3,
    })
}

/// The status JSON `addr` answers with, raw (favicon and player sample included), within
/// `timeout` overall: what a wake-on-join gateway serves while the server sleeps.
pub fn status_json(addr: SocketAddr, timeout: Duration) -> Result<Value, SlpError> {
    let until = Instant::now() + timeout;
    let s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_nodelay(true)?;
    let mut r = BufReader::new(Deadline { s: &s, until });
    let mut w = Deadline { s: &s, until };
    let (status, _) = exchange(&mut r, &mut w, &addr.ip().to_string(), addr.port())?;
    summarize(&status)?;
    Ok(status)
}

/// The protocol that the server at `addr` offers a client of `protocol`: that one if it lets it in (a proxy
/// does, and a server with a plugin for other versions), else its own.
pub fn protocol_for(addr: SocketAddr, protocol: i32, timeout: Duration) -> Result<i64, SlpError> {
    let until = Instant::now() + timeout;
    let s = TcpStream::connect_timeout(&addr, timeout)?;
    s.set_nodelay(true)?;
    Deadline { s: &s, until }.write_all(&status_request_of(protocol, &addr.ip().to_string(), addr.port()))?;
    let (id, payload) = read_packet(&mut BufReader::new(Deadline { s: &s, until }))?;
    if id != 0 {
        return proto(format!("expected status response (0x00), got 0x{id:02x}"));
    }
    Ok(summarize(&decode_status(&payload)?)?.0.protocol)
}

/// Pings each address in turn until one answers (a name may resolve to an IPv6 address the
/// server doesn't listen on before the IPv4 one it does); `timeout` bounds the whole attempt.
/// The error is the last address's.
pub fn ping_any(addrs: &[SocketAddr], timeout: Duration) -> Result<SlpResult, SlpError> {
    let until = Instant::now() + timeout;
    let mut last = SlpError::Protocol("no address to ping".into());
    for &a in addrs {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match ping(a, left) {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Whether `target` names an address (an IP, `[IPv6]`, or `HOST:PORT`) rather than an instance.
pub fn is_address(target: &str) -> bool {
    target.parse::<IpAddr>().is_ok() || target.starts_with('[') || target.rsplit_once(':').is_some()
}

/// Every address of `IP`, `[IPv6]`, `IP:PORT`, `[IPv6]:PORT` or `HOST:PORT` (the game port
/// 25565 when none is given). A bare `HOST` is not an address: it names an instance.
pub fn resolve(target: &str) -> Result<Vec<SocketAddr>, String> {
    let game = propel_proto::guest::GAME_PORT;
    if let Ok(a) = target.parse::<SocketAddr>() {
        return Ok(vec![a]);
    }
    let bare = target
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(target);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, game)]);
    }
    match target.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => {}
        _ => return Err(format!("{target:?}: expected IP, IP:PORT or HOST:PORT")),
    }
    let addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .map_err(|e| format!("{target:?}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("{target:?} resolved to no address"));
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests;
