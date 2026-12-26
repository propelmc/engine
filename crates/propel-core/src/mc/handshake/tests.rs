use super::wire::*;
use super::*;
use crate::mc::slp::write_varint;
use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpListener;

/// A scripted reader: each read returns the next chunk (or error); then EOF.
struct Script {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    timeouts: Vec<Option<Duration>>,
    fail_timeout: bool,
}

impl Script {
    fn new(chunks: Vec<io::Result<Vec<u8>>>) -> Script {
        Script {
            chunks: chunks.into(),
            timeouts: Vec::new(),
            fail_timeout: false,
        }
    }

    /// The bytes one per read.
    fn bytewise(bytes: &[u8]) -> Script {
        Script::new(bytes.iter().map(|b| Ok(vec![*b])).collect())
    }
}

impl Read for Script {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.chunks.pop_front() {
            None => Ok(0),
            Some(Err(e)) => Err(e),
            Some(Ok(mut v)) => {
                if v.len() > buf.len() {
                    let rest = v.split_off(buf.len());
                    self.chunks.push_front(Ok(rest));
                }
                buf[..v.len()].copy_from_slice(&v);
                Ok(v.len())
            }
        }
    }
}

impl TimedRead for Script {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        self.timeouts.push(t);
        if self.fail_timeout {
            return Err(io::Error::other("setsockopt"));
        }
        Ok(())
    }
}

fn sniff_all(bytes: &[u8]) -> Result<Prefix, SniffError> {
    sniff(&mut Script::new(vec![Ok(bytes.to_vec())]), SNIFF_TIMEOUT)
}

fn malformed(bytes: &[u8]) -> String {
    match sniff_all(bytes) {
        Err(SniffError::Malformed(m)) => m,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_login_is_sniffed_and_replayed_unchanged() {
    let bytes = login(777, "localhost", 25565, 2, "Steve");
    let p = sniff_all(&bytes).unwrap();
    assert_eq!(p.bytes, bytes);
    let Sniffed::Login { handshake, name } = &p.sniffed else {
        panic!("{p:?}")
    };
    assert_eq!(name, "Steve");
    assert_eq!(handshake.protocol, 777);
    assert_eq!(handshake.address, "localhost");
    assert_eq!(handshake.port, 25565);
    assert_eq!(handshake.intent, Intent::Login);
    assert_eq!(p.login_intent(), bytes, "a login is replayed as read");
}

#[test]
fn a_transfer_is_rewritten_to_a_login_by_one_byte() {
    let bytes = login(777, "play.example.com", 25600, 3, "Alex");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.intent, Intent::Transfer);
    assert_eq!(p.bytes, bytes, "the prefix itself stays as read");
    let rewritten = p.login_intent();
    assert_eq!(rewritten.len(), bytes.len());
    let diff: Vec<usize> = (0..bytes.len()).filter(|&i| bytes[i] != rewritten[i]).collect();
    assert_eq!(diff, [handshake.state_at]);
    assert_eq!((bytes[diff[0]], rewritten[diff[0]]), (3, 2));
    // What the guest sees is an ordinary login of the same player.
    let again = sniff_all(&rewritten).unwrap();
    let Sniffed::Login { handshake, name } = again.sniffed else {
        panic!()
    };
    assert_eq!((handshake.intent, name.as_str()), (Intent::Login, "Alex"));
    assert_eq!(handshake.state_at, p_state(&p));
}

fn p_state(p: &Prefix) -> usize {
    match &p.sniffed {
        Sniffed::Login { handshake, .. } | Sniffed::Status(handshake) => handshake.state_at,
        Sniffed::Legacy => unreachable!(),
    }
}

#[test]
fn multi_byte_varints_and_long_packets_parse() {
    // 300 characters of address: a 2-byte string length and a 2-byte packet length.
    let host = format!("{}.example.com", "a".repeat(287));
    let bytes = login(1_000_000, &host, 1, 3, "x");
    assert!(bytes[0] & 0x80 != 0, "a 2-byte packet length");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.protocol, 1_000_000);
    assert_eq!(handshake.address, host);
    assert_eq!(p.login_intent()[handshake.state_at], 2);
    // A negative protocol (`-1`, the SLP convention) is a 5-byte VarInt.
    let p = sniff_all(&handshake_bytes_status(-1)).unwrap();
    assert!(matches!(p.sniffed, Sniffed::Status(ref h) if h.protocol == -1));
}

