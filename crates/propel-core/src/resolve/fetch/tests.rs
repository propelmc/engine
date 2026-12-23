use super::*;
use crate::assets::download::tests::{Fake, Reply, http, ok, status};
use crate::resolve::Endpoints;
use crate::resolve::tests::{VANILLA, VANILLA_URL, paperclip};
use crate::store::Store;

const JAR_URL: &str = "https://fill.test/paper.jar";

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(&d.path().join("home"), &d.path().join("run"));
    (d, s)
}

fn resolver<'a>(h: &'a Http, store: &'a Store) -> Resolver<'a> {
    Resolver {
        http: h,
        store,
        endpoints: Endpoints::default(),
        backend: propel_proto::api::BackendId::Firecracker,
    }
}

/// A Paperclip bigger than [`TAIL`]: its download context first, then 300 KiB that don't
/// compress, so reading the context takes a range of its own.
fn big_paperclip() -> Vec<u8> {
    let ctx = format!("{}\t{VANILLA_URL}\tmojang_26.3.jar\n", Sha256Hex::of(VANILLA));
    let mut x = 0x1234_5678_u32;
    let noise: Vec<u8> = (0..300 << 10)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    crate::jar::tests::zip(&[
        (crate::jar::DOWNLOAD_CONTEXT, ctx.as_bytes(), true),
        ("noise", &noise, false),
    ])
}

fn check_of(b: &[u8]) -> Check {
    Check {
        sha256: Some(Sha256Hex::of(b)),
        size: Some(b.len() as u64),
        ..Check::default()
    }
}

fn ranges(t: &Fake) -> Vec<String> {
    t.log
        .lock()
        .unwrap()
        .iter()
        .flat_map(|(_, h)| h.iter().filter(|(k, _)| k == "range").map(|(_, v)| v.clone()))
        .collect()
}

#[test]
fn content_range_is_read_strictly() {
    assert_eq!(content_range("bytes 0-9/10"), Some((0, 9, 10)));
    assert_eq!(content_range(" bytes 5-5/6 "), Some((5, 5, 6)));
    for bad in [
        "bytes 9-0/10",
        "bytes 0-10/10",
        "bytes */10",
        "items 0-1/2",
        "bytes 0-1",
        "bytes a-1/2",
    ] {
        assert_eq!(content_range(bad), None, "{bad}");
    }
}

#[test]
fn a_paperclip_context_is_read_through_ranges() {
    let (_d, s) = store();
    let jar = big_paperclip();
    let t = Fake::with(vec![(JAR_URL.into(), vec![Reply::Ranged(jar.clone())])]);
    let h = http(t.clone());
    let got = resolver(&h, &s).peek_context(JAR_URL, &check_of(&jar)).unwrap();
    let Some(Peeked::Ranges(ctx)) = got else {
        panic!("{got:?}")
    };
    assert_eq!(ctx.sha256, Sha256Hex::of(VANILLA));
    assert_eq!(ctx.url, VANILLA_URL);
    // The tail, then the entry at the start: two ranges, and the jar isn't in the store.
    assert_eq!(ranges(&t), ["bytes=-131072", "bytes=0-65535"]);
    assert!(!s.blob(&Sha256Hex::of(&jar)).exists());

    // A small jar is all tail: one range.
    let small = paperclip(b"x");
    let t = Fake::with(vec![(JAR_URL.into(), vec![Reply::Ranged(small.clone())])]);
    let h = http(t.clone());
    let got = resolver(&h, &s).peek_context(JAR_URL, &check_of(&small)).unwrap();
    assert!(matches!(got, Some(Peeked::Ranges(_))), "{got:?}");
    assert_eq!(ranges(&t).len(), 1);

    // Unverified bytes never send the daemon anywhere but Mojang: the whole jar decides.
    for url in [
        "https://internal.example/server.jar",
        "https://piston-data.mojang.com.evil.test/server.jar",
        "http://piston-data.mojang.com/v1/objects/aa/server.jar",
    ] {
        let ctx = format!("{}\t{url}\tmojang_26.3.jar\n", Sha256Hex::of(VANILLA));
        let jar = crate::jar::tests::zip(&[(crate::jar::DOWNLOAD_CONTEXT, ctx.as_bytes(), true)]);
        let t = Fake::with(vec![(JAR_URL.into(), vec![Reply::Ranged(jar.clone())])]);
        let h = http(t);
        let got = resolver(&h, &s).peek_context(JAR_URL, &check_of(&jar)).unwrap();
        assert_eq!(got, None, "{url}");
    }
    assert!(mojang_download(VANILLA_URL));
    assert!(mojang_download(
        "https://launcher.mojang.com/v1/objects/aa/server.jar"
    ));
}

