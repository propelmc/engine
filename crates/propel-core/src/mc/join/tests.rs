use super::*;
use crate::mc::slp::write_varint;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// What the fake server does, stage by stage.
#[derive(Debug, Clone)]
pub(crate) struct Script {
    /// `SetCompression` with this threshold first.
    pub threshold: Option<i32>,
    /// `SetCompression` only announces, and `LoginFinished` turns it on, as since 26.4.
    pub announces: bool,
    /// A custom query and a cookie request before `LoginFinished` (their answers are checked).
    pub login_queries: bool,
    /// Ask for encryption instead (an online-mode server).
    pub online: bool,
    /// Disconnect at login with this JSON reason.
    pub kick_login: Option<String>,
    /// The `SelectKnownPacks` id (0x0E up to 1.21.x, 0x0F in 26.3), or none at all.
    pub known_packs_id: Option<i32>,
    /// Keep-alive, ping, cookie request, an unknown packet and the code of conduct.
    pub config_chatter: bool,
    /// Offer a resource pack (as `resource-pack` in server.properties does) and wait for the
    /// client's final answer before finishing configuration.
    pub resource_pack: bool,
    /// Disconnect in configuration with this NBT reason.
    pub kick_config: Option<Vec<u8>>,
    /// Play packets sent after the join, then the server closes (or holds when `hold`).
    pub play_packets: usize,
    pub hold: bool,
    /// After the play packets, `.2` every `.0` until `.1` were sent.
    pub trickle: Option<(Duration, usize, Vec<u8>)>,
    /// Stop answering at this stage (the client must time out).
    pub stall: Option<Stage>,
    /// Raw bytes sent instead of the stage's first packet.
    pub garbage: Option<(Stage, Vec<u8>)>,
    /// The UUID `LoginFinished` assigns (the offline one when `None`).
    pub uuid: Option<[u8; 16]>,
    /// Server List Pings are closed unanswered.
    pub refuse_status: bool,
    /// The server is gone with the player.
    pub dies: bool,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            threshold: Some(256),
            announces: false,
            login_queries: false,
            online: false,
            kick_login: None,
            known_packs_id: Some(0x0f),
            config_chatter: false,
            resource_pack: false,
            kick_config: None,
            play_packets: 3,
            hold: false,
            trickle: None,
            stall: None,
            garbage: None,
            uuid: None,
            refuse_status: false,
            dies: false,
        }
    }
}

impl Script {
    /// A server that sends `chunks` and has the player for as long as it stays.
    pub(crate) fn with_chunks(chunks: usize) -> Script {
        Script {
            hold: true,
            trickle: Some((Duration::ZERO, chunks, chunk(0, 0, 600))),
            ..Script::default()
        }
    }
}

/// What the client sent: `(stage, packet id, payload)`.
pub(crate) type Seen = Arc<Mutex<Vec<(Stage, i32, Vec<u8>)>>>;

struct Srv {
    s: TcpStream,
    threshold: Option<usize>,
}

impl Srv {
    /// Whether the write went through (a hung-up client fails it, sooner or later).
    fn send(&mut self, id: i32, payload: &[u8]) -> bool {
        let mut body = Vec::new();
        write_varint(&mut body, id);
        body.extend_from_slice(payload);
        let body = match self.threshold {
            None => body,
            Some(t) if body.len() < t => [vec![0], body].concat(),
            Some(_) => {
                let mut b = Vec::new();
                write_varint(&mut b, body.len() as i32);
                let mut z = flate2::write::ZlibEncoder::new(b, flate2::Compression::fast());
                z.write_all(&body).unwrap();
                z.finish().unwrap()
            }
        };
        let mut out = Vec::new();
        write_varint(&mut out, body.len() as i32);
        out.extend(body);
        self.s.write_all(&out).is_ok()
    }

    fn recv(&mut self) -> Option<(i32, Vec<u8>)> {
        let len = read_varint(&mut self.s).ok()?;
        let mut frame = vec![0u8; len as usize];
        self.s.read_exact(&mut frame).ok()?;
        let body = match self.threshold {
            None => frame,
            Some(_) => {
                let mut cur = &frame[..];
                let size = read_varint(&mut cur).unwrap();
                if size == 0 {
                    cur.to_vec()
                } else {
                    let mut out = Vec::new();
                    flate2::read::ZlibDecoder::new(cur).read_to_end(&mut out).unwrap();
                    assert_eq!(out.len(), size as usize);
                    out
                }
            }
        };
        let mut cur = &body[..];
        let id = read_varint(&mut cur).unwrap();
        Some((id, cur.to_vec()))
    }
}

fn string(s: &str) -> Vec<u8> {
    let mut v = Vec::new();
    write_string(&mut v, s);
    v
}

pub(crate) fn known_packs(packs: &[(&str, &str, &str)]) -> Vec<u8> {
    let mut v = Vec::new();
    write_varint(&mut v, packs.len() as i32);
    for (a, b, c) in packs {
        v.extend(string(a));
        v.extend(string(b));
        v.extend(string(c));
    }
    v
}