fn handshake_bytes_status(protocol: i32) -> Vec<u8> {
    handshake(protocol, b"localhost", 25565, 1)
}

#[test]
fn one_byte_reads_reassemble_and_nothing_past_the_prefix_is_needed() {
    let bytes = login(777, "localhost", 25565, 3, "Notch");
    let mut s = Script::bytewise(&bytes);
    let p = sniff(&mut s, SNIFF_TIMEOUT).unwrap();
    assert_eq!(p.bytes, bytes);
    assert!(s.chunks.is_empty());
    // One timeout per read, then cleared.
    assert_eq!(s.timeouts.len(), bytes.len() + 1);
    assert_eq!(s.timeouts.last(), Some(&None));
    assert!(s.timeouts[..bytes.len()].iter().all(Option::is_some));
}

#[test]
fn bytes_read_past_the_prefix_are_kept_for_the_replay() {
    let mut bytes = handshake_bytes_status(777);
    bytes.extend(frame(0, &[])); // the status request, in the same segment
    let p = sniff_all(&bytes).unwrap();
    assert_eq!(p.bytes, bytes);
    assert_eq!(p.login_intent(), bytes, "status is never rewritten");
    let Sniffed::Status(h) = p.sniffed else { panic!() };
    assert_eq!(h.intent, Intent::Status);
}

#[test]
fn forge_and_proxy_suffixes_reach_the_guest_and_drop_from_the_transfer_host() {
    let raw = "mc.example.com\0FML3\0";
    let bytes = login(777, raw, 25565, 2, "Steve");
    let p = sniff_all(&bytes).unwrap();
    let Sniffed::Login { handshake, .. } = &p.sniffed else {
        panic!()
    };
    assert_eq!(handshake.address, raw);
    assert_eq!(p.login_intent(), bytes);
    assert_eq!(transfer_host(raw).as_deref(), Some("mc.example.com"));
    assert_eq!(
        transfer_host("10.0.0.5\x00203.0.113.9\x00uuid\x00[]").as_deref(),
        Some("10.0.0.5")
    );
    assert_eq!(
        transfer_host("mc.example.com.\0FML2\0").as_deref(),
        Some("mc.example.com")
    );
    // Since 26.4: where a DNS record led elsewhere, and with a server's connection id.
    for raw in [
        "mc.example.com?_o=example.com:25565",
        "mc.example.com.?_id=a%20b&_o=x:1",
    ] {
        assert_eq!(transfer_host(raw).as_deref(), Some("mc.example.com"), "{raw}");
        let bytes = login(779, raw, 25565, 2, "Steve");
        assert_eq!(
            sniff_all(&bytes).unwrap().login_intent(),
            bytes,
            "the server gets it whole"
        );
    }
    assert_eq!(transfer_host("[::1]?_o=x:1").as_deref(), Some("\"::1\""));
    assert_eq!(transfer_host("?_o=x:1"), None);
}

#[test]
fn a_legacy_ping_passes_through() {
    let p = sniff_all(&[0xFE, 0x01, 0xFA]).unwrap();
    assert_eq!(p.sniffed, Sniffed::Legacy);
    assert_eq!(p.bytes, [0xFE, 0x01, 0xFA]);
    assert_eq!(p.login_intent(), p.bytes);
    // 1.4–1.5 send `FE 01`, older clients `FE` alone; both are legacy whatever follows.
    for b in [&[0xFE][..], &[0xFE, 0x01]] {
        assert_eq!(sniff_all(b).unwrap().sniffed, Sniffed::Legacy, "{b:x?}");
    }
}

