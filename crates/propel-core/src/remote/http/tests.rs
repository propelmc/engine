//! `HttpStore` against a local HTTP/1.1 server that replays responses captured from Amazon S3
//! (`tests/golden/s3/`, verbatim) and scripted ones for the edge cases, recording every request.

use super::*;
use crate::remote::{Addressing, Credentials};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::Mutex;

const LIST1: &str = include_str!("../../../tests/golden/s3/list-objects-v2-page1.xml");
const LIST1_HEADERS: &str = include_str!("../../../tests/golden/s3/list-objects-v2-page1.headers");
const LIST2: &str = include_str!("../../../tests/golden/s3/list-objects-v2-page2.xml");
const NO_SUCH_KEY: &str = include_str!("../../../tests/golden/s3/error-no-such-key.xml");
const NO_SUCH_KEY_HEADERS: &str = include_str!("../../../tests/golden/s3/error-no-such-key.headers");
const RANGE: &[u8] = include_bytes!("../../../tests/golden/s3/range-0-9.bin");
const RANGE_HEADERS: &str = include_str!("../../../tests/golden/s3/range-0-9.headers");

/// One request as the server read it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A response: a captured header block (status line first; its framing honoured) and a body.
#[derive(Debug, Clone)]
struct Reply {
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn captured(head: &str, body: &[u8]) -> Reply {
        Reply {
            head: head.trim_end().to_owned(),
            body: body.to_vec(),
        }
    }