/// Add Resource Pack's payload, with an NBT prompt when `prompt` is given.
pub(crate) fn resource_pack(id: &[u8; 16], prompt: Option<&[u8]>) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend(string("https://example.invalid/pack.zip"));
    v.extend(string("0123456789abcdef0123456789abcdef01234567"));
    v.push(1); // forced
    match prompt {
        None => v.push(0),
        Some(p) => {
            v.push(1);
            v.extend_from_slice(p);
        }
    }
    v
}

/// A fake Paper on 127.0.0.1 serving one player by `script`; `on_close` runs once the
/// client has gone (the build tests log "left the game" from it). It ends as somebody connects who says
/// nothing.
pub(crate) fn fake_server(script: Script, on_close: impl FnOnce() + Send + 'static) -> (SocketAddr, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        // Server List Pings are answered (protocol 777), before a login and after it.
        let login = || loop {
            let (s, _) = l.accept().unwrap();
            let mut srv = Srv { s, threshold: None };
            let hs = srv.recv()?;
            if hs.1.last() == Some(&1) {
                if script.refuse_status {
                    continue;
                }
                let status = r#"{"version":{"name":"Paper 26.3","protocol":777},"description":"x"}"#;
                let _ = srv.recv(); // status request
                srv.send(0x00, &string(status));
                if let Some((_, token)) = srv.recv() {
                    srv.send(0x01, &token);
                }
                continue;
            }
            return Some((srv, hs));
        };
        let Some((mut srv, hs)) = login() else { return };
        log.lock().unwrap().push((Stage::Connect, hs.0, hs.1));
        run(&mut srv, &script, &log);
        if script.hold {
            // Until the client hangs up.
            let mut b = [0u8; 1024];
            while matches!(srv.s.read(&mut b), Ok(n) if n > 0) {}
        }
        drop(srv);
        on_close();
        if !script.dies {
            assert!(login().is_none(), "one player is all it serves");
        }
    });
    (addr, seen)
}

fn run(srv: &mut Srv, sc: &Script, seen: &Seen) {
    let record = |stage, (id, p): (i32, Vec<u8>)| {
        seen.lock().unwrap().push((stage, id, p.clone()));
        (id, p)
    };
    let stall = |stage| {
        if sc.stall == Some(stage) {
            std::thread::sleep(Duration::from_secs(5));
            true
        } else {
            false
        }
    };
    // Login Start (after the handshake).
    let Some(start) = srv.recv() else { return };
    record(Stage::Login, start);
    if stall(Stage::Login) {
        return;
    }
    if let Some((Stage::Login, g)) = &sc.garbage {
        let _ = srv.s.write_all(g);
        return;
    }
    if sc.online {
        srv.send(L_HELLO, &[0; 4]);
        return;
    }
    if let Some(t) = sc.threshold {
        let mut p = Vec::new();
        write_varint(&mut p, t);
        srv.send(L_COMPRESSION, &p);
        srv.threshold = usize::try_from(t).ok().filter(|_| !sc.announces);
    }
    if let Some(r) = &sc.kick_login {
        srv.send(L_DISCONNECT, &string(r));
        return;
    }
    if sc.login_queries {
        let mut q = Vec::new();
        write_varint(&mut q, 42);
        q.extend(string("velocity:player_info"));
        srv.send(L_CUSTOM_QUERY, &q);
        let a = record(Stage::Login, srv.recv().unwrap());
        assert_eq!(a, (LS_CUSTOM_QUERY_ANSWER, vec![42, 0]));
        srv.send(L_COOKIE_REQUEST, &string("propel:c"));
        let a = record(Stage::Login, srv.recv().unwrap());
        assert_eq!(a, (LS_COOKIE_RESPONSE, [string("propel:c"), vec![0]].concat()));
    }
    let uuid = sc.uuid.unwrap_or_else(|| offline_uuid(WARMUP_PLAYER));
    let mut finished = [&uuid[..], &string(WARMUP_PLAYER), &[0]].concat();
    if sc.announces {
        finished.extend([0x11; 16]); // the server's session
        finished.push(if sc.threshold.is_some() {
            WITH_COMPRESSION
        } else {
            0
        });
    }
    srv.send(L_FINISHED, &finished);
    let Some(ack) = srv.recv() else { return };
    record(Stage::Login, ack);
    if sc.announces {
        srv.threshold = sc.threshold.and_then(|t| usize::try_from(t).ok());
    }

    // Configuration.
    if stall(Stage::Configuration) {
        return;
    }
    if let Some((Stage::Configuration, g)) = &sc.garbage {
        let _ = srv.s.write_all(g);
        return;
    }
    srv.send(0x01, &string("minecraft:brand")); // custom payload: ignored
    if let Some(id) = sc.known_packs_id {
        let packs = known_packs(&[("minecraft", "core", "26.3")]);
        srv.send(id, &packs);
        let a = record(Stage::Configuration, srv.recv().unwrap());
        assert_eq!(a, (CS_KNOWN_PACKS, packs));
    }
    if sc.resource_pack {
        srv.send(0x09, &resource_pack(&[0x5a; 16], None));
        let a = record(Stage::Configuration, srv.recv().unwrap());
        assert_eq!(a, (CS_RESOURCE_PACK, [&[0x5a; 16][..], &[0]].concat()));
    }
    if sc.config_chatter {
        srv.send(C_KEEP_ALIVE, &7i64.to_be_bytes());
        assert_eq!(
            record(Stage::Configuration, srv.recv().unwrap()),
            (CS_KEEP_ALIVE, 7i64.to_be_bytes().to_vec())
        );
        srv.send(C_PING, &9i32.to_be_bytes());
        assert_eq!(
            record(Stage::Configuration, srv.recv().unwrap()),
            (CS_PONG, 9i32.to_be_bytes().to_vec())
        );
        srv.send(C_COOKIE_REQUEST, &string("k"));
        assert_eq!(
            record(Stage::Configuration, srv.recv().unwrap()),
            (CS_COOKIE_RESPONSE, [string("k"), vec![0]].concat())
        );
        srv.send(0x0d, &[1, 2, 3]); // update tags-ish: ignored
        srv.send(0x14, &string("Be nice."));
        let a = record(Stage::Configuration, srv.recv().unwrap());
        assert_eq!(a.0, 0x09, "the code of conduct is accepted");
        // A big packet the client must inflate.
        srv.send(0x07, &vec![0x42; 100_000]);
    }
    if let Some(r) = &sc.kick_config {
        srv.send(C_DISCONNECT, r);
        return;
    }
    srv.send(C_FINISH, &[]);
    let Some(ack) = srv.recv() else { return };
    record(Stage::Configuration, ack);

    // Play.
    if stall(Stage::Play) {
        return;
    }
    if let Some((Stage::Play, g)) = &sc.garbage {
        let _ = srv.s.write_all(g);
        return;
    }
    for i in 0..sc.play_packets {
        srv.send(0x30 + i as i32, &vec![i as u8; 1000 * (i + 1)]);
    }
    if let Some((every, n, packet)) = &sc.trickle {
        for _ in 0..*n {
            std::thread::sleep(*every);
            if !srv.send(0x26, packet) {
                return;
            }
        }
    }
}