#[test]
fn a_handshake_whose_length_starts_with_0xfe_is_no_legacy_ping() {
    // Lengths 254 (`FE 01`, then not `FA`) and 382 (`FE 02`): long hosts, Forge, Bungee.
    for host_len in [246, 374] {
        let host = "a".repeat(host_len);
        let bytes = login(777, &host, 25565, 3, "Steve");
        assert_eq!(bytes[0], 0xFE, "{host_len}");
        let p = sniff_all(&bytes).unwrap();
        let Sniffed::Login { handshake, name } = &p.sniffed else {
            panic!("{:?}", p.sniffed)
        };
        assert_eq!((handshake.address.len(), name.as_str()), (host_len, "Steve"));
        assert_eq!(p.login_intent(), login(777, &host, 25565, 2, "Steve"));
    }
}

#[test]
fn oversized_prefixes_are_refused() {
    // A length beyond the budget: refused before any body arrives.
    let mut b = Vec::new();
    write_varint(&mut b, MAX_PREFIX as i32 + 1);
    assert!(malformed(&b).contains("packet length"));
    // A length within it, but a body that never completes in MAX_PREFIX bytes.
    let mut b = Vec::new();
    write_varint(&mut b, MAX_PREFIX as i32);
    b.resize(MAX_PREFIX + 100, 0);
    let mut s = Script::new(vec![Ok(b)]);
    let t = Instant::now();
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::TooLong)));
    assert!(t.elapsed() < Duration::from_secs(1), "not at the deadline");
    assert!(!s.chunks.is_empty(), "never reads past the budget");
    // A login whose Login Start overflows the budget after a valid handshake.
    let mut b = handshake(777, b"localhost", 25565, 2);
    write_varint(&mut b, MAX_PREFIX as i32);
    b.resize(MAX_PREFIX, 0);
    assert!(matches!(sniff_all(&b), Err(SniffError::TooLong)));
}

