use super::*;
use crate::daemon::fake::{FakeBackend, FakeState, SNAPSHOT_ID};
use axum::http::Request as HttpRequest;
use serde_json::{Value, json};
use tower::ServiceExt;

fn app(fake: &Arc<FakeBackend>) -> Router {
    router(fake.clone(), Arc::new(Activity::default()))
}

/// A response as status, headers and body bytes.
struct Got {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
    }
    fn code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
    fn lines(&self) -> Vec<Value> {
        String::from_utf8_lossy(&self.body)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

async fn send(r: &Router, method: &str, uri: &str, body: Option<Value>, headers: &[(&str, &str)]) -> Got {
    let body = body.map_or_else(Vec::new, |v| serde_json::to_vec(&v).unwrap());
    raw(r, method, uri, body, headers).await
}

async fn raw(r: &Router, method: &str, uri: &str, body: impl Into<Body>, headers: &[(&str, &str)]) -> Got {
    let mut b = HttpRequest::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let resp = r.clone().oneshot(b.body(body.into()).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Got {
        status,
        headers,
        body,
    }
}

#[tokio::test]
async fn health_and_the_api_header_on_every_response() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(&r, "GET", "/v1/health", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.headers[API_HEADER], "1");
    let h: propel_proto::api::Health = serde_json::from_slice(&g.body).unwrap();
    assert_eq!((h.api, h.pid), (1, Some(4242)));
    // Errors carry it too, and every unknown route is a JSON 404.
    let g = send(&r, "GET", "/v2/nope", None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    assert_eq!(g.headers[API_HEADER], "1");
    assert!(
        g.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("GET /v2/nope")
    );
    let g = send(&r, "PUT", "/v1/health", None, &[]).await;
    assert_eq!(g.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(g.code(), "invalid_argument");
}

#[tokio::test]
async fn reserved_v02_routes_are_not_implemented() {
    let r = app(&FakeBackend::new());
    for (m, uri) in [("DELETE", "/v1/proxies"), ("GET", "/v1/proxies/p/routes")] {
        let g = send(&r, m, uri, None, &[]).await;
        assert_eq!(g.status, StatusCode::NOT_IMPLEMENTED, "{m} {uri}");
        assert_eq!(g.code(), "not_implemented");
        assert_eq!(g.json()["error"]["details"]["available_in"], "v0.2");
    }
}

#[tokio::test]
async fn blobs_dedupe_and_verify_on_receipt() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let sha = Sha256Hex::of(b"jar bytes").to_string();
    let head = format!("/v1/blobs/sha256:{sha}");
    assert_eq!(
        send(&r, "HEAD", &head, None, &[]).await.status,
        StatusCode::NOT_FOUND
    );
    // A body that doesn't match its header is refused, and nothing is stored.
    let g = raw(&r, "POST", "/v1/blobs", "other bytes", &[(SHA256_HEADER, &sha)]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    assert_eq!(
        send(&r, "HEAD", &head, None, &[]).await.status,
        StatusCode::NOT_FOUND
    );
    let with_prefix = format!("sha256:{sha}");
    let g = raw(
        &r,
        "POST",
        "/v1/blobs",
        "jar bytes",
        &[(SHA256_HEADER, &with_prefix)],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED);
    assert_eq!(g.json(), json!({"sha256": sha, "bytes": 9}));
    assert_eq!(send(&r, "HEAD", &head, None, &[]).await.status, StatusCode::OK);
    // Bare hex works for HEAD as well; a malformed digest is a 400 either way.
    assert_eq!(
        send(&r, "HEAD", &format!("/v1/blobs/{sha}"), None, &[])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        send(&r, "HEAD", "/v1/blobs/sha256:xyz", None, &[]).await.status,
        StatusCode::BAD_REQUEST
    );
    let g = raw(&r, "POST", "/v1/blobs", "x", &[]).await;
    assert!(
        g.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains(SHA256_HEADER)
    );
    let g = raw(&r, "POST", "/v1/blobs", "x", &[(SHA256_HEADER, "nope")]).await;
    assert_eq!(g.code(), "invalid_argument");
}

#[tokio::test]
async fn a_blob_is_served_whole_with_its_length() {
    let fake = FakeBackend::new();
    let activity = Arc::new(Activity::default());
    let r = router(fake.clone(), activity.clone());
    // Several reads' worth, and none.
    let big: Vec<u8> = (0..2 * BLOB_READ + 17).map(|i| (i % 251) as u8).collect();
    for data in [&big[..], b"jar bytes", b""] {
        let sha = Sha256Hex::of(data);
        fake.state().blobs.insert(sha, data.to_vec());
        for path in [format!("/v1/blobs/sha256:{sha}"), format!("/v1/blobs/{sha}")] {
            let g = send(&r, "GET", &path, None, &[]).await;
            assert_eq!(g.status, StatusCode::OK);
            assert_eq!(g.headers[header::CONTENT_TYPE], "application/octet-stream");
            assert_eq!(g.headers[header::CONTENT_LENGTH], data.len().to_string());
            assert_eq!(g.headers[API_HEADER], "1");
            assert!(g.body == data, "{} bytes of {}", g.body.len(), data.len());
        }
    }
    let path = format!("/v1/blobs/sha256:{}", Sha256Hex::of(&big));
    // `HEAD` says the same of it, without the bytes.
    let g = send(&r, "HEAD", &path, None, &[]).await;
    assert_eq!((g.status, g.body.len()), (StatusCode::OK, 0));
    assert_eq!(g.headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(g.headers[header::CONTENT_LENGTH], big.len().to_string());
    assert!(activity.idle_for(Duration::ZERO));
    // A download is activity until its last byte was taken, or its client left.
    let req = HttpRequest::get(&path).body(Body::empty()).unwrap();
    let resp = r.clone().oneshot(req).await.unwrap();
    assert!(!activity.idle_for(Duration::ZERO));
    drop(resp);
    assert!(activity.idle_for(Duration::ZERO));
}

#[tokio::test]
async fn a_blob_that_is_not_there_or_not_one_is_an_error() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let sha = Sha256Hex::of(b"never uploaded");
    let g = send(&r, "GET", &format!("/v1/blobs/{sha}"), None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    assert_eq!(
        g.json()["error"]["details"],
        json!({"kind": "blob", "id": format!("sha256:{sha}")})
    );
    let upper = sha.to_string().to_uppercase();
    for bad in ["sha256:xyz", "xyz", "..%2F..%2Fapi-token", "sha512:00", &upper] {
        let g = send(&r, "GET", &format!("/v1/blobs/{bad}"), None, &[]).await;
        assert_eq!(
            (g.status, g.code().as_str()),
            (StatusCode::BAD_REQUEST, "invalid_argument"),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn a_blob_that_cannot_be_read_to_its_end_never_looks_complete() {
    use crate::assets::download::tests::Broken;
    let guard = InFlight::new(&Arc::new(Activity::default()));
    let blob = OpenBlob {
        bytes: 2 * BLOB_READ as u64,
        data: Box::new(Broken(std::io::Cursor::new(vec![0; BLOB_READ + 1]))),
    };
    let r = blob_response(blob, guard);
    assert!(axum::body::to_bytes(r.into_body(), usize::MAX).await.is_err());
}

/// The fake over a store and a scripted network of its own.
fn resolving(routes: crate::assets::download::tests::Routes) -> (tempfile::TempDir, Arc<FakeBackend>) {
    use crate::assets::download::tests::{Fake, http};
    let d = tempfile::tempdir().unwrap();
    let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
    let fake = FakeBackend::new();
    fake.state().resolver = Some((store, Arc::new(http(Fake::with(routes)))));
    (d, fake)
}

#[tokio::test]
async fn resolved_plugins_can_be_fetched_as_blobs() {
    use crate::assets::download::tests::ok;
    use crate::resolve::modrinth;
    use crate::resolve::tests::{LP, LP_URL, modrinth_versions};
    let foo = "https://example.org/Foo-1.2.jar";
    let (_d, fake) = resolving(vec![
        (
            modrinth::versions_url(modrinth::BASE, "luckperms"),
            vec![ok(modrinth_versions().as_bytes())],
        ),
        (LP_URL.into(), vec![ok(LP)]),
        (foo.into(), vec![ok(b"foo")]),
    ]);
    let r = app(&fake);
    let body = json!({
        "server_type": "paper@26.3",
        "plugins": [
            {"url": foo, "sha256": format!("sha256:{}", Sha256Hex::of(b"foo"))},
            "modrinth:luckperms@5.5.71",
        ],
    });
    let g = send(&r, "POST", "/v1/plugins/resolve", Some(body), &[]).await;
    assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
    let lp = format!("sha256:{}", Sha256Hex::of(LP));
    assert_eq!(
        g.json(),
        json!({"plugins": [
            {"filename": "Foo-1.2.jar", "sha256": format!("sha256:{}", Sha256Hex::of(b"foo")), "bytes": 3},
            {"filename": "LuckPerms-Bukkit-5.5.71.jar", "sha256": lp, "bytes": LP.len()},
        ]})
    );
    let blob = format!("/v1/blobs/{lp}");
    assert_eq!(send(&r, "HEAD", &blob, None, &[]).await.status, StatusCode::OK);
    let g = send(&r, "GET", &blob, None, &[]).await;
    assert_eq!((g.status, &g.body[..]), (StatusCode::OK, LP));
    let gone = format!("/v1/blobs/{}", Sha256Hex::of(b"gone"));
    let g = send(&r, "GET", &gone, None, &[]).await;
    assert_eq!(g.code(), "not_found");
}

#[tokio::test]
async fn plugins_resolve_errors_have_their_codes_status() {
    use crate::assets::download::tests::status;
    use crate::resolve::modrinth;
    let (_d, fake) = resolving(vec![
        (modrinth::versions_url(modrinth::BASE, "down"), vec![status(503)]),
        (modrinth::versions_url(modrinth::BASE, "gone"), vec![status(404)]),
    ]);
    let r = app(&fake);
    let path = "/v1/plugins/resolve";
    for (body, code, what) in [
        (json!({}), "invalid_argument", "server_type"),
        (json!({"server_type": "paper"}), "invalid_argument", "plugins"),
        (
            json!({"server_type": "paper", "plugins": [], "bogus": 1}),
            "invalid_argument",
            "bogus",
        ),
        (
            json!({"server_type": "paper", "plugins": [{"path": "a.jar"}]}),
            "invalid_argument",
            "a plugin is",
        ),
        (
            json!({"server_type": "paper", "plugins": [{"url": "https://e.org/a.jar"}]}),
            "invalid_argument",
            "a plugin is",
        ),
        (
            json!({"server_type": "paper", "plugins": ["./libs/a.jar"]}),
            "invalid_argument",
            "local path",
        ),
        (
            json!({"server_type": "vanilla", "plugins": []}),
            "invalid_argument",
            "server_type",
        ),
        (
            json!({"server_type": "paper", "plugins": ["modrinth:gone@1"]}),
            "recipe_invalid",
            "no project",
        ),
        (
            json!({"server_type": "paper", "plugins": [], "lock": "nope"}),
            "recipe_invalid",
            "propel.lock",
        ),
        (
            json!({"server_type": "paper", "plugins": ["modrinth:down@1"]}),
            "download_failed",
            "HTTP 503",
        ),
        (
            json!({"server_type": "paper", "plugins": ["modrinth:down@1"], "offline": true}),
            "download_failed",
            "offline",
        ),
    ] {
        let g = send(&r, "POST", path, Some(body.clone()), &[]).await;
        assert_eq!(g.code(), code, "{body}: {:?}", g.body);
        let http = match code {
            "invalid_argument" => 400,
            "recipe_invalid" => 422,
            _ => 503,
        };
        assert_eq!(g.status.as_u16(), http);
        assert_eq!(g.headers.contains_key(header::RETRY_AFTER), http == 503);
        let m = g.json()["error"]["message"].as_str().unwrap().to_owned();
        assert!(m.contains(what), "{what}: {m}");
    }
    let empty = json!({"server_type": "paper", "plugins": []});
    let g = send(&r, "POST", path, Some(empty), &[]).await;
    assert_eq!((g.status, g.json()), (StatusCode::OK, json!({"plugins": []})));
    let g = send(&r, "GET", path, None, &[]).await;
    assert_eq!(g.status, StatusCode::METHOD_NOT_ALLOWED);
}

/// Without a network of its own the fake still answers every Modrinth plugin.
#[tokio::test]
async fn the_fake_daemon_resolves_plugins_to_jars_it_serves() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let path = "/v1/plugins/resolve";
    let url = |data: &[u8]| json!({"url": "https://e.org/Up.jar", "sha256": Sha256Hex::of(data).to_string()});
    fake.state().blobs.insert(Sha256Hex::of(b"up"), b"up".to_vec());
    let body = json!({"server_type": "paper", "plugins": ["modrinth:luckperms@5.5.71", url(b"up")]});
    let g = send(&r, "POST", path, Some(body), &[]).await;
    let (name, jar) = crate::daemon::fake::plugin_jar("luckperms", "5.5.71");
    let v = g.json();
    assert_eq!(
        (&v["plugins"][0]["filename"], &v["plugins"][1]["filename"]),
        (&json!(name), &json!("Up.jar"))
    );
    let blob = format!("/v1/blobs/{}", v["plugins"][0]["sha256"].as_str().unwrap());
    assert_eq!(send(&r, "GET", &blob, None, &[]).await.body, jar);
    let body = json!({"server_type": "paper", "plugins": [url(b"never uploaded")]});
    let g = send(&r, "POST", path, Some(body.clone()), &[]).await;
    assert_eq!(g.code(), "download_failed");
    fake.state()
        .fail
        .insert("resolve_plugins", PropelError::Internal("x".into()));
    let g = send(&r, "POST", path, Some(body), &[]).await;
    assert_eq!(g.code(), "internal");
}

#[tokio::test]
async fn a_blocking_build_returns_the_snapshot_and_cached_is_200() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let req = json!({"recipe": {"server": {"paper": "26.3", "eula": true}}, "name": "lobby"});
    let g = send(&r, "POST", "/v1/snapshots", Some(req.clone()), &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    assert_eq!(g.json()["id"], SNAPSHOT_ID);
    assert_eq!(g.json()["lock_changed"], true);
    assert_eq!(
        fake.state().last_build.as_ref().unwrap().name.as_deref(),
        Some("lobby")
    );
    let mut with_lock = req.clone();
    with_lock["lock"] = json!({"version": 1});
    let g = send(&r, "POST", "/v1/snapshots", Some(with_lock), &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.json()["cached"], true);
    // Malformed and mistyped bodies are 400s with the reason.
    let g = raw(&r, "POST", "/v1/snapshots", "{not json", &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(
        &r,
        "POST",
        "/v1/snapshots",
        Some(json!({"recipe": {}, "bogus": 1})),
        &[],
    )
    .await;
    assert!(g.json()["error"]["message"].as_str().unwrap().contains("bogus"));
    // A backend error is its code's status.
    fake.state().fail.insert(
        "build",
        PropelError::RecipeInvalid {
            path: None,
            problems: vec!["server.paper: missing".into()],
        },
    );
    let g = send(&r, "POST", "/v1/snapshots", Some(req), &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "recipe_invalid")
    );
}

#[tokio::test]
async fn a_streaming_build_sends_progress_then_its_result_or_error() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let req = json!({"recipe": {}});
    let g = send(
        &r,
        "POST",
        "/v1/snapshots",
        Some(req.clone()),
        &[("accept", NDJSON)],
    )
    .await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.headers["content-type"], NDJSON);
    let lines = g.lines();
    assert_eq!(
        lines[0],
        json!({"event": "progress", "phase": "resolve", "msg": "resolving the recipe"})
    );
    assert_eq!(lines[1]["phase"], "boot");
    let last = lines.last().unwrap();
    assert_eq!(last["event"], "result");
    assert_eq!(last["snapshot"]["id"], SNAPSHOT_ID);

    fake.state()
        .fail
        .insert("build", PropelError::InvalidArgument("bad name".into()));
    let accept = "application/json, application/x-ndjson";
    let g = send(&r, "POST", "/v1/snapshots", Some(req), &[("accept", accept)]).await;
    let lines = g.lines();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["event"], "error");
    assert_eq!(lines[0]["error"]["code"], "invalid_argument");
}

async fn serve_tcp(
    fake: &Arc<FakeBackend>,
    activity: Arc<Activity>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(fake.clone(), activity);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, server)
}

use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Reads from `s` until the text so far contains `needle`.
async fn read_until(s: &mut tokio::net::TcpStream, needle: &str) -> String {
    let mut buf = vec![0u8; 4096];
    let mut got = String::new();
    while !got.contains(needle) {
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0, "the stream ended early: {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    got
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streaming_build_whose_client_goes_away_is_cancelled() {
    let fake = FakeBackend::new();
    fake.state().build_blocks = true;
    let (addr, server) = serve_tcp(&fake, Arc::new(Activity::default())).await;
    let body = br#"{"recipe":{}}"#;
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!(
            "POST /v1/snapshots HTTP/1.1\r\nhost: x\r\naccept: {NDJSON}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    s.write_all(body).await.unwrap();
    // The first progress line arrives; then the client hangs up mid-build.
    read_until(&mut s, "\"progress\"").await;
    drop(s);
    let t = Instant::now();
    while !fake.state().build_cancelled {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the build was never cancelled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_build_whose_request_is_dropped_is_cancelled() {
    let fake = FakeBackend::new();
    fake.state().build_blocks = true;
    let r = app(&fake);
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/v1/snapshots")
        .body(Body::from(r#"{"recipe":{}}"#))
        .unwrap();
    // Polled until the build runs, then dropped.
    let _ = tokio::time::timeout(Duration::from_millis(200), r.oneshot(req)).await;
    let t = Instant::now();
    while !fake.state().build_cancelled {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A client that asks for `path` with `body`, which waits (as for capacity), and hangs up (Ctrl-C).
async fn hangs_up_while_queued(
    fake: &Arc<FakeBackend>,
    path: &str,
    body: &str,
    cancelled: fn(&FakeState) -> bool,
) {
    let (addr, server) = serve_tcp(fake, Arc::new(Activity::default())).await;
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(
        format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!cancelled(&fake.state()));
    drop(s);
    let t = Instant::now();
    while !cancelled(&fake.state()) {
        assert!(t.elapsed() < Duration::from_secs(10), "it was never cancelled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_spawn_whose_client_goes_away_is_cancelled() {
    let fake = FakeBackend::new();
    fake.state().spawn_blocks = true;
    let body = r#"{"snapshot":"lp-demo","wait_capacity_ms":600000}"#;
    hangs_up_while_queued(&fake, "/v1/instances", body, |s| s.spawn_cancelled).await;
    assert!(
        fake.state().instances.is_empty(),
        "a cancelled spawn left an instance"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_reset_whose_client_goes_away_is_cancelled() {
    let fake = FakeBackend::new();
    let demo = json!({"snapshot": "lp-demo", "name": "dev"});
    let g = send(&app(&fake), "POST", "/v1/instances", Some(demo), &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    fake.state().reset_blocks = true;
    let body = r#"{"snapshot":"lp-demo","wait_capacity_ms":600000}"#;
    hangs_up_while_queued(&fake, "/v1/instances/dev/reset", body, |s| s.reset_cancelled).await;
    assert_eq!(fake.state().instances.len(), 1, "the old one stays");
}

#[tokio::test]
async fn a_spawn_whose_client_stays_is_not_cancelled() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo"})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED);
    assert!(!fake.state().spawn_cancelled);
}

#[tokio::test]
async fn snapshot_routes_resolve_names_and_refuse_removing_one_in_use() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    for (query, call) in [("", "list_snapshots"), ("?bases=true", "list_snapshots bases")] {
        let g = send(&r, "GET", &format!("/v1/snapshots{query}"), None, &[]).await;
        assert_eq!(g.json().as_array().unwrap().len(), 1);
        assert_eq!(fake.state().calls.last().map(String::as_str), Some(call));
    }
    let g = send(&r, "GET", "/v1/snapshots?bases=some", None, &[]).await;
    assert_eq!(g.code(), "invalid_argument");
    let g = send(&r, "GET", "/v1/snapshots/lp-demo", None, &[]).await;
    assert_eq!(g.json()["id"], SNAPSHOT_ID);
    assert_eq!(g.json()["eligible"], true);
    let g = send(&r, "GET", "/v1/snapshots/nope", None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let g = send(&r, "POST", "/v1/snapshots/lp-demo/warm", None, &[]).await;
    assert_eq!(g.json()["rehydrated"], true);
    let g = send(&r, "POST", "/v1/snapshots/lp-demo/cool", None, &[]).await;
    assert_eq!(g.json(), json!({"id": SNAPSHOT_ID, "hot": "gone"}));
    let g = send(&r, "POST", "/v1/snapshots/nope/cool", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    let g = send(&r, "POST", "/v1/snapshots/prune", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.json()["freed_bytes"], 1_048_576);
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/prune",
        Some(json!({"keep_last": "x"})),
        &[],
    )
    .await;
    assert_eq!(g.code(), "invalid_argument");
    assert!(fake.state().calls.iter().any(|c| c.starts_with("prune {")));
    // A body that both asks for a removal and keeps it: 400.
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/prune",
        Some(json!({"stale": true, "keep_stale": true})),
        &[],
    )
    .await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );

    // In use by a live instance: 409 without force, both gone with it.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo"})),
        &[],
    )
    .await;
    let ins = g.json()["id"].as_str().unwrap().to_owned();
    let g = send(&r, "DELETE", "/v1/snapshots/lp-demo", None, &[]).await;
    assert_eq!((g.status, g.code().as_str()), (StatusCode::CONFLICT, "in_use"));
    assert_eq!(g.json()["error"]["details"]["dependents"], json!([ins]));
    let g = send(&r, "DELETE", "/v1/snapshots/lp-demo?force=nah", None, &[]).await;
    assert_eq!(g.code(), "invalid_argument");
    let g = send(&r, "DELETE", "/v1/snapshots/lp-demo?force=true", None, &[]).await;
    assert_eq!(
        g.json(),
        json!({"removed": [SNAPSHOT_ID], "freed_bytes": 1u64 << 30})
    );
    assert!(fake.state().instances.is_empty());
}

#[tokio::test]
async fn instance_routes_spawn_list_reset_exec_and_kill() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let spawn = |body: Value| send(&r, "POST", "/v1/instances", Some(body), &[]);
    // One instance: an object; several: an array.
    let g = spawn(json!({"snapshot": "lp-demo", "name": "a"})).await;
    assert_eq!(g.status, StatusCode::CREATED);
    assert_eq!(g.json()["name"], "a");
    let g = spawn(json!({"snapshot": "lp-demo", "count": 2})).await;
    assert_eq!(g.json().as_array().unwrap().len(), 2);
    for count in [0, 65] {
        let g = spawn(json!({"snapshot": "lp-demo", "count": count})).await;
        assert_eq!(g.code(), "invalid_argument");
    }
    // A taken name, then capacity (503 + Retry-After).
    let g = spawn(json!({"snapshot": "lp-demo", "name": "a"})).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::CONFLICT, "name_conflict")
    );
    let g = spawn(json!({"snapshot": "lp-demo", "count": 2})).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "capacity_exhausted")
    );
    assert_eq!(g.headers[header::RETRY_AFTER], "1");
    let spawned = fake.state().last_spawn.clone().unwrap();
    assert_eq!((spawned.count, spawned.wait_capacity_ms), (2, 0));

    let g = send(&r, "GET", "/v1/instances", None, &[]).await;
    assert_eq!(g.json().as_array().unwrap().len(), 3);
    fake.state()
        .exited
        .push(crate::daemon::fake::instance(9, None, SNAPSHOT_ID));
    let g = send(&r, "GET", "/v1/instances?all=true", None, &[]).await;
    assert_eq!(g.json().as_array().unwrap().len(), 4);
    let g = send(&r, "GET", "/v1/instances?bogus=1", None, &[]).await;
    assert_eq!(g.code(), "invalid_argument");
    let g = send(&r, "GET", "/v1/instances/a", None, &[]).await;
    let old = g.json();
    assert_eq!(old["state"], "ready");

    // Reset: a new id in the same slot and on the same ports.
    let g = send(&r, "POST", "/v1/instances/a/reset", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    let new = g.json();
    assert_ne!(new["id"], old["id"]);
    assert_eq!((&new["slot"], &new["ports"]), (&old["slot"], &old["ports"]));
    assert!(
        fake.state()
            .calls
            .contains(&"reset a timeout_ms=30000".to_owned())
    );
    // Into another snapshot, which the next plain reset keeps; an unknown one changes nothing.
    let mut other = fake.state().snapshots[0].clone();
    other.manifest["id"] = json!("snp_01JQ7Z0000000000000000000B");
    other.manifest["name"] = json!("other");
    fake.state().snapshots.push(other);
    let into = |body: Value| send(&r, "POST", "/v1/instances/a/reset", Some(body), &[]);
    let g = into(json!({"snapshot": "nope"})).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    assert_eq!(
        send(&r, "GET", "/v1/instances/a", None, &[]).await.json()["id"],
        new["id"]
    );
    for body in [json!({"snapshot": "other"}), json!({})] {
        let i = into(body).await.json();
        assert_eq!(i["snapshot"], "snp_01JQ7Z0000000000000000000B");
        assert_eq!(i["snapshot_name"], "other");
        assert_eq!((&i["slot"], &i["ports"]), (&old["slot"], &old["ports"]));
    }
    assert_eq!(into(json!({"snap": "other"})).await.code(), "invalid_argument");

    // Exec: a console line, an unmatched expectation (422), a shell command, a bad body.
    let exec = |body: Value| send(&r, "POST", "/v1/instances/a/exec", Some(body), &[]);
    assert_eq!(exec(json!({"line": "say hi"})).await.json()["matched"], true);
    let g = exec(json!({"line": "say hi", "expect": "nope"})).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "expect_not_matched")
    );
    let g = exec(json!({"shell": true, "argv": ["echo", "x"]})).await;
    assert_eq!(g.json()["stdout"], "echo x\n");
    assert_eq!(
        exec(json!({"line": "a", "shell": true})).await.code(),
        "invalid_argument"
    );
    fake.state()
        .fail
        .insert("exec", PropelError::timeout("the expect", Duration::from_secs(1)));
    let g = exec(json!({"line": "x"})).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::REQUEST_TIMEOUT, "timeout")
    );

    // Kill: gone; missing is a 404 unless ignored.
    let g = send(&r, "DELETE", "/v1/instances/a", None, &[]).await;
    assert_eq!(g.json()["state"], "gone");
    let g = send(&r, "DELETE", "/v1/instances/a", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    let g = send(&r, "DELETE", "/v1/instances/a?ignore_missing=true", None, &[]).await;
    assert_eq!(g.json(), json!({"id": "a", "state": "gone"}));
}

#[tokio::test]
async fn auto_name_numbers_instances_after_their_snapshot_and_reuses_freed_numbers() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let spawn = |body: Value| send(&r, "POST", "/v1/instances", Some(body), &[]);
    // Without `auto_name`, an unnamed spawn stays unnamed (the API's old behaviour).
    let g = spawn(json!({"snapshot": "lp-demo"})).await;
    assert_eq!(g.json()["name"], Value::Null);
    assert_eq!(g.json()["snapshot_name"], "lp-demo");
    let g = spawn(json!({"snapshot": "lp-demo", "auto_name": true, "count": 2})).await;
    let names: Vec<Value> = g
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].clone())
        .collect();
    assert_eq!(names, [json!("lp-demo-1"), json!("lp-demo-2")]);
    // A kill frees a number; the next spawn takes the lowest free one.
    let g = send(&r, "DELETE", "/v1/instances/lp-demo-1", None, &[]).await;
    assert_eq!(g.json()["state"], "gone");
    let g = spawn(json!({"snapshot": "lp-demo", "auto_name": true})).await;
    assert_eq!(g.json()["name"], "lp-demo-1");
    // A reset keeps the name; an explicit name wins over `auto_name`.
    let g = send(&r, "POST", "/v1/instances/lp-demo-1/reset", None, &[]).await;
    assert_eq!(g.json()["name"], "lp-demo-1");
    let g = send(&r, "DELETE", "/v1/instances/lp-demo-2", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    let g = spawn(json!({"snapshot": "lp-demo", "auto_name": true, "name": "x"})).await;
    assert_eq!(g.json()["name"], "x");
    // An unnamed snapshot numbers `srv-<n>`.
    let mut unnamed = crate::daemon::fake::snapshot();
    unnamed.manifest.remove("name");
    unnamed
        .manifest
        .insert("id".into(), json!("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4Z"));
    fake.state().snapshots = vec![unnamed];
    let g = spawn(json!({"snapshot": "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4Z", "auto_name": true})).await;
    assert_eq!(g.json()["name"], "srv-1");
    assert_eq!(g.json().get("snapshot_name"), None);
}

#[tokio::test]
async fn logs_stream_ndjson_from_an_offset_and_errors_before_the_first_line() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "name": "a"})),
        &[],
    )
    .await;
    let g = send(&r, "GET", "/v1/instances/a/logs", None, &[]).await;
    assert_eq!(g.headers["content-type"], NDJSON);
    let lines = g.lines();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0],
        json!({"offset": 0, "next": 30, "text": "[00:00:01 INFO]: Done (1.0s)!"})
    );
    let g = send(&r, "GET", "/v1/instances/a/logs?from=30", None, &[]).await;
    assert_eq!(g.lines().len(), 2);
    let g = send(&r, "GET", "/v1/instances/nope/logs", None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let g = send(&r, "GET", "/v1/instances/a/logs?from=x", None, &[]).await;
    assert_eq!(g.code(), "invalid_argument");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_followed_log_ends_when_its_client_goes_away() {
    let fake = FakeBackend::new();
    fake.state()
        .instances
        .push(crate::daemon::fake::instance(1, Some("a".into()), SNAPSHOT_ID));
    let activity = Arc::new(Activity::default());
    let (addr, server) = serve_tcp(&fake, activity.clone()).await;
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /v1/instances/a/logs?follow=true HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    read_until(&mut s, "left").await;
    assert!(
        !activity.idle_for(Duration::ZERO),
        "a streaming response is in flight"
    );
    drop(s);
    // The keepalive's failed write ends the stream; the request is no longer in flight.
    let t = Instant::now();
    while !activity.idle_for(Duration::ZERO) {
        assert!(t.elapsed() < Duration::from_secs(10), "the follow never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
}

#[test]
fn error_responses_carry_the_status_body_and_retry_after() {
    let r = ApiError(PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "pool".into(),
        need: 2,
        available: 1,
        retry_after_s: 7,
    })
    .into_response();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[header::RETRY_AFTER], "7");
    // Other 503s (infra) default to one second; non-503s have none.
    let r = ApiError(PropelError::InfraKvmEntryFailed { message: "x".into() }).into_response();
    assert_eq!(r.headers()[header::RETRY_AFTER], "1");
    let r = ApiError(PropelError::Internal("x".into())).into_response();
    assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(r.headers().get(header::RETRY_AFTER).is_none());
    let mut h = HeaderMap::new();
    assert!(!wants_ndjson(&h));
    h.insert(
        header::ACCEPT,
        HeaderValue::from_static("application/x-ndjson; q=1"),
    );
    assert!(wants_ndjson(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn blocking_work_whose_request_went_away_stays_in_flight_until_it_returns() {
    // A client that leaves mid-call drops the handler (and its guard), not the blocking call:
    // idle exit must still see it until it returns.
    let fake = FakeBackend::new();
    let activity = Arc::new(Activity::default());
    let app = App {
        backend: fake,
        activity: activity.clone(),
    };
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (started_tx, started) = tokio::sync::oneshot::channel::<()>();
    let handler = tokio::spawn(async move {
        blocking(&app, move |_| {
            let _ = started_tx.send(());
            let _ = wait.recv();
            Ok(())
        })
        .await
    });
    started.await.unwrap();
    handler.abort();
    let _ = handler.await;
    assert!(!activity.idle_for(Duration::ZERO), "the blocking call still runs");
    release.send(()).unwrap();
    let t = Instant::now();
    while !activity.idle_for(Duration::ZERO) {
        assert!(t.elapsed() < Duration::from_secs(10), "the call never ended");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn activity_counts_requests_in_flight() {
    let a = Arc::new(Activity::default());
    assert!(a.idle_for(Duration::ZERO));
    assert!(!a.idle_for(Duration::from_secs(3600)), "it just started");
    let g = InFlight::new(&a);
    assert!(!a.idle_for(Duration::ZERO));
    drop(g);
    assert!(a.idle_for(Duration::ZERO));
}

#[tokio::test]
async fn volume_routes_create_list_inspect_and_refuse_removing_one_attached() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(&r, "GET", "/v1/volumes", None, &[]).await;
    assert_eq!((g.status, g.json()), (StatusCode::OK, json!([])));
    let g = send(
        &r,
        "POST",
        "/v1/volumes",
        Some(json!({"from_snapshot": "lp-demo", "name": "smp", "size_mib": 4096})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED);
    let v = g.json();
    assert_eq!(
        (v["name"].as_str(), v["generation"].as_u64()),
        (Some("smp"), Some(0))
    );
    assert_eq!(v["bytes"], 4096u64 << 20);
    assert_eq!(v["cloned_from"]["snapshot"], SNAPSHOT_ID);
    let id = v["id"].as_str().unwrap().to_owned();
    // A name twice, a bad name, an unknown snapshot, an unknown field.
    for (body, status, code) in [
        (
            json!({"from_snapshot": "lp-demo", "name": "smp"}),
            StatusCode::CONFLICT,
            "name_conflict",
        ),
        (
            json!({"from_snapshot": "lp-demo", "name": "vol_x"}),
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"from_snapshot": "nope"}),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({"from_snapshot": "lp-demo", "size": 1}),
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
    ] {
        let g = send(&r, "POST", "/v1/volumes", Some(body.clone()), &[]).await;
        assert_eq!((g.status, g.code().as_str()), (status, code), "{body}");
    }
    let g = send(&r, "GET", "/v1/volumes/smp", None, &[]).await;
    assert_eq!(g.json()["id"], id.as_str());
    assert_eq!(
        send(&r, "GET", "/v1/volumes/nope", None, &[]).await.status,
        StatusCode::NOT_FOUND
    );
    // Attached: the volume is in use until its instance is killed, and the kill keeps it.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "volume": "smp"})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED);
    let ins = g.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(g.json()["volume"], id.as_str());
    let g = send(&r, "DELETE", "/v1/volumes/smp", None, &[]).await;
    assert_eq!((g.status, g.code().as_str()), (StatusCode::CONFLICT, "in_use"));
    assert_eq!(g.json()["error"]["details"]["dependents"], json!([ins]));
    assert_eq!(
        send(&r, "DELETE", &format!("/v1/instances/{ins}"), None, &[])
            .await
            .status,
        StatusCode::OK
    );
    let g = send(&r, "GET", "/v1/volumes/smp", None, &[]).await;
    assert_eq!(
        (g.status, g.json()["lease"].clone()),
        (StatusCode::OK, Value::Null)
    );
    let g = send(&r, "DELETE", "/v1/volumes/smp", None, &[]).await;
    assert_eq!(g.json(), json!({"id": id, "instances_removed": []}));
    assert_eq!(
        send(&r, "GET", "/v1/volumes/smp", None, &[]).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn delete_volume_force_removes_the_instance_attached() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "volume": "w"})),
        &[],
    )
    .await;
    let ins = g.json()["id"].as_str().unwrap().to_owned();
    let g = send(&r, "DELETE", "/v1/volumes/w?force=true", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.json()["instances_removed"], json!([ins]));
    assert!(fake.state().instances.is_empty());
    let g = send(&r, "DELETE", "/v1/volumes/w?forse=1", None, &[]).await;
    assert_eq!(g.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn hibernate_streams_its_phases_and_wake_brings_the_instance_back() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "volume": "w"})),
        &[],
    )
    .await;
    let ins = g.json()["id"].as_str().unwrap().to_owned();
    // A volume-backed instance refuses a reset.
    let g = send(&r, "POST", &format!("/v1/instances/{ins}/reset"), None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::CONFLICT, "durable_ineligible")
    );
    assert!(
        g.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--volume w")
    );
    // Players connected: refused, unless kicking.
    fake.state().players.insert(ins.clone(), 2);
    let uri = format!("/v1/instances/{ins}/hibernate");
    let g = send(&r, "POST", &uri, None, &[]).await;
    assert_eq!((g.status, g.code().as_str()), (StatusCode::CONFLICT, "in_use"));
    let g = send(
        &r,
        "POST",
        &uri,
        Some(json!({"players": "kick"})),
        &[("accept", NDJSON)],
    )
    .await;
    assert_eq!(g.headers[header::CONTENT_TYPE], NDJSON);
    let lines = g.lines();
    let phases: Vec<&str> = lines.iter().filter_map(|l| l["phase"].as_str()).collect();
    assert_eq!(
        phases,
        [
            "prep", "drain", "flush", "pause", "snapshot", "compress", "commit"
        ]
    );
    let last = lines.last().unwrap();
    assert_eq!(
        (last["event"].as_str(), last["instance"]["state"].as_str()),
        (Some("result"), Some("asleep"))
    );
    // Asleep: listed (without `all` too), and hibernating again is refused: it isn't ready.
    let g = send(&r, "GET", "/v1/instances", None, &[]).await;
    assert_eq!(g.json()[0]["state"], "asleep");
    let g = send(&r, "POST", &uri, None, &[("accept", NDJSON)]).await;
    let last = g.lines().last().unwrap().clone();
    assert_eq!(
        (last["event"].as_str(), last["error"]["code"].as_str()),
        (Some("error"), Some("durable_ineligible"))
    );
    let g = send(
        &r,
        "POST",
        &format!("/v1/instances/{ins}/wake"),
        Some(json!({"clock_offset_ms": 604_800_000})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(
        (g.json()["id"].as_str(), g.json()["state"].as_str()),
        (Some(ins.as_str()), Some("ready"))
    );
    let v = send(&r, "GET", "/v1/volumes/w", None, &[]).await.json();
    assert_eq!(
        (v["generation"].as_u64(), v["lease"]["instance"].as_str()),
        (Some(2), Some(ins.as_str()))
    );
    // Waking an awake instance is the same instance, with no second restore.
    let g = send(&r, "POST", &format!("/v1/instances/{ins}/wake"), None, &[]).await;
    assert_eq!(g.json()["id"], ins.as_str());
    assert_eq!(fake.state().wakes, 1);
    // An instance without a volume can't hibernate, and a bad body is a 400.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo"})),
        &[],
    )
    .await;
    let plain = g.json()["id"].as_str().unwrap().to_owned();
    let g = send(&r, "POST", &format!("/v1/instances/{plain}/hibernate"), None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::CONFLICT, "durable_ineligible")
    );
    let g = send(
        &r,
        "POST",
        &format!("/v1/instances/{plain}/hibernate"),
        Some(json!({"players": "stay"})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::BAD_REQUEST);
    // Nor wake: it is never asleep.
    let g = send(&r, "POST", &format!("/v1/instances/{plain}/wake"), None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(&r, "POST", "/v1/instances/nope/wake", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn wake_on_join_policies_are_set_at_spawn_and_by_put() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    // `wake` needs a volume, and is validated.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "wake": {"on_join": false}})),
        &[],
    )
    .await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "volume": "w", "wake": {"hold_ms": 10}})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::BAD_REQUEST);
    assert!(g.json()["error"]["message"].as_str().unwrap().contains("hold_ms"));
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "volume": "w",
            "wake": {"known_players": ["Alice"]}})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED, "{:?}", g.json());
    let i = g.json();
    let ins = i["id"].as_str().unwrap().to_owned();
    assert_eq!(i["wake"]["policy"]["known_players"], json!(["Alice"]));
    assert!(i["wake"].get("gateway").is_none(), "no gateway while it runs");
    // Asleep: its gateway answers on the game port's address.
    let g = send(&r, "POST", &format!("/v1/instances/{ins}/hibernate"), None, &[]).await;
    let asleep = g.json();
    assert_eq!(asleep["state"], "asleep");
    assert_eq!(asleep["wake"]["gateway"], i["ports"][0]["host"]);
    let h = send(&r, "GET", "/v1/health", None, &[]).await.json();
    assert_eq!(
        (h["slots"]["asleep"].as_u64(), h["max_asleep"].as_u64()),
        (Some(1), Some(64))
    );
    // Turned off: no gateway; on again with a body that isn't a policy: 400.
    let uri = format!("/v1/instances/{ins}/wake");
    let g = send(&r, "PUT", &uri, Some(json!({"on_join": false})), &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.json()["wake"]["policy"]["on_join"], false);
    assert!(g.json()["wake"].get("gateway").is_none());
    let g = send(&r, "PUT", &uri, Some(json!({"on_join": true, "holdms": 1})), &[]).await;
    assert_eq!(g.status, StatusCode::BAD_REQUEST);
    let g = send(
        &r,
        "PUT",
        &uri,
        Some(json!({"known_players": ["not a name"]})),
        &[],
    )
    .await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(&r, "PUT", &uri, Some(json!({})), &[]).await;
    assert_eq!(g.json()["wake"]["gateway"], i["ports"][0]["host"]);
    // An instance without a volume has no wake policy; an unknown one is 404.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo"})),
        &[],
    )
    .await;
    let plain = g.json()["id"].as_str().unwrap().to_owned();
    let g = send(
        &r,
        "PUT",
        &format!("/v1/instances/{plain}/wake"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::CONFLICT, "durable_ineligible")
    );
    let g = send(&r, "PUT", "/v1/instances/nope/wake", Some(json!({})), &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    // Found as `GET` finds it: a prefix too short to be one is no match.
    let g = send(&r, "PUT", "/v1/instances/ins_/wake", Some(json!({})), &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    // Woken: the policy stays, the gateway goes.
    let g = send(&r, "POST", &uri, None, &[]).await;
    assert_eq!(g.json()["state"], "ready");
    assert!(g.json()["wake"].get("gateway").is_none());
}

#[tokio::test]
async fn plugins_route_loads_uploaded_jars() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let spawn = json!({"snapshot": "lp-demo", "name": "a"});
    send(&r, "POST", "/v1/instances", Some(spawn), &[]).await;
    let blob = |body: &[u8]| {
        let sha = Sha256Hex::of(body);
        fake.state().blobs.insert(sha, body.to_vec());
        sha.to_string()
    };
    let (jar, conf) = (blob(b"jar"), blob(b"x: 1"));
    let post = |id: &str, body: Value| {
        let path = format!("/v1/instances/{id}/plugins");
        let r = &r;
        async move { send(r, "POST", &path, Some(body), &[]).await }
    };
    // Either form of a digest.
    let g = post(
        "a",
        json!({"plugins": [{"sha256": format!("sha256:{jar}"), "file_name": "Foo.jar"}],
            "files": [{"sha256": conf, "dest": "plugins/Foo/config.yml"}]}),
    )
    .await;
    assert_eq!(g.status, StatusCode::OK);
    let want = json!({"loaded": [{"name": "Foo", "version": "1"}], "problems": [], "duration_ms": 1});
    assert_eq!(g.json(), want);

    let foo = json!({"sha256": jar, "file_name": "Foo.jar"});
    let file = |dest: &str| json!({"plugins": [foo], "files": [{"sha256": conf, "dest": dest}]});
    let named = |name: &str| json!({"plugins": [{"sha256": jar, "file_name": name}]});
    for (body, why) in [
        (json!({"plugins": []}), "no plugin"),
        (named("Foo.zip"), "plain file name"),
        (named("../Foo.jar"), "plain file name"),
        (named(""), "plain file name"),
        (file("server.properties"), "isn't in plugins/"),
        (
            json!({"plugins": [{"sha256": "abc", "file_name": "Foo.jar"}]}),
            "64 hex digits",
        ),
        (json!({"plugins": [foo], "unload": ["Bar"]}), "unload"),
        (json!({"plugins": [foo], "timeout_ms": 0}), "between 1 and 600000"),
        (
            json!({"plugins": [foo], "timeout_ms": 600_001}),
            "between 1 and 600000",
        ),
    ] {
        let g = post("a", body).await;
        assert_eq!(
            (g.status, g.code()),
            (StatusCode::BAD_REQUEST, "invalid_argument".into())
        );
        let m = g.json()["error"]["message"].as_str().unwrap().to_owned();
        assert!(m.contains(why), "{m}");
    }
    // A jar nobody uploaded, and nobody's instance.
    let gone = json!({"plugins": [{"sha256": "0".repeat(64), "file_name": "Foo.jar"}]});
    let g = post("a", gone).await;
    assert_eq!((g.status, g.code()), (StatusCode::NOT_FOUND, "not_found".into()));
    assert_eq!(g.json()["error"]["details"]["kind"], "blob");
    let g = post("nope", named("Foo.jar")).await;
    assert_eq!(g.json()["error"]["details"]["kind"], "running instance");
    // One on a volume.
    let spawn = json!({"snapshot": "lp-demo", "name": "v", "volume": "world"});
    send(&r, "POST", "/v1/instances", Some(spawn), &[]).await;
    let g = post("v", named("Foo.jar")).await;
    assert_eq!(
        (g.status, g.code()),
        (StatusCode::CONFLICT, "durable_ineligible".into())
    );
    let failed = PropelError::PluginLoadFailed {
        message: "Foo didn't enable".into(),
        log_tail: vec!["at Foo".into()],
    };
    fake.state().fail.insert("load_plugins", failed);
    let g = post("a", named("Foo.jar")).await;
    assert_eq!(
        (g.status, g.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "plugin_load_failed".into())
    );
    assert_eq!(g.json()["error"]["details"]["log_tail"][0], "at Foo");
}