/// A stay of `ms`, whatever comes.
fn exactly(ms: u64) -> Dwell {
    let d = Duration::from_millis(ms);
    Dwell {
        min: d,
        chunks: u32::MAX,
        max: d,
    }
}

/// A chunk's packet: where it is, then what is in it.
fn chunk(x: i32, z: i32, bytes: usize) -> Vec<u8> {
    [&x.to_be_bytes()[..], &z.to_be_bytes(), &vec![7; bytes]].concat()
}

fn go(sc: Script) -> (Result<JoinReport, JoinError>, Seen) {
    go_for(sc, 777, Duration::from_secs(5), exactly(300))
}

fn go_for(
    sc: Script,
    protocol: i32,
    timeout: Duration,
    dwell: Dwell,
) -> (Result<JoinReport, JoinError>, Seen) {
    let (addr, seen) = fake_server(sc, || {});
    (join(addr, protocol, WARMUP_PLAYER, timeout, dwell, || {}), seen)
}

#[test]
fn md5_and_offline_uuids_match_the_reference() {
    // RFC 1321 test suite.
    for (input, want) in [
        ("", "d41d8cd98f00b204e9800998ecf8427e"),
        ("a", "0cc175b9c0f1b6a831c399e269772661"),
        ("abc", "900150983cd24fb0d6963f7d28e17f72"),
        ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        (
            "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
    ] {
        assert_eq!(hex::encode(md5(input.as_bytes())), want, "{input:?}");
    }
    // Java's UUID.nameUUIDFromBytes("OfflinePlayer:<name>"): Notch's is the widely quoted one.
    assert_eq!(
        uuid_string(&offline_uuid("Notch")),
        "b50ad385-829d-3141-a216-7e7d7539ba7f"
    );
    assert_eq!(
        uuid_string(&offline_uuid(WARMUP_PLAYER)),
        "eb5abcb6-ece6-3229-9839-f210e856f29f"
    );
}

#[test]
fn a_join_logs_in_configures_and_reads_play_until_the_dwell_ends() {
    let (r, seen) = go(Script {
        login_queries: true,
        config_chatter: true,
        hold: true,
        ..Script::default()
    });
    let r = r.unwrap();
    assert_eq!(r.protocol, 777);
    assert_eq!(r.name, WARMUP_PLAYER);
    assert_eq!(r.uuid, "eb5abcb6-ece6-3229-9839-f210e856f29f");
    assert_eq!(r.play_packets, 3);
    // Compressed: 6000 bytes of payload in a few dozen on the wire.
    assert!((20..6000).contains(&r.play_bytes), "{}", r.play_bytes);
    assert!(r.login_ms <= r.configured_ms && r.configured_ms <= r.play_ms && r.play_ms <= r.total_ms);
    // The server held the connection: the dwell ended the join, not the server.
    assert!(r.total_ms - r.play_ms >= 250.0, "{r:?}");
    let seen = seen.lock().unwrap();
    // Handshake: the protocol, the address, the port, next state 2.
    let (_, id, hs) = &seen[0];
    assert_eq!(*id, 0);
    let mut cur = &hs[..];
    assert_eq!(read_varint(&mut cur).unwrap(), 777);
    assert_eq!(take_string(&mut cur), Some("127.0.0.1"));
    assert_eq!(cur.len(), 3);
    assert_eq!(cur[2], 2);
    // Login Start: the name and its offline UUID.
    let (_, id, start) = &seen[1];
    assert_eq!(*id, LS_HELLO);
    assert_eq!(
        start,
        &[&string(WARMUP_PLAYER)[..], &offline_uuid(WARMUP_PLAYER)].concat()
    );
    let ids: Vec<(Stage, i32)> = seen.iter().map(|(s, i, _)| (*s, *i)).collect();
    assert!(ids.contains(&(Stage::Login, LS_ACKNOWLEDGED)));
    assert_eq!(ids.last(), Some(&(Stage::Configuration, CS_FINISH)));
}

#[test]
fn joins_without_compression_and_with_every_packet_compressed() {
    for threshold in [None, Some(-1), Some(0)] {
        let (r, seen) = go(Script {
            threshold,
            config_chatter: false,
            known_packs_id: Some(0x0e),
            ..Script::default()
        });
        let r = r.unwrap_or_else(|e| panic!("{threshold:?}: {e}"));
        assert_eq!(r.play_packets, 3, "{threshold:?}: the server closed after 3");
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|(_, id, _)| *id == CS_KNOWN_PACKS)
        );
    }
}