#[test]
fn malformed_prefixes_are_refused_at_once() {
    let t = Instant::now();
    assert!(malformed(&[0x00]).contains("packet length 0"));
    assert!(malformed(&frame(0x01, &[])).contains("not a handshake"));
    assert!(malformed(&handshake(777, b"h", 1, 4)).contains("next state 4"));
    assert!(malformed(&handshake(777, b"h", 1, 0)).contains("next state 0"));
    // A complete packet whose body is short is truncated, not incomplete.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    assert!(malformed(&frame(0, &p)).contains("handshake is truncated"));
    assert!(malformed(&frame(0, &[])).contains("handshake is truncated"));
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    string(&mut p, b"h");
    assert!(
        malformed(&frame(0, &p)).contains("handshake is truncated"),
        "no port"
    );
    p.extend_from_slice(&1u16.to_be_bytes());
    assert!(
        malformed(&frame(0, &p)).contains("handshake is truncated"),
        "no next state"
    );
    // An overlong next state (3 as `83 00`): rewriting its first byte would leave the second.
    let mut overlong = p.clone();
    overlong.extend_from_slice(&[0x83, 0x00]);
    assert!(malformed(&frame(0, &overlong)).contains("next state is not one byte"));
    // Bytes after next_state inside the handshake.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    string(&mut p, b"h");
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[2, 0]);
    assert!(malformed(&frame(0, &p)).contains("trailing bytes"));
    // A negative string length.
    let mut p = Vec::new();
    write_varint(&mut p, 777);
    write_varint(&mut p, -1);
    assert!(malformed(&frame(0, &p)).contains("server address length -1"));
    // VarInts: a 5th byte with bits past 32 (or a continuation) in the length, then the id.
    assert!(malformed(&[0x80, 0x80, 0x80, 0x80, 0x10]).contains("longer than 32 bits"));
    assert!(malformed(&[0x80, 0x80, 0x80, 0x80, 0x80]).contains("longer than 32 bits"));
    assert!(malformed(&[5, 0xff, 0xff, 0xff, 0xff, 0x7f]).contains("longer than 32 bits"));
    // Login Start: a bad length, another packet, a name over 16 characters' worth, truncated.
    let mut b = handshake(777, b"h", 1, 3);
    b.push(0);
    assert!(malformed(&b).contains("packet length 0"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0x02, &[]));
    assert!(malformed(&b).contains("not Login Start"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(login_start(&[b'a'; 65]));
    assert!(malformed(&b).contains("player name length 65"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0, &[5, b'a']));
    assert!(malformed(&b).contains("Login Start is truncated"));
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(frame(0, &[0x80]));
    assert!(
        malformed(&b).contains("Login Start is truncated"),
        "a cut name length"
    );
    // At once: well inside the sniff deadline (2 s), never waiting for more.
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
}

#[test]
fn a_lossy_name_is_kept_but_not_transferable() {
    let mut b = handshake(777, b"h", 1, 2);
    b.extend(login_start(&[0xff, b'a']));
    let p = sniff_all(&b).unwrap();
    let Sniffed::Login { name, .. } = p.sniffed else {
        panic!()
    };
    assert_eq!(name, "\u{fffd}a");
    assert!(safe_player(&name).is_none());
}

#[test]
fn a_client_that_closes_or_fails_mid_prefix_is_refused() {
    let bytes = login(777, "h", 1, 2, "Steve");
    let mut s = Script::new(vec![Ok(bytes[..5].to_vec())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Closed)));
    assert!(matches!(sniff_all(&[]), Err(SniffError::Closed)));
    let mut s = Script::new(vec![Err(io::ErrorKind::Interrupted.into()), Ok(bytes.clone())]);
    assert!(sniff(&mut s, SNIFF_TIMEOUT).is_ok(), "EINTR is retried");
    let mut s = Script::new(vec![Err(io::ErrorKind::ConnectionReset.into())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Io(_))));
    let mut s = Script::new(vec![Err(io::ErrorKind::WouldBlock.into())]);
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Timeout)));
    let mut s = Script::new(vec![Ok(bytes)]);
    s.fail_timeout = true;
    assert!(matches!(sniff(&mut s, SNIFF_TIMEOUT), Err(SniffError::Io(_))));
    assert!(matches!(
        sniff(&mut Script::new(vec![]), Duration::ZERO),
        Err(SniffError::Timeout)
    ));
}

/// A connected socket pair: (the client's end, the sniffer's end).
fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (c, l.accept().unwrap().0)
}