    fn status(code: u16, body: &[u8]) -> Reply {
        Reply {
            head: format!("HTTP/1.1 {code} X\ncontent-length: {}", body.len()),
            body: body.to_vec(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let chunked = self
            .head
            .lines()
            .any(|l| l.eq_ignore_ascii_case("transfer-encoding: chunked"));
        let mut out = Vec::new();
        for l in self.head.lines() {
            out.extend_from_slice(l.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        if chunked {
            if !self.body.is_empty() {
                out.extend_from_slice(format!("{:x}\r\n", self.body.len()).as_bytes());
                out.extend_from_slice(&self.body);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
        } else if !self.head.starts_with("HTTP/1.1 204") && !self.head.contains("X-Head") {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

/// The server: replies are served in order (keep-alive connections included).
struct Server {
    addr: std::net::SocketAddr,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn read_request(r: &mut BufReader<TcpStream>) -> Option<Seen> {
    let mut line = String::new();
    if r.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    Some(Seen {
        method,
        target,
        headers,
        body,
    })
}

impl Server {
    fn start(replies: Vec<Reply>) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (r, s) = (replies.clone(), seen.clone());
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { return };
                let (r, s) = (r.clone(), s.clone());
                std::thread::spawn(move || {
                    let mut w = c.try_clone().unwrap();
                    let mut rd = BufReader::new(c);
                    while let Some(req) = read_request(&mut rd) {
                        let head = req.method == "HEAD";
                        s.lock().unwrap().push(req);
                        let Some(mut reply) = r.lock().unwrap().pop_front() else {
                            return;
                        };
                        if head {
                            reply.head.push_str("\nX-Head: 1");
                        }
                        if w.write_all(&reply.bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Server { addr, replies, seen }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn store(&self, creds: bool) -> HttpStore {
        let c = creds.then(|| Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        });
        let cfg =
            RemoteConfig::parse(&format!("{}/bucket/pre", self.url()), Addressing::Path, None, c).unwrap();
        HttpStore::new(cfg, Duration::from_secs(2))
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn left(&self) -> usize {
        self.replies.lock().unwrap().len()
    }
}

#[test]
fn parses_real_s3_list_objects_v2_pages() {
    let (objs, next) = parse_list(LIST1).unwrap();
    assert_eq!(
        objs.iter().map(|o| (o.key.as_str(), o.size)).collect::<Vec<_>>(),
        [
            ("csv/by_station/ACW00011604.csv", 41673),
            ("csv/by_station/ACW00011647.csv", 493_873),
            ("csv/by_station/AE000041196.csv", 1_998_959),
        ]
    );
    assert_eq!(
        objs[0].last_modified,
        Some("2026-11-18T01:25:00Z".parse().unwrap()),
        "S3's millisecond timestamps parse"
    );
    assert_eq!(
        next.as_deref(),
        Some("1YFcEpAExS2YAHaFKH1nSw5ALcMwTC3bef+KiCPmVthFe288GWtwRuv4WOUKe+XESkG73+kPTLvA=")
    );
    let (objs, next) = parse_list(LIST2).unwrap();
    assert!(objs.is_empty());
    assert_eq!(next, None, "IsTruncated false ends the listing");
}

#[test]
fn a_listing_that_is_not_one_or_is_malformed_is_refused() {
    assert!(parse_list(NO_SUCH_KEY).unwrap_err().contains("NoSuchKey"));
    let bad = |c: &str| parse_list(&format!("<ListBucketResult>{c}</ListBucketResult>")).unwrap_err();
    assert!(bad("<Contents><Key>k</Key>").contains("unterminated"));
    assert!(bad("<Contents><Size>1</Size></Contents>").contains("without <Key>"));
    assert!(bad("<Contents><Key>k</Key></Contents>").contains("without <Size>"));
    assert!(bad("<Contents><Key>k</Key><Size>x</Size></Contents>").contains("<Size>"));
    assert!(bad("<IsTruncated>true</IsTruncated>").contains("NextContinuationToken"));
}

#[test]
fn lists_through_real_continuation_pages() {
    let srv = Server::start(vec![
        Reply::captured(LIST1_HEADERS, LIST1.as_bytes()),
        Reply::captured(LIST1_HEADERS, LIST2.as_bytes()),
    ]);
    let got = srv.store(false).list("pre/csv/").unwrap();
    assert_eq!(got.len(), 3);
    assert!(got.windows(2).all(|w| w[0].key < w[1].key));
    let seen = srv.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].target, "/bucket?list-type=2&prefix=pre%2Fcsv%2F");
    assert_eq!(
        seen[1].target,
        "/bucket?continuation-token=1YFcEpAExS2YAHaFKH1nSw5ALcMwTC3bef%2BKiCPmVthFe288GWtwRuv4WOUKe%2BXESkG73%2BkPTLvA%3D&list-type=2&prefix=pre%2Fcsv%2F",
        "the token is sent back encoded, the query in SigV4's canonical order"
    );
    assert!(seen[0].header("authorization").is_none(), "anonymous");
}

#[test]
fn a_listing_that_repeats_its_token_is_refused_not_paged_forever() {
    let srv = Server::start(vec![
        Reply::captured(LIST1_HEADERS, LIST1.as_bytes()),
        Reply::captured(LIST1_HEADERS, LIST1.as_bytes()),
    ]);
    let e = srv.store(false).list("pre/csv/").unwrap_err();
    assert!(e.to_string().contains("repeats its continuation token"), "{e}");
    assert_eq!(srv.seen().len(), 2);
}

#[test]
fn a_real_no_such_key_is_not_found_and_other_errors_keep_s3s_code() {
    let srv = Server::start(vec![
        Reply::captured(NO_SUCH_KEY_HEADERS, NO_SUCH_KEY.as_bytes()),
        Reply::status(403, NO_SUCH_KEY.replace("NoSuchKey", "AccessDenied").as_bytes()),
        Reply::status(503, b"slow down\nmore"),
        Reply::status(500, NO_SUCH_KEY.as_bytes()),
    ]);
    let s = srv.store(false);
    assert_eq!(s.get("k").unwrap_err(), StoreError::NotFound("k".into()));
    let e = s.get("k").unwrap_err();
    assert_eq!(
        e,
        StoreError::Status {
            key: "k".into(),
            status: 403,
            body: "AccessDenied: The specified key does not exist.".into(),
        }
    );
    assert!(!e.retryable());
    let e = s.get("k").unwrap_err();
    assert!(matches!(&e, StoreError::Status { status: 503, body, .. } if body == "slow down"));
    assert!(e.retryable());
    let e = s.list("p/").unwrap_err();
    assert!(matches!(&e, StoreError::Status { status: 500, .. }), "{e:?}");
}

#[test]
fn error_summaries_and_xml_text() {
    assert_eq!(
        error_summary(NO_SUCH_KEY),
        "NoSuchKey: The specified key does not exist."
    );
    assert_eq!(error_summary("<Error><Code>A&amp;B</Code></Error>"), "A&B");
    assert_eq!(error_summary("plain\nsecond"), "plain");
    assert_eq!(error_summary(""), "");
    assert_eq!(tag("<a>x</a>", "a"), Some("x"));
    assert_eq!(tag("<a>x", "a"), None);
    assert_eq!(
        unescape("&quot;e&quot; &lt;&gt; &apos; &#65;&#x42; &bogus; & tail"),
        "\"e\" <> ' AB &bogus; & tail"
    );
    assert_eq!(unescape("a&b"), "a&b");
}

#[test]
fn range_get_reads_a_real_206() {
    let srv = Server::start(vec![Reply::captured(RANGE_HEADERS, RANGE)]);
    let s = srv.store(true);
    assert_eq!(s.get_range("k/mem.chunks", 0, 10).unwrap(), b"ID,DATE,EL");
    let seen = srv.seen();
    assert_eq!(seen[0].target, "/bucket/k/mem.chunks");
    assert_eq!(seen[0].header("range"), Some("bytes=0-9"));
    let auth = seen[0].header("authorization").unwrap();
    assert!(
        auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"),
        "{auth}"
    );
    assert!(auth.contains("/us-east-1/s3/aws4_request"), "{auth}");
    assert!(
        auth.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"),
        "{auth}"
    );
    assert_eq!(seen[0].header("x-amz-content-sha256"), Some(EMPTY_SHA256));
    assert_eq!(seen[0].header("host"), Some(srv.addr.to_string().as_str()));
}

#[test]
fn range_gets_refuse_short_long_and_unranged_answers() {
    let srv = Server::start(vec![
        Reply::status(206, b"short"),
        Reply::status(206, b"0123456789-and-more"),
        Reply::status(200, b"whole object, longer than asked"),
        Reply::status(200, b"whole object"),
        Reply::status(416, b""),
    ]);
    let s = srv.store(false);
    let e = s.get_range("k", 0, 10).unwrap_err();
    assert!(
        matches!(&e, StoreError::Transport { message, .. } if message.contains("5 bytes")),
        "{e:?}"
    );
    assert!(e.retryable());
    assert!(s.get_range("k", 0, 10).is_err(), "a 206 longer than the range");
    assert_eq!(
        s.get_range("k", 0, 5).unwrap(),
        b"whole",
        "a 200 from 0: its first bytes"
    );
    let e = s.get_range("k", 3, 4).unwrap_err();
    assert!(e.to_string().contains("ignored the Range"), "{e}");
    assert!(matches!(
        s.get_range("k", 0, 1).unwrap_err(),
        StoreError::Status { status: 416, .. }
    ));
    assert_eq!(
        s.get_range("k", 7, 0).unwrap(),
        b"",
        "nothing asked, nothing sent"
    );
    assert_eq!(srv.seen().len(), 5);
}

#[test]
fn a_range_get_times_out_as_a_whole() {
    // A server that accepts and never answers.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let hold = std::thread::spawn(move || {
        let c = l.accept();
        std::thread::sleep(Duration::from_millis(3000));
        drop(c);
    });
    let cfg = RemoteConfig::parse(&format!("http://{addr}/b"), Addressing::Path, None, None).unwrap();
    let s = HttpStore::new(cfg, Duration::from_millis(200));
    let t = std::time::Instant::now();
    let e = s.get_range("k", 0, 4).unwrap_err();
    assert!(t.elapsed() < Duration::from_millis(2500), "{:?}", t.elapsed());
    assert!(
        matches!(e, StoreError::Transport { .. }) && e.retryable(),
        "{e:?}"
    );
    let _ = hold.join();
}

#[test]
fn a_range_get_tells_when_its_answer_began() {
    // The body comes 300 ms after its head: a link that is slow, not a store.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/b", l.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut c = l.accept().unwrap().0;
        read_request(&mut BufReader::new(c.try_clone().unwrap())).unwrap();
        c.write_all(b"HTTP/1.1 206 X\r\ncontent-length: 3\r\n\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        c.write_all(b"abc").unwrap();
    });
    let cfg = RemoteConfig::parse(&url, Addressing::Path, None, None).unwrap();
    let s = HttpStore::new(cfg, Duration::from_secs(5));
    let sent = Instant::now();
    let (body, begun) = s.get_range_timed("k", 5, 3).unwrap();
    assert_eq!(body, b"abc");
    assert!(begun + Duration::from_millis(250) < sent.elapsed(), "{begun:?}");
    server.join().unwrap();
}

#[test]
fn an_unreachable_store_is_a_retryable_transport_error() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = RemoteConfig::parse(
        &format!("http://127.0.0.1:{port}/b"),
        Addressing::Path,
        None,
        None,
    )
    .unwrap();
    let e = HttpStore::new(cfg, Duration::from_secs(1)).head("k").unwrap_err();
    assert!(
        matches!(&e, StoreError::Transport { key, .. } if key == "k"),
        "{e:?}"
    );
    assert!(e.retryable());
}

#[test]
fn head_reads_the_size_and_a_missing_object_is_none() {
    let srv = Server::start(vec![
        Reply::captured(
            "HTTP/1.1 200 OK\nContent-Length: 41673\nContent-Type: binary/octet-stream",
            b"",
        ),
        Reply::status(404, b""),
        Reply::status(500, b""),
        Reply::captured("HTTP/1.1 200 OK\nX-Head: 1", b""),
    ]);
    let s = srv.store(false);
    assert_eq!(s.head("a").unwrap(), Some(41673));
    assert_eq!(s.head("b").unwrap(), None);
    assert!(matches!(
        s.head("c").unwrap_err(),
        StoreError::Status { status: 500, .. }
    ));
    let e = s.head("d").unwrap_err();
    assert!(e.to_string().contains("without a Content-Length"), "{e}");
    assert!(srv.seen().iter().all(|r| r.method == "HEAD"));
}

#[test]
fn put_sends_its_length_and_signs_its_payload_hash() {
    let srv = Server::start(vec![
        Reply::status(200, b""),
        Reply::status(400, b"<Error><Code>XAmzContentSHA256Mismatch</Code></Error>"),
    ]);
    let s = srv.store(true);
    let body = b"hello object store, longer than the length";
    let sha = Sha256Hex::of(&body[..5]);
    s.put("snap/vmstate", &mut &body[..], 5, &sha).unwrap();
    let seen = srv.seen();
    assert_eq!(seen[0].method, "PUT");
    assert_eq!(seen[0].target, "/bucket/snap/vmstate");
    assert_eq!(seen[0].body, b"hello", "exactly `len` bytes of the reader");
    assert_eq!(seen[0].header("content-length"), Some("5"));
    assert!(seen[0].header("transfer-encoding").is_none(), "never chunked");
    assert_eq!(
        seen[0].header("x-amz-content-sha256"),
        Some(sha.to_string().as_str())
    );
    assert!(seen[0].header("authorization").is_some());
    let e = s.put("k", &mut &body[..], 3, &sha).unwrap_err();
    assert!(
        matches!(&e, StoreError::Status { status: 400, body, .. } if body == "XAmzContentSHA256Mismatch")
    );
    assert_eq!(srv.left(), 0);
}

#[test]
fn delete_succeeds_on_2xx_and_on_a_missing_object() {
    let srv = Server::start(vec![
        Reply::captured("HTTP/1.1 204 No Content", b""),
        Reply::status(404, b""),
        Reply::status(
            403,
            b"<Error><Code>AccessDenied</Code><Message>no</Message></Error>",
        ),
    ]);
    let s = srv.store(false);
    s.delete("a").unwrap();
    s.delete("b").unwrap();
    let e = s.delete("c").unwrap_err();
    assert_eq!(e.to_string(), "c: HTTP 403 (AccessDenied: no)");
    assert!(srv.seen().iter().all(|r| r.method == "DELETE"));
}

#[test]
fn get_streams_and_bounds_what_it_reads_whole() {
    let big = vec![7u8; 4096];
    let srv = Server::start(vec![
        Reply::status(200, &big),
        Reply::status(200, &big),
        Reply::status(200, b"{}"),
    ]);
    let s = srv.store(false);
    let mut out = Vec::new();
    assert_eq!(s.get_to("k", &mut out).unwrap(), 4096);
    assert_eq!(out, big);
    let e = s.get_limited("k", &mut Vec::new(), 100).unwrap_err();
    assert!(e.to_string().contains("larger than 100 bytes"), "{e}");
    assert_eq!(s.get("k").unwrap(), b"{}");
}

#[test]
fn paths_name_the_bucket_unless_the_host_does() {
    let cfg = |url: &str, a| RemoteConfig::parse(url, a, None, None).unwrap();
    let s = HttpStore::new(
        cfg("https://r2.example.com/bkt/p", Addressing::Path),
        Duration::from_secs(1),
    );
    assert_eq!(s.path(Some("p/a b+c")), "/bkt/p/a%20b%2Bc");
    assert_eq!(s.path(None), "/bkt");
    assert_eq!(s.config().prefix, "p");
    let v = HttpStore::new(
        cfg("https://bkt.s3.example.com/p", Addressing::Virtual),
        Duration::from_secs(1),
    );
    assert_eq!(v.path(Some("p/k")), "/p/k");
    assert_eq!(v.path(None), "/");
    let (url, headers) = v.prepare(
        "GET",
        None,
        &[("list-type".into(), "2".into())],
        &[],
        EMPTY_SHA256,
    );
    assert_eq!(url, "https://bkt.s3.example.com/?list-type=2");
    assert!(headers.is_empty(), "anonymous: nothing added");
    assert!(format!("{v:?}").contains("HttpStore"));
}

#[test]
fn the_host_header_drops_a_default_port() {
    assert_eq!(host_of("https://a.example.com:443"), "a.example.com");
    assert_eq!(host_of("http://a:80"), "a");
    assert_eq!(host_of("http://a:9000"), "a:9000");
    assert_eq!(host_of("https://a:80"), "a:80");
    assert_eq!(host_of("noscheme:443"), "noscheme");
}

/// Answers any range request with zeros and counts the connections it was asked on.
fn count_connections() -> (String, Arc<Mutex<usize>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/bkt", l.local_addr().unwrap());
    let count = Arc::new(Mutex::new(0));
    let n = count.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut w) = c else { return };
            *n.lock().unwrap() += 1;
            std::thread::spawn(move || {
                let mut rd = BufReader::new(w.try_clone().unwrap());
                while let Some(req) = read_request(&mut rd) {
                    let range = req.header("range").unwrap().strip_prefix("bytes=").unwrap();
                    let (from, to) = range.split_once('-').unwrap();
                    let len = to.parse::<usize>().unwrap() + 1 - from.parse::<usize>().unwrap();
                    let head = format!(
                        "HTTP/1.1 206 X\r\ncontent-length: {len}\r\ncontent-range: bytes {range}/1000\r\n\r\n"
                    );
                    let body = [head.as_bytes(), &vec![0; len]].concat();
                    if w.write_all(&body).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, count)
}

#[test]
fn the_threads_of_a_wake_keep_a_connection_each() {
    use crate::remote::{RangeGet as _, chunks::HELPERS};
    let (url, connections) = count_connections();
    let cfg = RemoteConfig::parse(&url, Addressing::Path, None, None).unwrap();
    let s = HttpStore::new(cfg, Duration::from_secs(5));
    // All together, so that all of them hand their connections back at once.
    let threads = HELPERS + 2;
    let round = std::sync::Barrier::new(threads);
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                for _ in 0..20 {
                    round.wait();
                    assert_eq!(s.get_range("k", 10, 90).unwrap().len(), 90);
                }
            });
        }
    });
    let n = *connections.lock().unwrap();
    assert!(
        (1..=threads).contains(&n),
        "{n} connections for {threads} threads"
    );
}