#[test]
fn a_join_starts_compression_after_the_login_where_the_server_only_announces_it() {
    for threshold in [None, Some(0), Some(1), Some(256)] {
        // What comes after `SetCompression`: a query, or `LoginFinished` at once.
        for login_queries in [true, false] {
            let sc = Script {
                threshold,
                announces: true,
                login_queries,
                config_chatter: true,
                hold: true,
                ..Script::default()
            };
            let (r, _) = go_for(sc, 779, Duration::from_secs(5), exactly(300));
            let r = r.unwrap_or_else(|e| panic!("{threshold:?}, {login_queries}: {e}"));
            assert_eq!((r.protocol, r.play_packets), (779, 3), "{threshold:?}");
            assert_eq!(r.uuid, "eb5abcb6-ece6-3229-9839-f210e856f29f");
        }
    }
}

/// What Minecraft's own server sent to this player from Login Start to the first packet of Play, but for the
/// registries after the first and the tags.
const RECORDED: [(i32, &str); 2] = [
    (777, include_str!("login-26.3.hex")),
    (779, include_str!("login-26.4.1.hex")),
];

#[test]
fn recorded_logins_of_both_kinds_are_understood() {
    for (protocol, recorded) in RECORDED {
        let recorded = hex::decode(recorded.split_whitespace().collect::<String>()).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.write_all(&recorded).unwrap();
            let mut sent = Vec::new();
            s.read_to_end(&mut sent).unwrap();
            sent
        });
        let r = join(
            addr,
            protocol,
            WARMUP_PLAYER,
            Duration::from_secs(5),
            exactly(50),
            || {},
        );
        let r = r.unwrap_or_else(|e| panic!("{protocol}: {e}"));
        assert_eq!(
            (r.uuid.as_str(), r.play_packets),
            ("eb5abcb6-ece6-3229-9839-f210e856f29f", 1)
        );
        let sent = server.join().unwrap();
        // Login Start, then Login Acknowledged: 26.4 has no compression before that has come, 26.3 has.
        let at = sent
            .windows(16)
            .position(|w| w == offline_uuid(WARMUP_PLAYER))
            .unwrap()
            + 16;
        let ack: &[u8] = if protocol == 777 { &[2, 0, 3] } else { &[1, 3] };
        assert!(sent[at..].starts_with(ack), "{protocol}: {:x?}", &sent[at..]);
        // After that both have it: the known packs go back, and the end of the configuration is acknowledged.
        let after = &sent[at + ack.len()..];
        assert_eq!(after[1..3], [0, CS_KNOWN_PACKS as u8], "{protocol}: {after:x?}");
        assert!(
            after.ends_with(&[2, 0, CS_FINISH as u8]),
            "{protocol}: {after:x?}"
        );
    }
}

#[test]
fn a_refusal_after_compression_is_read_in_both_ways() {
    for announces in [false, true] {
        for reason in [r#"{"text":"full"}"#, r#""full""#, r#"["full"]"#] {
            let (r, _) = go(Script {
                announces,
                kick_login: Some(reason.into()),
                ..Script::default()
            });
            assert_eq!(
                r.unwrap_err().to_string(),
                "disconnected during login: full",
                "{announces} {reason}"
            );
        }
    }
}