#[test]
fn a_silent_or_trickling_client_is_dropped_at_the_one_deadline() {
    let (_c, mut s) = pair();
    let t = Instant::now();
    assert!(matches!(
        sniff(&mut s, Duration::from_millis(150)),
        Err(SniffError::Timeout)
    ));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(140) && e < Duration::from_secs(1),
        "{e:?}"
    );
    assert_eq!(s.read_timeout().unwrap(), None, "the timeout is cleared");

    // Slowloris: a byte every 40 ms never extends the overall deadline.
    let (mut c, s) = pair();
    let bytes = login(777, "localhost", 25565, 2, "Steve");
    let trickle = std::thread::spawn(move || {
        for b in bytes {
            if c.write_all(&[b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    });
    let t = Instant::now();
    let mut r = &s;
    assert!(matches!(
        sniff(&mut r, Duration::from_millis(300)),
        Err(SniffError::Timeout)
    ));
    let e = t.elapsed();
    assert!(
        e >= Duration::from_millis(290) && e < Duration::from_secs(1),
        "{e:?}"
    );
    drop(s);
    trickle.join().unwrap();
}

#[test]
fn a_socket_prefix_sniffs() {
    let (mut c, mut s) = pair();
    let bytes = login(777, "localhost", 25565, 3, "Steve");
    c.write_all(&bytes).unwrap();
    let p = sniff(&mut s, SNIFF_TIMEOUT).unwrap();
    assert_eq!(p.bytes, bytes);
}

#[test]
fn errors_say_what_happened() {
    assert!(
        SniffError::Malformed("x".into())
            .to_string()
            .contains("not a Minecraft handshake: x")
    );
    assert!(SniffError::TooLong.to_string().contains("2048 bytes"));
    assert!(SniffError::Timeout.to_string().contains("in time"));
    assert!(SniffError::Closed.to_string().contains("closed"));
    assert_eq!(SniffError::Io(io::Error::other("boom")).to_string(), "boom");
    let e: SniffError = Need::More.into();
    assert!(e.to_string().contains("truncated"));
}

#[test]
fn transfer_hosts_are_plain_tokens_or_refused() {
    assert_eq!(transfer_host("localhost").as_deref(), Some("localhost"));
    assert_eq!(transfer_host("127.0.0.1").as_deref(), Some("127.0.0.1"));
    assert_eq!(
        transfer_host("Play-1.example_x+y.com.").as_deref(),
        Some("Play-1.example_x+y.com")
    );
    // IPv6 literals, bracketed or not, are quoted (':' isn't a brigadier word character).
    assert_eq!(transfer_host("::1").as_deref(), Some("\"::1\""));
    assert_eq!(transfer_host("[::1]").as_deref(), Some("\"::1\""));
    assert_eq!(transfer_host("2001:DB8::1").as_deref(), Some("\"2001:db8::1\""));
    assert_eq!(
        transfer_host("[2001:db8::1]\0FML3\0").as_deref(),
        Some("\"2001:db8::1\"")
    );
    assert_eq!(transfer_host("::g"), None);
    assert_eq!(transfer_host("host:25565"), None);
    assert_eq!(transfer_host("[::1"), None);
    // Anything else outside the unquoted set is quoted.
    assert_eq!(
        transfer_host("bücher.example").as_deref(),
        Some("\"bücher.example\"")
    );
    assert_eq!(transfer_host("a@b").as_deref(), Some("\"a@b\""));
    for bad in [
        "",
        ".",
        "\0FML3\0",
        "a b",
        "a\tb",
        "a\nsay hi",
        "a\rb",
        "a\"b",
        "a'b",
        "a\\b",
        "a\u{7f}",
        "a\u{a0}b",
    ] {
        assert_eq!(transfer_host(bad), None, "{bad:?}");
    }
    assert_eq!(transfer_host(&"a".repeat(256)), None);
    assert!(transfer_host(&"a".repeat(255)).is_some());
    // The limit counts characters, as vanilla's does, not bytes.
    assert!(transfer_host(&"ü".repeat(255)).is_some());
    assert_eq!(transfer_host(&"ü".repeat(256)), None);
}

#[test]
fn only_real_player_names_reach_the_console() {
    for ok in ["Steve", "a", "_", "Notch_123", "ABCDEFGHIJKLMNOP"] {
        assert_eq!(safe_player(ok), Some(ok));
    }
    for bad in [
        "",
        "@a",
        "@p[limit=1]",
        "a b",
        "a;stop",
        "a\nstop",
        "a\0",
        "ABCDEFGHIJKLMNOPQ",
        "é",
        "a-b",
        "a.b",
    ] {
        assert_eq!(safe_player(bad), None, "{bad:?}");
    }
}

#[test]
fn transfer_commands_need_1_20_5_and_safe_inputs() {
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, 777, "localhost", 25600, "Steve").as_deref(),
        Some("minecraft:transfer localhost 25600 Steve")
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, TRANSFER_PROTOCOL, "::1", 25600, "Steve").as_deref(),
        Some("minecraft:transfer \"::1\" 25600 Steve")
    );
    assert_eq!(
        transfer_command(
            TRANSFER_NAMESPACED,
            TRANSFER_PROTOCOL - 1,
            "localhost",
            25600,
            "Steve"
        ),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, -1, "localhost", 25600, "Steve"),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, 777, "localhost", 0, "Steve"),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, 777, "localhost\nstop", 25600, "Steve"),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, 777, "localhost", 25600, "@a"),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_NAMESPACED, 777, "localhost", 25600, "Steve\nstop"),
        None
    );
    assert_eq!(
        transfer_command(TRANSFER_PLAIN, 777, "localhost", 25600, "Steve").as_deref(),
        Some("transfer localhost 25600 Steve")
    );
}