#[tokio::test]
async fn checkpoint_route_snapshots_in_place_and_forks() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "name": "a"})),
        &[],
    )
    .await;
    let old = g.json();
    fake.state()
        .players
        .insert(old["id"].as_str().unwrap().to_owned(), 2);
    // An empty body is the defaults: an auto name, no forks.
    let g = send(&r, "POST", "/v1/instances/a/checkpoint", None, &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    let v = g.json();
    assert_eq!(v["snapshot"]["name"], "lp-demo-snap-1");
    assert_eq!(v["snapshot"]["lineage"]["kind"], "checkpoint");
    assert_eq!(v["snapshot"]["lineage"]["instance"], old["id"]);
    assert_eq!(v["transferred"], 2);
    assert_eq!(
        (&v["instance"]["slot"], &v["instance"]["ports"]),
        (&old["slot"], &old["ports"])
    );
    assert_eq!(v["instance"]["name"], "a");
    assert_eq!(v["forks"], json!([]));
    assert!(v.get("fork_error").is_none());
    assert_eq!(fake.state().last_checkpoint, Some(CheckpointRequest::default()));
    // A name and a fork; the fork restores the new snapshot.
    let g = send(
        &r,
        "POST",
        "/v1/instances/a/checkpoint",
        Some(json!({"name": "midgame", "spawn": 1})),
        &[],
    )
    .await;
    let v = g.json();
    assert_eq!(v["snapshot"]["name"], "midgame");
    assert_eq!(v["forks"][0]["name"], "midgame-1");
    assert_eq!(v["forks"][0]["snapshot"], v["snapshot"]["id"]);
    // Without a successor the instance ends with its snapshot, which can be spawned by name.
    let path = "/v1/instances/midgame-1/checkpoint";
    let body = json!({"name": "layer", "restore_successor": false});
    let g = send(&r, "POST", path, Some(body), &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    let v = g.json();
    assert_eq!(v["snapshot"]["name"], "layer");
    assert!(v.get("instance").is_none(), "{v}");
    let g = send(&r, "GET", "/v1/instances/midgame-1", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    let spawn = json!({"snapshot": "layer", "name": "from-layer"});
    let g = send(&r, "POST", "/v1/instances", Some(spawn), &[]).await;
    assert_eq!(
        (g.status, &g.json()["snapshot"]),
        (StatusCode::CREATED, &v["snapshot"]["id"])
    );
    // Refusals: a bad body, a bad name, too many forks, a missing instance.
    for (body, code) in [
        (json!({"bogus": 1}), "invalid_argument"),
        (json!({"name": "no spaces"}), "invalid_argument"),
        (json!({"spawn": 65}), "invalid_argument"),
    ] {
        let g = send(&r, "POST", "/v1/instances/a/checkpoint", Some(body), &[]).await;
        assert_eq!((g.status, g.code().as_str()), (StatusCode::BAD_REQUEST, code));
    }
    let g = send(&r, "POST", "/v1/instances/nope/checkpoint", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    // A volume-backed instance: 409 durable_ineligible.
    send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "name": "w", "volume": "world"})),
        &[],
    )
    .await;
    let g = send(&r, "POST", "/v1/instances/w/checkpoint", None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::CONFLICT, "durable_ineligible")
    );
}