#[test]
fn a_range_answer_is_never_bigger_than_what_was_asked() {
    let jar = big_paperclip();
    let n = jar.len() as u64;
    let answer = |range: String, body: Vec<u8>| Reply::Ok(206, vec![("Content-Range", range)], body);
    let tail = (n - TAIL) as usize;
    let first = |t: &std::sync::Arc<Fake>| {
        let h = http(t.clone());
        let r = h.get(JAR_URL, &[("range", "bytes=-131072")]).unwrap();
        (h, r)
    };
    // The suffix asked for TAIL bytes: a bigger range (the whole jar), or one that doesn't end
    // at the end of the file, isn't used.
    for (range, body) in [
        (format!("bytes 0-{}/{n}", n - 1), jar.clone()),
        (format!("bytes 0-9/{n}"), jar[..10].to_vec()),
    ] {
        let t = Fake::with(vec![(JAR_URL.into(), vec![answer(range.clone(), body)])]);
        let (h, r) = first(&t);
        assert!(Ranged::from_tail(&h, JAR_URL, r, None).is_none(), "{range}");
    }
    // A later read whose answer is bigger than the block asked for fails it.
    let t = Fake::with(vec![(
        JAR_URL.into(),
        vec![
            answer(format!("bytes {tail}-{}/{n}", n - 1), jar[tail..].to_vec()),
            answer(format!("bytes 0-{}/{n}", n - 1), jar.clone()),
        ],
    )]);
    let (h, r) = first(&t);
    let mut r = Ranged::from_tail(&h, JAR_URL, r, None).unwrap();
    let e = r.read(&mut [0; 4]).unwrap_err();
    assert!(e.to_string().contains("not a partial answer"), "{e}");
}

#[test]
fn a_server_without_ranges_sends_the_whole_jar_which_is_kept() {
    let (_d, s) = store();
    let jar = paperclip(b"x");
    let t = Fake::with(vec![(JAR_URL.into(), vec![ok(&jar)])]);
    let h = http(t.clone());
    let got = resolver(&h, &s).peek_context(JAR_URL, &check_of(&jar)).unwrap();
    assert_eq!(got, Some(Peeked::Whole));
    assert!(s.blob(&Sha256Hex::of(&jar)).is_file());
    // The wrong bytes are refused like any download's.
    let (_d, s) = store();
    let t = Fake::with(vec![(JAR_URL.into(), vec![ok(b"not it")])]);
    let h = http(t);
    let e = resolver(&h, &s)
        .peek_context(JAR_URL, &check_of(&jar))
        .unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::DownloadFailed, "{e}");
}

#[test]
fn a_peek_that_cant_read_the_context_leaves_it_to_the_whole_jar() {
    let (_d, s) = store();
    let jar = big_paperclip();
    let partial = |status: u16, range: &str, body: Vec<u8>| {
        Reply::Ok(status, vec![("Content-Range", range.into())], body)
    };
    for (reply, why) in [
        (status(404), "a status"),
        (Reply::Io, "a transport error"),
        (partial(206, "bytes 0-1/9", b"zz".to_vec()), "another length"),
        (
            partial(206, "bytes 0-9/999999", b"short".to_vec()),
            "a short body",
        ),
        (partial(206, "bogus", vec![]), "no range"),
        (Reply::BrokenBody(b"PK".to_vec()), "a 200 that broke off"),
        (Reply::Ok(206, vec![], vec![]), "no Content-Range"),
    ] {
        let t = Fake::with(vec![(JAR_URL.into(), vec![reply])]);
        let h = http(t);
        let got = resolver(&h, &s).peek_context(JAR_URL, &check_of(&jar)).unwrap();
        assert_eq!(got, None, "{why}");
    }
    // Ranges of something that isn't a Paperclip.
    let plain = crate::jar::tests::zip(&[("a", b"b", false)]);
    let t = Fake::with(vec![(JAR_URL.into(), vec![Reply::Ranged(plain.clone())])]);
    let h = http(t);
    assert_eq!(
        resolver(&h, &s).peek_context(JAR_URL, &check_of(&plain)).unwrap(),
        None
    );
}