#[test]
fn a_code_of_conduct_is_recognised_by_its_shape() {
    for id in [0x13, 0x14, 0x20] {
        assert!(is_code_of_conduct(id, &string("Be nice.")), "{id}");
    }
    // A plugin's channel without data, a text with more after it, an empty one, and none.
    assert!(!is_code_of_conduct(0x01, &string("some:channel")));
    assert!(!is_code_of_conduct(
        0x14,
        &[&string("Be nice.")[..], &[0]].concat()
    ));
    assert!(!is_code_of_conduct(0x14, &[0]));
    assert!(!is_code_of_conduct(0x14, &[]));
}

#[test]
fn the_server_assigned_uuid_is_reported() {
    let (r, _) = go(Script {
        uuid: Some([0xab; 16]),
        known_packs_id: None,
        ..Script::default()
    });
    assert_eq!(r.unwrap().uuid, "abababab-abab-abab-abab-abababababab");
}

#[test]
fn refusals_are_reported_with_their_reason() {
    let (r, _) = go(Script {
        online: true,
        ..Script::default()
    });
    assert!(matches!(r, Err(JoinError::OnlineMode)), "{r:?}");
    assert!(r.unwrap_err().to_string().contains("online mode"));

    let (r, _) = go(Script {
        kick_login: Some(r#"{"text":"You are not white-listed on this server!"}"#.into()),
        ..Script::default()
    });
    let e = r.unwrap_err();
    assert_eq!(
        e.to_string(),
        "disconnected during login: You are not white-listed on this server!"
    );

    // NBT: a compound with a "text" string.
    let mut nbt = vec![0x0a, 0x08, 0x00, 0x04];
    nbt.extend(b"text");
    nbt.extend([0x00, 0x0c]);
    nbt.extend(b"Server full!");
    nbt.push(0);
    let (r, _) = go(Script {
        kick_config: Some(nbt),
        ..Script::default()
    });
    let e = r.unwrap_err();
    assert!(
        matches!(
            e,
            JoinError::Kicked {
                stage: Stage::Configuration,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.to_string(), "disconnected during configuration: Server full!");
}

#[test]
fn old_protocols_are_refused_before_connecting() {
    let e = join(
        "127.0.0.1:9".parse().unwrap(),
        765,
        WARMUP_PLAYER,
        JOIN_TIMEOUT,
        DWELL,
        || unreachable!("it never joined"),
    )
    .unwrap_err();
    assert!(matches!(e, JoinError::Unsupported(765)));
    assert!(e.to_string().contains("needs 766"), "{e}");
}

#[test]
fn a_stalled_server_times_out_at_the_stage_it_stalled() {
    for stage in [Stage::Login, Stage::Configuration, Stage::Play] {
        let t = Instant::now();
        let (r, _) = go_for(
            Script {
                stall: Some(stage),
                ..Script::default()
            },
            777,
            Duration::from_millis(400),
            DWELL,
        );
        let e = r.unwrap_err();
        assert!(matches!(e, JoinError::Timeout(s) if s == stage), "{stage}: {e:?}");
        assert!(e.to_string().contains(&format!("during {stage}")), "{e}");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }
}

#[test]
fn malformed_streams_are_protocol_errors() {
    let cases: Vec<(Stage, Vec<u8>, &str)> = vec![
        // A frame length of 0.
        (Stage::Login, vec![0x00], "frame length 0"),
        // A VarInt that never ends.
        (Stage::Login, vec![0xff; 6], "VarInt"),
        // An unknown login packet.
        (Stage::Login, vec![0x01, 0x09], "unexpected login packet 0x09"),
        // LoginFinished too short for its UUID.
        (Stage::Login, vec![0x02, 0x02, 0x00], "without a UUID"),
        // A cookie request with no key.
        (Stage::Login, vec![0x01, 0x05], "without a key"),
        // A frame longer than the protocol allows.
        (Stage::Login, vec![0x80, 0x80, 0x80, 0x01], "frame length"),
    ];
    for (stage, bytes, want) in cases {
        let (r, _) = go(Script {
            garbage: Some((stage, bytes.clone())),
            threshold: None,
            ..Script::default()
        });
        let e = r.unwrap_err();
        assert!(matches!(e, JoinError::Protocol { .. }), "{bytes:?}: {e:?}");
        assert!(e.to_string().contains(want), "{bytes:?}: {e}");
    }
    // Compressed framing (the threshold is set before the garbage in configuration).
    let compressed: Vec<(Vec<u8>, &str)> = vec![
        // Claims 5 bytes, but isn't zlib.
        (vec![0x03, 0x05, 0x01, 0x02], "bad compressed packet"),
        // Inflates to fewer bytes than it claims.
        (
            {
                let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                z.write_all(&[0x01, 0x02]).unwrap();
                let z = z.finish().unwrap();
                let mut f = vec![(z.len() + 1) as u8, 0x09];
                f.extend(z);
                f
            },
            "inflates to 2 bytes, not 9",
        ),
        // Claims more than vanilla ever inflates.
        (vec![0x05, 0x80, 0x80, 0x80, 0x05, 0x00], "inflated size"),
    ];
    for (bytes, want) in compressed {
        let (r, _) = go(Script {
            garbage: Some((Stage::Configuration, bytes.clone())),
            ..Script::default()
        });
        let e = r.unwrap_err();
        assert!(e.to_string().contains(want), "{bytes:?}: {e}");
    }
    // A packet whose id is a broken VarInt.
    let (r, _) = go(Script {
        garbage: Some((
            Stage::Configuration,
            vec![0x06, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff],
        )),
        ..Script::default()
    });
    assert!(r.unwrap_err().to_string().contains("VarInt"));
}

#[test]
fn the_dwell_ends_with_its_chunks_but_not_before_its_minimum_or_after_its_maximum() {
    // Wall-clock bounds here are lower bounds, or upper bounds many seconds wide: a loaded CI
    // runner can stall either thread for hundreds of milliseconds, and the fake server's
    // trickle runs on its own clock, not the client's.
    let stay = |dwell: Dwell, trickle: (Duration, usize, Vec<u8>)| {
        let (addr, _) = fake_server(
            Script {
                play_packets: 2,
                hold: true,
                trickle: Some(trickle),
                ..Script::default()
            },
            || {},
        );
        let r = join(addr, 777, WARMUP_PLAYER, Duration::from_secs(30), dwell, || {}).unwrap();
        (r.total_ms - r.play_ms, r.chunks, r.play_packets)
    };
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let every = Duration::from_millis(20);

    // As many as it waits for: left at once, long before the maximum.
    let d = Dwell {
        min: Duration::ZERO,
        chunks: 5,
        max: Duration::from_secs(20),
    };
    let (t, chunks, n) = stay(d, (every, 1000, chunk(-3, 7, 2000)));
    assert_eq!((chunks, n), (5, 7));
    assert!(t < ms(d.max) / 2.0, "stayed after its last chunk: {t}");

    // The same, but for the minimum.
    let d = Dwell {
        min: Duration::from_millis(600),
        ..d
    };
    let (t, chunks, _) = stay(d, (every, 1000, chunk(0, -1, 2000)));
    assert!(t >= ms(d.min) - 1.0, "ended before its minimum: {t}");
    assert!(chunks >= 5 && t < ms(d.max) / 2.0, "{chunks} {t}");

    // Fewer, and then only other packets: the maximum ends it.
    let d = Dwell {
        min: Duration::ZERO,
        chunks: 5,
        max: Duration::from_millis(500),
    };
    let (t, chunks, n) = stay(d, (every, 1000, vec![0; 8]));
    assert!(t >= ms(d.max) - 1.0, "ended before its maximum: {t}");
    assert!(t < ms(every) * 1000.0 / 2.0, "ran past its maximum: {t}");
    assert!(chunks == 0 && n > 2, "{chunks} {n}");

    assert_eq!(d.with_at_most(3).chunks, 3);
    assert_eq!(d.with_at_most(6), d);
}

#[test]
fn what_is_done_before_leaving_happens_while_the_player_is_there() {
    let (gone, left) = std::sync::mpsc::channel();
    let (addr, _) = fake_server(Script::with_chunks(3), move || gone.send(()).unwrap());
    let mut there = false;
    let stay = exactly(50);
    let t = Instant::now();
    let r = join(addr, 777, WARMUP_PLAYER, Duration::from_secs(30), stay, || {
        assert!(t.elapsed() >= stay.min, "at the end of its stay");
        there = left.recv_timeout(Duration::from_millis(200)).is_err();
    });
    r.unwrap();
    assert!(there);
    left.recv_timeout(Duration::from_secs(20)).expect("it left then");
}

#[test]
fn a_chunk_is_told_by_its_place_and_its_size() {
    for (x, z) in [(0, 0), (-1, 5), (1_875_000, -1_875_000)] {
        assert!(is_chunk(&chunk(x, z, 505)), "{x} {z}");
    }
    assert!(!is_chunk(&chunk(0, 0, 504)), "too small");
    assert!(!is_chunk(&[]));
    assert!(!is_chunk(&chunk(1_875_001, 0, 9000)), "outside of any world");
    assert!(!is_chunk(&chunk(0, i32::MIN, 9000)), "outside of any world");
    // A light update: the same place in VarInts, then its masks. The command tree: a count first.
    for start in [
        &[0x05, 0xfe, 0xff, 0xff, 0xff, 0x0f, 0x01, 0x00][..],
        &[0xb4, 0x12, 0x00, 0x1c, 0x01, 0x02, 0x03, 0x04],
    ] {
        assert!(!is_chunk(&[start, &[0; 4096]].concat()));
    }
}

#[test]
fn a_server_that_closes_is_reported_at_its_stage_but_ends_a_dwell_cleanly() {
    let (r, _) = go(Script {
        garbage: Some((Stage::Configuration, Vec::new())),
        ..Script::default()
    });
    let e = r.unwrap_err();
    assert!(matches!(e, JoinError::Closed(Stage::Configuration)), "{e:?}");
    assert!(
        e.to_string()
            .contains("closed the connection during configuration")
    );
    // Nothing in Play: the join itself never completed.
    let (r, _) = go(Script {
        play_packets: 0,
        ..Script::default()
    });
    assert!(matches!(r, Err(JoinError::Closed(Stage::Play))), "{r:?}");
    // One packet, then the server closes: joined, and the dwell ends early.
    let (r, _) = go_for(
        Script {
            play_packets: 1,
            ..Script::default()
        },
        777,
        Duration::from_secs(5),
        exactly(5000),
    );
    let r = r.unwrap();
    assert_eq!(r.play_packets, 1);
    assert!(r.total_ms < 4000.0, "{r:?}");
}

/// Only then is nothing left of the player: it was never in the world, and the server is done with it.
#[test]
fn a_server_turned_the_player_away_if_it_ended_the_connection_before_the_world() {
    use Stage::{Configuration, Connect, Login, Play};
    let io = |stage, kind: io::ErrorKind| JoinError::Io {
        stage,
        error: kind.into(),
    };
    let kicked = |stage| JoinError::Kicked {
        stage,
        reason: "no".into(),
    };
    let garbled = JoinError::Protocol {
        stage: Login,
        message: "x".into(),
    };
    for (e, is_away) in [
        (kicked(Login), true),
        (kicked(Configuration), true),
        (JoinError::Closed(Login), true),
        (JoinError::Closed(Configuration), true),
        (io(Login, io::ErrorKind::ConnectionReset), true),
        (io(Configuration, io::ErrorKind::BrokenPipe), true),
        (JoinError::Closed(Play), false),
        (io(Play, io::ErrorKind::ConnectionReset), false),
        (io(Connect, io::ErrorKind::ConnectionReset), false),
        (io(Login, io::ErrorKind::Other), false),
        (JoinError::Timeout(Login), false),
        (garbled, false),
        (JoinError::OnlineMode, false),
        (JoinError::Unsupported(1), false),
    ] {
        assert_eq!(e.is_turned_away(), is_away, "{e:?}");
    }
}

// The warmup join runs in the Linux daemon; Windows retries a refused loopback SYN past the
// deadline, so the connect times out there instead.
#[cfg(unix)]
#[test]
fn connect_failures_are_io_errors() {
    // A port nothing listens on.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let e = join(addr, 777, WARMUP_PLAYER, Duration::from_secs(2), DWELL, || {}).unwrap_err();
    assert!(
        matches!(
            e,
            JoinError::Io {
                stage: Stage::Connect,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(e.to_string().ends_with("(during connect)"), "{e}");
}

#[test]
fn known_packs_are_recognised_by_shape() {
    assert!(is_known_packs(&known_packs(&[("minecraft", "core", "26.3")])));
    assert!(is_known_packs(&known_packs(&[
        ("x", "y", "1"),
        ("minecraft", "core", "1.21")
    ])));
    assert!(
        !is_known_packs(&known_packs(&[("x", "y", "1")])),
        "no minecraft:core"
    );
    assert!(!is_known_packs(&known_packs(&[])), "empty");
    let mut trailing = known_packs(&[("minecraft", "core", "26.3")]);
    trailing.push(0);
    assert!(!is_known_packs(&trailing), "bytes after the list");
    let mut short = known_packs(&[("minecraft", "core", "26.3")]);
    short.pop();
    assert!(!is_known_packs(&short), "a cut string");
    assert!(!is_known_packs(&[]));
    assert!(!is_known_packs(&[0x7f]), "too many packs");
    assert!(!is_known_packs(&[0x01, 0x02, 0xff, 0xfe]), "not UTF-8");
}

#[test]
fn reasons_read_as_text() {
    assert_eq!(
        reason_text(&string(r#"{"text":"a","extra":[{"text":"b"}]}"#)),
        "ab"
    );
    assert_eq!(reason_text(&string("plain, not JSON")), "plain, not JSON");
    for (json, text) in [
        (
            r#"{"translate":"multiplayer.disconnect.server_full"}"#,
            "multiplayer.disconnect.server_full",
        ),
        (
            r#"{"text":"","extra":[{"text":""},{"translate":"a.b","with":["c"]}]}"#,
            "a.b",
        ),
        (r#"["",{"translate":"a.b"}]"#, "a.b"),
        (r#"{"text":""}"#, "no reason given"),
        (r#"" ""#, "no reason given"),
    ] {
        assert_eq!(reason_text(&string(json)), text, "{json}");
    }
    assert_eq!(reason_text(&[0x0a, 0x00, 0x01]), "no reason given");
    assert_eq!(reason_text(b"\x08\x00\x04no \xf0"), "no \u{fffd}");
    assert_eq!(reason_text(b"\x08\x00\x00"), "no reason given");
    let mut nbt = vec![0x0a, 0x08, 0x00, 0x09];
    nbt.extend(b"translate");
    nbt.extend([0x00, 0x18]);
    nbt.extend(b"multiplayer.disconnect.x");
    assert_eq!(reason_text(&nbt), "multiplayer.disconnect.x");
}

#[test]
fn stages_and_errors_display() {
    let io = JoinError::Io {
        stage: Stage::Play,
        error: io::Error::other("boom"),
    };
    assert_eq!(io.to_string(), "boom (during play)");
    assert_eq!(Stage::Connect.to_string(), "connect");
}

#[test]
fn a_server_resource_pack_is_reported_loaded() {
    let (r, seen) = go(Script {
        resource_pack: true,
        ..Script::default()
    });
    r.unwrap();
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|(s, id, _)| (*s, *id) == (Stage::Configuration, CS_RESOURCE_PACK))
    );
}

#[test]
fn resource_packs_are_recognised_by_shape() {
    let id = [7u8; 16];
    assert_eq!(resource_pack_id(&resource_pack(&id, None)), Some(id));
    assert_eq!(
        resource_pack_id(&resource_pack(&id, Some(&[0x08, 0x00, 0x01, b'x']))),
        Some(id)
    );
    // An empty hash is allowed; anything but hex in it is not.
    let with_hash = |h: &str| {
        let mut v = id.to_vec();
        v.extend(string("http://x/p.zip"));
        v.extend(string(h));
        v.extend([0, 0]);
        v
    };
    assert_eq!(resource_pack_id(&with_hash("")), Some(id));
    assert_eq!(resource_pack_id(&with_hash("not-a-sha1")), None);
    assert_eq!(resource_pack_id(&with_hash(&"a".repeat(41))), None);
    let mut no_url = id.to_vec();
    no_url.extend(string("pack.zip"));
    no_url.extend(string(""));
    no_url.extend([0, 0]);
    assert_eq!(resource_pack_id(&no_url), None, "not a URL");
    // Booleans are 0 or 1; a prompt flag needs a prompt and nothing may follow its absence.
    for tail in [&[2u8, 0][..], &[0, 2], &[0, 1], &[0, 0, 9], &[0]] {
        let mut v = resource_pack(&id, None);
        v.truncate(v.len() - 2);
        v.extend_from_slice(tail);
        assert_eq!(resource_pack_id(&v), None, "{tail:?}");
    }
    assert_eq!(resource_pack_id(&[0; 15]), None, "too short for its id");
    // Other configuration packets don't pass for one.
    assert_eq!(
        resource_pack_id(&known_packs(&[("minecraft", "core", "26.3")])),
        None
    );
    assert_eq!(resource_pack_id(&7i64.to_be_bytes()), None);
}

#[test]
fn a_compressed_packet_never_inflates_past_its_declared_size() {
    // Declares 9 bytes; the zlib stream holds 1 MiB of zeros (a few KiB on the wire). The client
    // stops inflating one byte past the declared size.
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&vec![0u8; 1 << 20]).unwrap();
    let z = z.finish().unwrap();
    let mut body = vec![0x09];
    body.extend(z);
    let mut frame = Vec::new();
    write_varint(&mut frame, body.len() as i32);
    frame.extend(body);
    let (r, _) = go(Script {
        garbage: Some((Stage::Configuration, frame)),
        ..Script::default()
    });
    let e = r.unwrap_err();
    assert!(e.to_string().contains("inflates to 10 bytes, not 9"), "{e}");
}

#[test]
fn one_deadline_holds_across_a_server_that_drips_bytes() {
    // A frame of 1000 bytes, sent one byte every 50 ms: each read makes progress, but the whole
    // join still ends at its deadline.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut len = Vec::new();
        write_varint(&mut len, 1000);
        let _ = s.write_all(&len);
        for _ in 0..200 {
            if s.write_all(&[0x00]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let t = Instant::now();
    let e = join(addr, 777, WARMUP_PLAYER, Duration::from_millis(400), DWELL, || {}).unwrap_err();
    assert!(matches!(e, JoinError::Timeout(Stage::Login)), "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn malformed_answers_to_queries_are_protocol_errors() {
    let cases: Vec<(Stage, Vec<u8>, &str)> = vec![
        // SetCompression whose threshold is a cut VarInt.
        (Stage::Login, vec![0x02, 0x03, 0xff], "mid-packet"),
        // A custom query whose message id is a cut VarInt.
        (Stage::Login, vec![0x02, 0x04, 0xff], "mid-packet"),
    ];
    for (stage, bytes, want) in cases {
        let (r, _) = go(Script {
            garbage: Some((stage, bytes.clone())),
            threshold: None,
            ..Script::default()
        });
        let e = r.unwrap_err();
        assert!(matches!(e, JoinError::Protocol { .. }), "{bytes:?}: {e:?}");
        assert!(e.to_string().contains(want), "{bytes:?}: {e}");
    }
    // Compressed framing from here on: a configuration cookie request with no key, and a first
    // Play packet that is garbled.
    for (stage, bytes, want) in [
        (Stage::Configuration, vec![0x02, 0x00, 0x00], "without a key"),
        (Stage::Play, vec![0x00], "frame length 0"),
    ] {
        let (r, _) = go(Script {
            garbage: Some((stage, bytes.clone())),
            ..Script::default()
        });
        let e = r.unwrap_err();
        assert!(
            matches!(&e, JoinError::Protocol { stage: s, .. } if *s == stage),
            "{bytes:?}: {e:?}"
        );
        assert!(e.to_string().contains(want), "{bytes:?}: {e}");
    }
}