#[tokio::test]
async fn a_snapshots_clock_takes_no_offset() {
    let r = app(&FakeBackend::new());
    let body = json!({"snapshot": "lp-demo", "clock_from": "snapshot"});
    let g = send(&r, "POST", "/v1/instances", Some(body), &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    assert_eq!(g.json()["clock"]["from"], "snapshot");
    let body = json!({"snapshot": "lp-demo", "clock_from": "snapshot", "clock_offset_ms": 5});
    let g = send(&r, "POST", "/v1/instances", Some(body), &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let why = g.json()["error"]["message"].to_string();
    assert!(why.contains("doesn't go with clock_offset_ms"), "{why}");
}

/// An owner follows the instance to its successors, whatever snapshot they are on; a
/// checkpoint's forks are nobody's.
#[tokio::test]
async fn an_owner_follows_its_instance() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let spawn = |owner: &str| json!({"snapshot": "lp-demo", "name": "a", "owner": owner});
    let g = send(&r, "POST", "/v1/instances", Some(spawn("Not a name")), &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(&r, "POST", "/v1/instances", Some(spawn("box")), &[]).await;
    assert_eq!(g.json()["owner"], "box");
    let g = send(&r, "POST", "/v1/instances/a/reset", None, &[]).await;
    assert_eq!(g.json()["owner"], "box");
    let body = json!({"name": "mark", "spawn": 1});
    let g = send(&r, "POST", "/v1/instances/a/checkpoint", Some(body), &[]).await;
    let v = g.json();
    assert_eq!(v["instance"]["snapshot_name"], "mark");
    assert_eq!(v["instance"]["owner"], "box");
    assert_eq!(v["forks"][0].get("owner"), None);

    // A volume's instance keeps it asleep and awake.
    let body = json!({"snapshot": "lp-demo", "name": "w", "volume": "world", "owner": "box"});
    send(&r, "POST", "/v1/instances", Some(body), &[]).await;
    for verb in ["hibernate", "wake"] {
        let g = send(&r, "POST", &format!("/v1/instances/w/{verb}"), None, &[]).await;
        assert!(g.status.is_success(), "{verb}: {}", g.json());
        let g = send(&r, "GET", "/v1/instances/w", None, &[]).await;
        assert_eq!(g.json()["owner"], "box", "{verb}");
    }
}

#[tokio::test]
async fn metadata_route_puts_and_versions() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "name": "a", "metadata": {"team": "red"}})),
        &[],
    )
    .await;
    let id = g.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(fake.state().metadata[&id], (json!({"team": "red"}), 1));
    let g = send(
        &r,
        "PUT",
        "/v1/instances/a/metadata",
        Some(json!({"team": "blue"})),
        &[],
    )
    .await;
    assert_eq!((g.status, g.json()), (StatusCode::OK, json!({"version": 2})));
    assert_eq!(fake.state().metadata[&id], (json!({"team": "blue"}), 2));
    // An empty body is `{}`; any JSON value is metadata.
    let g = send(&r, "PUT", "/v1/instances/a/metadata", None, &[]).await;
    assert_eq!(g.json(), json!({"version": 3}));
    assert_eq!(fake.state().metadata[&id].0, json!({}));
    // Too big: invalid_argument, on PUT and on spawn.
    let big = json!({"x": "y".repeat(64 << 10)});
    let g = send(&r, "PUT", "/v1/instances/a/metadata", Some(big.clone()), &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo", "metadata": big})),
        &[],
    )
    .await;
    assert_eq!(g.code(), "invalid_argument");
    // Not JSON: refused before the backend.
    let g = raw(
        &r,
        "PUT",
        "/v1/instances/a/metadata",
        "{",
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(g.code(), "invalid_argument");
    // Exited: in_use (409); missing: 404.
    fake.state()
        .exited
        .push(crate::daemon::fake::instance(9, Some("gone".into()), SNAPSHOT_ID));
    let g = send(&r, "PUT", "/v1/instances/gone/metadata", Some(json!({})), &[]).await;
    assert_eq!((g.status, g.code().as_str()), (StatusCode::CONFLICT, "in_use"));
    let g = send(&r, "PUT", "/v1/instances/nope/metadata", Some(json!({})), &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn network_routes_create_list_inspect_and_delete_a_group() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let g = send(&r, "GET", "/v1/networks", None, &[]).await;
    assert_eq!((g.status, g.json()), (StatusCode::OK, json!([])));
    for name in ["proxy", "lobby"] {
        let g = send(
            &r,
            "POST",
            "/v1/instances",
            Some(json!({"snapshot": "lp-demo", "name": name})),
            &[],
        )
        .await;
        assert_eq!(g.status, StatusCode::CREATED);
    }
    let body = json!({"name": "hub", "members": [
        {"instance": "proxy", "role": "proxy"},
        {"instance": "lobby", "role": "backend", "service": "lobby"}]});
    let g = send(&r, "POST", "/v1/networks", Some(body.clone()), &[]).await;
    assert_eq!(g.status, StatusCode::CREATED);
    let n = g.json();
    assert_eq!(n["name"], "hub");
    assert_eq!(n["members"][1]["address"], "172.16.1.1:25565");
    assert_eq!(n["members"][0]["slot"], 0);
    assert_eq!(n["members"][1]["slot"], 1);
    let id = n["id"].as_str().unwrap().to_owned();
    // A name twice, a missing instance, a backend without a service, an unknown field.
    for (body, status, code) in [
        (body.clone(), StatusCode::CONFLICT, "name_conflict"),
        (
            json!({"name": "x", "members": [{"instance": "nope", "role": "proxy"},
                {"instance": "lobby", "role": "backend", "service": "l"}]}),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({"name": "x", "members": [{"instance": "proxy", "role": "proxy"},
                {"instance": "lobby", "role": "backend"}]}),
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"name": "x", "members": [], "z": 1}),
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
    ] {
        let g = send(&r, "POST", "/v1/networks", Some(body.clone()), &[]).await;
        assert_eq!((g.status, g.code().as_str()), (status, code), "{body}");
    }
    let g = send(&r, "GET", "/v1/networks", None, &[]).await;
    assert_eq!(g.json().as_array().unwrap().len(), 1);
    let g = send(&r, "GET", "/v1/networks/hub", None, &[]).await;
    assert_eq!(g.json()["id"], id.as_str());
    // A unique id prefix resolves; one two networks share is ambiguous (400).
    for name in ["proxy2", "lobby2"] {
        let g = send(
            &r,
            "POST",
            "/v1/instances",
            Some(json!({"snapshot": "lp-demo", "name": name})),
            &[],
        )
        .await;
        assert_eq!(g.status, StatusCode::CREATED);
    }
    let g = send(
        &r,
        "POST",
        "/v1/networks",
        Some(json!({"name": "hub2", "members": [
            {"instance": "proxy2", "role": "proxy"},
            {"instance": "lobby2", "role": "backend", "service": "lobby"}]})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED);
    let id2 = g.json()["id"].as_str().unwrap().to_owned();
    let shared = id.bytes().zip(id2.bytes()).take_while(|(a, b)| a == b).count();
    assert!(shared >= "net_".len() + 4, "{id} {id2}");
    let g = send(&r, "GET", &format!("/v1/networks/{}", &id[..shared]), None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(&r, "GET", &format!("/v1/networks/{}", &id[..=shared]), None, &[]).await;
    assert_eq!(g.json()["id"], id.as_str());
    let g = send(&r, "DELETE", "/v1/networks/hub2", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    // Killing a member takes its rules down: it is listed without a slot.
    let g = send(&r, "DELETE", "/v1/instances/lobby", None, &[]).await;
    assert_eq!(g.status, StatusCode::OK);
    let g = send(&r, "GET", &format!("/v1/networks/{id}"), None, &[]).await;
    assert_eq!(g.json()["members"][1]["slot"], Value::Null);
    let g = send(&r, "DELETE", "/v1/networks/hub", None, &[]).await;
    assert_eq!(
        (g.status, g.json()["id"].as_str()),
        (StatusCode::OK, Some(id.as_str()))
    );
    let g = send(&r, "GET", "/v1/networks/hub", None, &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let g = send(&r, "DELETE", "/v1/networks/hub", None, &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    let calls = fake.state().calls.clone();
    for c in [
        "create_network hub",
        "list_networks",
        "get_network hub",
        "delete_network hub",
    ] {
        assert!(calls.iter().any(|x| x == c), "{c}: {calls:?}");
    }
}

#[tokio::test]
async fn push_pull_and_remote_prune_go_to_the_object_store() {
    let fake = FakeBackend::new();
    let r = app(&fake);
    let h = send(&r, "GET", "/v1/health", None, &[]).await.json();
    assert_eq!(h["remote"]["store"], crate::daemon::fake::REMOTE_STORE);

    // Push records a ready remote tier; `drop_local` also drops the local tiers.
    let g = send(&r, "POST", "/v1/snapshots/lp-demo/push", Some(json!({})), &[]).await;
    assert_eq!(g.status, StatusCode::OK, "{:?}", g.body);
    let tiers = &g.json()["artifacts"]["mem"]["tiers"];
    assert_eq!(tiers["remote"]["state"], "ready");
    assert!(!tiers["disk"].is_null());
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/lp-demo/push",
        Some(json!({"drop": true})),
        &[],
    )
    .await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(&r, "POST", "/v1/snapshots/nope/push", Some(json!({})), &[]).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    // A live instance restoring from it keeps its local memory: 409.
    let g = send(
        &r,
        "POST",
        "/v1/instances",
        Some(json!({"snapshot": "lp-demo"})),
        &[],
    )
    .await;
    assert!(g.status.is_success(), "{:?}", g.body);
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/lp-demo/push",
        Some(json!({"drop_local": true})),
        &[],
    )
    .await;
    assert_eq!((g.status, g.code().as_str()), (StatusCode::CONFLICT, "in_use"));

    // Pull: 201 for a new snapshot, 200 for one already here; an empty `remote` is a 400.
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/pull",
        Some(json!({"remote": "snp_01JQB000000000000000000RMT"})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::CREATED, "{:?}", g.body);
    let tiers = &g.json()["artifacts"]["mem"]["tiers"];
    assert!(tiers["disk"].is_null() && tiers["remote"]["state"] == "ready");
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/pull",
        Some(json!({"remote": SNAPSHOT_ID, "chunks": true})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::OK);
    let g = send(&r, "POST", "/v1/snapshots/pull", Some(json!({"remote": ""})), &[]).await;
    assert_eq!(
        (g.status, g.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_argument")
    );
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/pull",
        Some(json!({"remote": "snp_01JQB000000000000000000NNE"})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    assert!(
        fake.state()
            .calls
            .iter()
            .any(|c| c == "pull_snapshot snp_01JQB000000000000000000RMT chunks=false")
    );

    // Remote GC: its own response; local-only flags with it are a 400.
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/prune",
        Some(json!({"remote": true, "dry_run": true})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::OK);
    let p: propel_proto::api::RemotePruneResponse = serde_json::from_slice(&g.body).unwrap();
    assert!(p.dry_run && p.removed[0].reason == "expired" && p.kept[0].reason == "leased");
    for bad in [
        json!({"remote": true, "keep_last": 2}),
        json!({"remote": true, "verify": true}),
        json!({"remote": true, "keep_stale": true}),
        json!({"remote": true, "grace_s": 60}),
    ] {
        let g = send(&r, "POST", "/v1/snapshots/prune", Some(bad), &[]).await;
        assert_eq!(g.code(), "invalid_argument");
    }

    // A daemon without a store refuses all three, a public URL pull aside.
    fake.state().remote_unset = true;
    assert!(
        send(&r, "GET", "/v1/health", None, &[])
            .await
            .json()
            .get("remote")
            .is_none()
    );
    for (uri, body) in [
        ("/v1/snapshots/lp-demo/push", json!({})),
        ("/v1/snapshots/pull", json!({"remote": SNAPSHOT_ID})),
        ("/v1/snapshots/prune", json!({"remote": true})),
    ] {
        let g = send(&r, "POST", uri, Some(body), &[]).await;
        assert_eq!(g.code(), "invalid_argument", "{uri}");
        assert!(
            g.json()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--remote-url")
        );
    }
    let url = "https://cdn.example.com/s/sha256-ab/snp_01JQB000000000000000000RMT";
    // A public URL needs the publisher trusted (its vmstate is restored as root).
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/pull",
        Some(json!({"remote": url})),
        &[],
    )
    .await;
    assert_eq!(g.code(), "invalid_argument");
    assert!(
        g.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("trust_publisher")
    );
    let g = send(
        &r,
        "POST",
        "/v1/snapshots/pull",
        Some(json!({"remote": url, "trust_publisher": true})),
        &[],
    )
    .await;
    assert_eq!(g.status, StatusCode::OK, "already pulled: {:?}", g.body);
}

/// A keepalive goes out only while nothing else waits to be written.
#[test]
fn a_keepalive_is_due_only_when_the_stream_is_drained() {
    let (tx, mut rx) = mpsc::channel::<Bytes>(4);
    assert!(idle(&tx));
    tx.try_send(Bytes::from_static(b"x\n")).unwrap();
    assert!(!idle(&tx));
    rx.try_recv().unwrap();
    assert!(idle(&tx));
}