/// A scripted client for the gateway's own answers: reads from `r`, records what is written.
struct Duplex {
    r: Script,
    w: Vec<u8>,
    fail_write: bool,
}

impl Duplex {
    fn new(chunks: Vec<io::Result<Vec<u8>>>) -> Duplex {
        Duplex {
            r: Script::new(chunks),
            w: Vec::new(),
            fail_write: false,
        }
    }
}

impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.r.read(buf)
    }
}

impl TimedRead for Duplex {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        self.r.set_read_timeout(t)
    }
}

impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_write {
            return Err(io::Error::other("reset"));
        }
        self.w.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const STATUS: &str =
    r#"{"version":{"name":"Paper 26.3","protocol":777},"players":{"max":20,"online":0},"description":"hi"}"#;

fn status_response(json: &str) -> Vec<u8> {
    let mut p = Vec::new();
    string(&mut p, json.as_bytes());
    frame(0, &p)
}

fn ping_packet() -> Vec<u8> {
    frame(1, &0x0123_4567_89ab_cdef_i64.to_be_bytes())
}

#[test]
fn serve_status_answers_the_request_then_the_ping() {
    // Everything after the handshake still to come, a byte at a time.
    let mut rest = frame(0, &[]);
    rest.extend(ping_packet());
    let mut d = Duplex::new(rest.iter().map(|b| Ok(vec![*b])).collect());
    serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT).unwrap();
    let mut want = status_response(STATUS);
    want.extend(ping_packet());
    assert_eq!(d.w, want);
    assert_eq!(d.r.timeouts.last(), Some(&None), "the read timeout is cleared");
    // The vanilla client reads it as a server's answer.
    let (id, payload) = crate::mc::slp::read_packet(&mut &d.w[..]).unwrap();
    assert_eq!(id, 0);
    let v = crate::mc::slp::decode_status(&payload).unwrap();
    assert_eq!(v["version"]["protocol"], 777);
}

#[test]
fn serve_status_uses_what_the_sniffer_already_read() {
    let mut bytes = handshake_bytes_status(777);
    bytes.extend(frame(0, &[]));
    bytes.extend(ping_packet());
    let p = sniff_all(&bytes).unwrap();
    assert_eq!(p.after_handshake(), &bytes[handshake_bytes_status(777).len()..]);
    let mut d = Duplex::new(vec![]);
    serve_status(&mut d, p.after_handshake(), STATUS, ANSWER_TIMEOUT).unwrap();
    let mut want = status_response(STATUS);
    want.extend(ping_packet());
    assert_eq!(d.w, want);
    // A login's rest is its Login Start; a legacy ping has none.
    let l = login(777, "localhost", 25565, 2, "Steve");
    let p = sniff_all(&l).unwrap();
    assert_eq!(p.after_handshake(), &login_start(b"Steve")[..]);
    assert!(
        sniff_all(&[0xFE, 0x01, 0xFA])
            .unwrap()
            .after_handshake()
            .is_empty()
    );
}

#[test]
fn a_client_that_leaves_early_is_a_clean_end() {
    // A port probe: nothing after the handshake.
    let mut d = Duplex::new(vec![]);
    serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT).unwrap();
    assert!(d.w.is_empty());
    // Left after the response without pinging.
    let mut d = Duplex::new(vec![Ok(frame(0, &[]))]);
    serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT).unwrap();
    assert_eq!(d.w, status_response(STATUS));
}