#[test]
fn ranged_reads_fetch_lazily_and_give_up_after_a_few() {
    let file: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let t = Fake::with(vec![(JAR_URL.into(), vec![Reply::Ranged(file.clone())])]);
    let h = http(t.clone());
    let first = h.get(JAR_URL, &[("range", "bytes=-10")]).unwrap();
    let mut r = Ranged::from_tail(&h, JAR_URL, first, None).unwrap();
    assert_eq!(r.seek(SeekFrom::End(0)).unwrap(), 1_000_000);
    let mut b = [0u8; 10];
    r.seek(SeekFrom::End(-10)).unwrap();
    r.read_exact(&mut b).unwrap();
    assert_eq!(b, file[999_990..]);
    assert_eq!(r.read(&mut b).unwrap(), 0, "at the end");
    // A read across blocks fetches each.
    r.seek(SeekFrom::Start(65_530)).unwrap();
    r.read_exact(&mut b).unwrap();
    assert_eq!(b, file[65_530..65_540]);
    assert_eq!(ranges(&t), ["bytes=-10", "bytes=65530-131065"]);
    r.seek(SeekFrom::Current(-20)).unwrap();
    r.read_exact(&mut b).unwrap();
    assert_eq!(b, file[65_520..65_530]);
    for at in [300_000, 500_000] {
        r.seek(SeekFrom::Start(at)).unwrap();
        r.read_exact(&mut b).unwrap();
    }
    r.seek(SeekFrom::Start(900_000)).unwrap();
    let e = r.read_exact(&mut b).unwrap_err();
    assert!(e.to_string().contains("more than 4 range reads"), "{e}");
    assert!(r.seek(SeekFrom::Current(-1_000_000)).is_err());
    // A length the caller knows must be the file's.
    let first = h.get(JAR_URL, &[("range", "bytes=-10")]).unwrap();
    assert!(Ranged::from_tail(&h, JAR_URL, first, Some(5)).is_none());

    // A server that answers a later range with the wrong one.
    let t = Fake::with(vec![(
        JAR_URL.into(),
        vec![
            Reply::Ranged(file.clone()),
            Reply::Ok(
                206,
                vec![("Content-Range", "bytes 0-1/1000000".into())],
                vec![1, 2],
            ),
        ],
    )]);
    let h = http(t);
    let first = h.get(JAR_URL, &[("range", "bytes=-10")]).unwrap();
    let mut r = Ranged::from_tail(&h, JAR_URL, first, None).unwrap();
    r.seek(SeekFrom::Start(10)).unwrap();
    let e = r.read_exact(&mut b).unwrap_err();
    assert!(e.to_string().contains("not a partial answer"), "{e}");
}

#[test]
fn fetch_all_downloads_side_by_side_in_queue_order() {
    let (_d, s) = store();
    let bodies: Vec<Vec<u8>> = (0..9u8).map(|i| vec![i; 100 + usize::from(i)]).collect();
    let url = |i: usize| format!("https://cdn.test/{i}.jar");
    let t = Fake::with((0..9).map(|i| (url(i), vec![ok(&bodies[i])])).collect());
    let h = http(t.clone());
    let mut f = Fetches::default();
    for (i, b) in bodies.iter().enumerate().take(8) {
        f.want(&s, &url(i), check_of(b));
    }
    // Queued or stored already: not again.
    f.want(&s, "https://mirror.test/0.jar", check_of(&bodies[0]));
    let tofu = f.add(&url(8), Check::default());
    assert_eq!((tofu, f.downloads), (8, 9));
    let mut seen = Vec::new();
    let got = resolver(&h, &s)
        .fetch_all(&f.jobs, &mut |m| seen.push(m))
        .unwrap();
    assert_eq!(got, bodies.iter().map(|b| Sha256Hex::of(b)).collect::<Vec<_>>());
    seen.sort();
    let mut want: Vec<_> = (0..9).map(|i| format!("downloading {}", url(i))).collect();
    want.sort();
    assert_eq!(seen, want);
    assert_eq!(t.urls().len(), 9);
    let mut f = Fetches::default();
    f.want(&s, &url(0), check_of(&bodies[0]));
    assert!(f.jobs.is_empty() && f.downloads == 0, "stored");
    assert!(resolver(&h, &s).fetch_all(&[], &mut |_| {}).unwrap().is_empty());
}

#[test]
fn fetch_all_fails_with_the_first_failure_in_queue_order() {
    let (_d, s) = store();
    let t = Fake::with(vec![
        ("https://cdn.test/a".into(), vec![ok(b"a")]),
        ("https://cdn.test/b".into(), vec![ok(b"not b")]),
        ("https://cdn.test/c".into(), vec![status(404)]),
    ]);
    let h = http(t);
    let mut f = Fetches::default();
    f.want(&s, "https://cdn.test/a", check_of(b"a"));
    f.want(&s, "https://cdn.test/b", check_of(b"b"));
    f.want(&s, "https://cdn.test/c", check_of(b"c"));
    let e = resolver(&h, &s).fetch_all(&f.jobs, &mut |_| {}).unwrap_err();
    match e {
        PropelError::DownloadFailed { url, .. } => assert_eq!(url, "https://cdn.test/b"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_peeked_context_must_match_the_verified_jar() {
    let ctx = crate::jar::parse_download_context(&format!(
        "{}\t{VANILLA_URL}\tmojang_26.3.jar\n",
        Sha256Hex::of(VANILLA)
    ))
    .unwrap();
    confirm(&ctx, Some(&ctx), JAR_URL).unwrap();
    let mut other = ctx.clone();
    other.sha256 = Sha256Hex([1; 32]);
    let e = confirm(&ctx, Some(&other), JAR_URL).unwrap_err().to_string();
    assert!(e.contains("differs from what its ranges said"), "{e}");
    assert!(confirm(&ctx, None, JAR_URL).is_err());
}