#[test]
fn anything_but_a_status_exchange_is_refused_without_an_answer() {
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (frame(0, &[1]), "id 0x00 with 1 bytes"), // a request with a body
        (frame(1, &[0; 8]), "status packet 0: id 0x01"), // a ping first
        (frame(5, &[]), "id 0x05"),
    ];
    for (bytes, want) in cases {
        let mut d = Duplex::new(vec![Ok(bytes)]);
        match serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT) {
            Err(SniffError::Malformed(m)) => assert!(m.contains(want), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(d.w.is_empty());
    }
    // A short ping is no ping: the response went out, the pong doesn't.
    let mut rest = frame(0, &[]);
    rest.extend(frame(1, &[0; 4]));
    let mut d = Duplex::new(vec![Ok(rest)]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Malformed(_))
    ));
    assert_eq!(d.w, status_response(STATUS));
    // Bad framing, a packet too long for a ping, and a varint that never ends.
    let mut long = Vec::new();
    write_varint(&mut long, 100);
    long.extend([0; 40]);
    let mut d = Duplex::new(vec![Ok(long)]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::TooLong)
    ));
    let mut d = Duplex::new(vec![Ok(vec![0xFF; 6])]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Malformed(_))
    ));
    let mut d = Duplex::new(vec![Ok(vec![1, 0x80])]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Malformed(_))
    ));
}

#[test]
fn serve_status_read_and_write_failures() {
    // Closed mid-packet.
    let mut d = Duplex::new(vec![Ok(vec![1])]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Closed)
    ));
    // An interrupted read is retried; a would-block one is the deadline.
    let mut d = Duplex::new(vec![
        Err(io::Error::from(io::ErrorKind::Interrupted)),
        Err(io::Error::from(io::ErrorKind::WouldBlock)),
    ]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Timeout)
    ));
    let mut d = Duplex::new(vec![Err(io::Error::other("boom"))]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Io(_))
    ));
    let mut d = Duplex::new(vec![]);
    d.r.fail_timeout = true;
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Io(_))
    ));
    // No time at all.
    let mut d = Duplex::new(vec![Ok(frame(0, &[]))]);
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, Duration::ZERO),
        Err(SniffError::Timeout)
    ));
    // The client went away before the response, or before the pong.
    let mut d = Duplex::new(vec![Ok(frame(0, &[]))]);
    d.fail_write = true;
    assert!(matches!(
        serve_status(&mut d, &[], STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Io(_))
    ));
    let mut d = Duplex::new(vec![]);
    d.fail_write = true;
    assert!(matches!(
        serve_status(&mut d, &ping_packet(), STATUS, ANSWER_TIMEOUT),
        Err(SniffError::Malformed(_)) // a ping first is refused before any write
    ));
}

#[test]
fn a_slowloris_status_client_gets_one_deadline() {
    let (mut c, mut s) = pair();
    // The request a byte, then nothing.
    c.write_all(&[1]).unwrap();
    let t = Instant::now();
    assert!(matches!(
        serve_status(&mut s, &[], STATUS, Duration::from_millis(150)),
        Err(SniffError::Timeout)
    ));
    assert!(t.elapsed() < Duration::from_secs(2));
    // Over a real socket the whole exchange works.
    let (mut c, mut s) = pair();
    let mut rest = frame(0, &[]);
    rest.extend(ping_packet());
    c.write_all(&rest).unwrap();
    serve_status(&mut s, &[], STATUS, ANSWER_TIMEOUT).unwrap();
    let mut want = status_response(STATUS);
    want.extend(ping_packet());
    let mut got = vec![0; want.len()];
    c.read_exact(&mut got).unwrap();
    assert_eq!(got, want);
}

#[test]
fn login_disconnect_is_a_login_state_packet_with_the_reason() {
    let reason = text_json("Server is starting");
    assert_eq!(reason, r#"{"text":"Server is starting"}"#);
    let mut out = Vec::new();
    login_disconnect(&mut out, &reason).unwrap();
    assert_eq!(out, status_response(&reason), "id 0x00 + one JSON string");
    let mut d = Duplex::new(vec![]);
    d.fail_write = true;
    assert!(login_disconnect(&mut d, &reason).is_err());
    // Quotes and non-ASCII stay valid JSON.
    let v: serde_json::Value = serde_json::from_str(&text_json("“Bob” — 🙂")).unwrap();
    assert_eq!(v["text"], "“Bob” — 🙂");
}

/// Decodes a legacy kick packet's UTF-16BE fields.
fn legacy_fields(b: &[u8]) -> Vec<String> {
    assert_eq!(b[0], 0xFF);
    let n = usize::from(u16::from_be_bytes([b[1], b[2]]));
    let units: Vec<u16> = b[3..]
        .chunks(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    assert_eq!(units.len(), n);
    String::from_utf16(&units)
        .unwrap()
        .split('\0')
        .map(str::to_owned)
        .collect()
}

#[test]
fn legacy_pings_get_the_status_in_the_1_6_kick_format() {
    let v: serde_json::Value = serde_json::from_str(STATUS).unwrap();
    assert_eq!(
        legacy_fields(&legacy_status(&v)),
        ["§1", "777", "Paper 26.3", "hi", "0", "20"]
    );
    // Missing fields have defaults; a NUL can't split the MOTD or the version; components
    // flatten.
    let v = serde_json::json!({ "description": { "text": "a\0b", "extra": [{ "text": "!" }] },
        "version": { "name": "P\0aper" } });
    assert_eq!(
        legacy_fields(&legacy_status(&v)),
        ["§1", "-1", "Paper", "ab!", "0", "0"]
    );
    assert_eq!(
        legacy_fields(&legacy_status(&serde_json::json!({}))),
        ["§1", "-1", "", "", "0", "0"]
    );
}

#[test]
fn asleep_and_starting_statuses_derive_from_the_servers_own() {
    let live = serde_json::json!({
        "version": { "name": "Paper 26.3", "protocol": 777 },
        "players": { "max": 20, "online": 3, "sample": [{ "name": "Steve", "id": "0" }] },
        "description": { "text": "My world" },
        "favicon": "data:image/png;base64,AA==",
    });
    let asleep = asleep_status(&live);
    assert_eq!(asleep["players"], serde_json::json!({ "max": 20, "online": 0 }));
    assert_eq!(asleep["favicon"], live["favicon"]);
    assert_eq!(asleep["version"], live["version"]);
    let starting = starting_status(&asleep, "Starting… ");
    assert_eq!(
        starting["description"],
        serde_json::json!({ "text": "Starting… ", "extra": [{ "text": "My world" }] })
    );
    assert_eq!(
        crate::mc::slp::flatten_text(&starting["description"]),
        "Starting… My world"
    );
    // Odd shapes: no players object, a plain-string MOTD, no MOTD, not an object at all.
    let odd = serde_json::json!({ "players": 5, "description": "x" });
    assert_eq!(asleep_status(&odd), odd);
    assert_eq!(
        starting_status(&odd, "S ")["description"],
        serde_json::json!({ "text": "S ", "extra": ["x"] })
    );
    assert_eq!(
        starting_status(&serde_json::json!({}), "S ")["description"],
        serde_json::json!({ "text": "S ", "extra": [""] })
    );
    assert_eq!(starting_status(&serde_json::json!(1), "S "), serde_json::json!(1));
    let p = placeholder_status("lobby is asleep");
    assert_eq!(p["version"]["protocol"], -1);
    assert_eq!(crate::mc::slp::flatten_text(&p["description"]), "lobby is asleep");
    let (_, players, motd) = crate::mc::slp::summarize(&p).unwrap();
    assert_eq!(
        (players.map(|p| p.online), motd.as_str()),
        (Some(0), "lobby is asleep")
    );
}
