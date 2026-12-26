use super::*;
use crate::manifest::tests::sample;
use crate::store::Store;
use crate::volume::VolumeOps;
use std::path::Path;

struct Copy;

impl VolumeOps for Copy {
    fn clone_image(&self, src: &Path, dst: &Path) -> Result<()> {
        std::fs::copy(src, dst).map(drop).map_err(PropelError::internal)
    }
    fn grow(&self, _img: &Path, _mib: u64) -> Result<()> {
        Ok(())
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    (d, store)
}

fn new_volume(_d: &tempfile::TempDir, store: &Store, name: &str) -> VolumeRecord {
    let img = store.image(&crate::digest::Digest::of(name.as_bytes()));
    std::fs::create_dir_all(store.images_dir()).unwrap();
    std::fs::write(&img, vec![1u8; 1 << 20]).unwrap();
    let mut t = sample();
    t.artifacts.images[1].path = img.display().to_string();
    t.artifacts.images[1].bytes = 1 << 20;
    volume::create(store, &t, Some(name), 8, &Copy).unwrap()
}

fn record(n: u32, state: InstanceState, vol: Option<&str>) -> Record {
    let mut i = crate::daemon::fake::instance(n, Some(format!("i{n}")), "snp_x");
    i.state = state;
    i.volume = vol.map(str::to_owned);
    Record {
        instance: i,
        holder_pid: 1,
        clock_offset_ms: 0,
        clock_from: Default::default(),
        inject_entropy: true,
        gateway_status: None,
        metadata: None,
        metadata_version: 0,
        queued: false,
        cold_boot: false,
    }
}

#[test]
fn reconcile_stops_every_unclean_instance_and_releases_every_lease() {
    let (d, store) = store();
    let a = new_volume(&d, &store, "a");
    let b = new_volume(&d, &store, "b");
    // `a` was written by a VM that died with the daemon; `b` went to sleep cleanly.
    let lease = volume::acquire(&store, &a.id).unwrap();
    lease.advance("ins_01JQ8000000000000000000001").unwrap();
    drop(lease);
    let live = record(1, InstanceState::Ready, Some(&a.id));
    let asleep = record(2, InstanceState::Asleep, Some(&b.id));
    let waking = record(3, InstanceState::Waking, Some(&b.id));
    let orphan = record(4, InstanceState::Asleep, Some("vol_01JQ9000000000000000000999"));
    let plain = record(5, InstanceState::Ready, None);
    for r in [&live, &asleep, &waking, &orphan, &plain] {
        instance::persist(&store, r).unwrap();
    }
    std::fs::create_dir_all(store.home.join("volumes/.staging-x")).unwrap();

    let (kept, released, stopped_n) = reconcile(&store);
    assert_eq!((released, stopped_n), (1, 2));
    let states: Vec<(String, InstanceState)> = kept
        .iter()
        .map(|r| (r.instance.id.clone(), r.instance.state))
        .collect();
    assert_eq!(
        states,
        [
            (live.instance.id.clone(), InstanceState::Stopped),
            (asleep.instance.id.clone(), InstanceState::Asleep),
            (waking.instance.id.clone(), InstanceState::Stopped),
        ]
    );
    // What it decided is what the next daemon reads; the orphan and the plain one are gone.
    let persisted: Vec<InstanceState> = instance::persisted(&store)
        .iter()
        .map(|r| r.instance.state)
        .collect();
    assert_eq!(
        persisted,
        [
            InstanceState::Stopped,
            InstanceState::Asleep,
            InstanceState::Stopped
        ]
    );
    let stopped_rec = &kept[0].instance;
    assert!(stopped_rec.ports.is_empty() && stopped_rec.pid.is_none());
    assert_eq!(volume::load(&store, &a.id).unwrap().lease, None);
    assert!(!store.home.join("volumes/.staging-x").exists());
    // A second reconcile has nothing more to do.
    assert_eq!(reconcile(&store).1, 0);
}

#[test]
fn concurrent_waiters_share_one_report() {
    let (tx, rx1) = mpsc::channel();
    let ctl = Ctl::new("vol_x".into(), tx);
    let rx2 = ctl.wait().unwrap();
    let rx3 = ctl.wait().unwrap();
    assert!(!ctl.pending());
    let i = crate::daemon::fake::instance(1, None, "snp_x");
    ctl.report(&Ok(i.clone()));
    for rx in [rx1, rx2, rx3] {
        assert_eq!(rx.recv().unwrap().unwrap(), i);
    }
    // Once reported, a waiter gets the instance as it is, not a channel.
    assert!(ctl.wait().is_none());
    ctl.report(&Err(PropelError::Internal("late".into())));
    let (tx, _rx) = mpsc::channel();
    *guard(&ctl.job) = Some(Job {
        req: HibernateRequest::default(),
        events: tx,
        off: Arc::default(),
    });
    assert!(ctl.pending());
}

/// A kill or a wake calls a hibernate off as long as its VM runs; from the pause on it leaves it be.
#[test]
fn a_hibernate_is_called_off_only_before_its_pause() {
    let (tx, _rx) = mpsc::channel();
    let ctl = Ctl::new("vol_x".into(), tx);
    assert!(
        ctl.call_off(Later::Kill) && ctl.call_off(Later::Wake),
        "none runs"
    );
    let begin = || {
        let off = Arc::new(AtomicBool::new(false));
        *guard(&ctl.hibernate) = Hibernate::Running {
            off: off.clone(),
            by: None,
        };
        off
    };
    use propel_proto::ErrorCode::{DurableIneligible, InUse, ServerBusy};
    // Whoever called it off is in its answer, a kill before a wake.
    for (later, says) in [
        (&[Later::Wake][..], InUse),
        (&[Later::Kill], DurableIneligible),
        (&[Later::Wake, Later::Kill], DurableIneligible),
        (&[Later::Kill, Later::Wake], DurableIneligible),
    ] {
        let off = begin();
        for l in later {
            assert!(ctl.call_off(*l) && off.load(Ordering::SeqCst), "its VM runs");
        }
        let e = with_cancel(off, || ctl.pausing().unwrap_err());
        assert!(e.to_string().contains("before the pause"), "{e}");
        assert_eq!(ctl.hibernate_ended("ins_x", e).code(), says, "{later:?}");
        assert!(
            matches!(*guard(&ctl.hibernate), Hibernate::None),
            "another may come"
        );
    }
    // Refused by itself, it says why.
    begin();
    let busy = PropelError::ServerBusy {
        id: "ins_x".into(),
        what: "answer".into(),
        after_ms: 1,
    };
    assert_eq!(ctl.hibernate_ended("ins_x", busy).code(), ServerBusy);
    let off = begin();
    with_cancel(off.clone(), || ctl.pausing().unwrap());
    for l in [Later::Kill, Later::Wake] {
        assert!(!ctl.call_off(l) && !off.load(Ordering::SeqCst));
    }
}

/// Its server crashed, or was killed, as the hibernate came: that is its answer, too.
#[test]
fn a_hibernate_that_comes_as_its_vm_ends_hears_why_that_ended() {
    let (tx, _rx) = mpsc::channel();
    let ctl = Ctl::new("vol_x".into(), tx);
    assert!(ctl.late("ins_x", None).is_none(), "none came");
    let lost = PropelError::RemoteFetchFailed {
        message: "the store is gone".into(),
        chunk: Some(7),
    };
    let killed = volume::not_ready("ins_x", InstanceState::Killing);
    for (why, says) in [(Some(lost.clone()), lost), (None, killed)] {
        let (events, _rx) = mpsc::channel();
        let off = Arc::new(AtomicBool::new(false));
        *guard(&ctl.hibernate) = Hibernate::Running {
            off: off.clone(),
            by: None,
        };
        *guard(&ctl.job) = Some(Job {
            req: HibernateRequest::default(),
            events,
            off,
        });
        let (_, answer) = ctl.late("ins_x", why).unwrap();
        assert_eq!(answer.unwrap_err(), says);
        assert!(!ctl.pending());
    }
}

#[test]
fn a_panic_in_an_instances_thread_is_an_error() {
    assert_eq!(caught("ins_x", || 1).unwrap(), 1);
    let e = caught("ins_x", || -> u8 { panic!("a test's panic") }).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
    assert!(e.to_string().contains("ins_x's thread panicked"), "{e}");
}

#[test]
fn a_stopped_record_drops_its_vm_and_keeps_the_error() {
    let mut r = record(1, InstanceState::Hibernating, Some("vol_x"));
    r.instance.uffd = Some(Default::default());
    let s = stopped(r.clone(), Some(&PropelError::FlushFailed { message: "m".into() }));
    assert_eq!(s.instance.state, InstanceState::Stopped);
    assert!(s.instance.ports.is_empty() && s.instance.pid.is_none() && s.instance.uffd.is_none());
    assert_eq!(
        s.instance.error.unwrap().code,
        propel_proto::ErrorCode::FlushFailed
    );
    assert_eq!(stopped(r, None).instance.error, None);
    assert_eq!(state_str(InstanceState::Asleep), "asleep");
}

#[test]
fn a_cold_boot_says_why_unless_nothing_ran_on_the_volume_yet() {
    let cold = WakePath::ColdBoot("the restore failed".into());
    assert_eq!(cold_boot_reason(&cold, 3).as_deref(), Some("the restore failed"));
    assert_eq!(cold_boot_reason(&cold, 0), None);
    let template = record(1, InstanceState::Ready, Some("vol_x"));
    let mut r = template.clone();
    r.instance.cold_boot_reason = cold_boot_reason(&cold, 3);
    assert_eq!(stopped(r, None).instance.cold_boot_reason, None, "no VM, no boot");
}

#[test]
fn a_kill_that_cannot_save_says_so_and_how_to_force_it() {
    let mut i = record(1, InstanceState::Ready, Some("vol_x")).instance;
    let no_answer = || PropelError::Internal("no answer".into());
    let e = unsaved(&i, no_answer(), None);
    assert_eq!(e.code(), propel_proto::ErrorCode::FlushFailed);
    assert!(
        e.to_string()
            .ends_with("i1's world could not be saved: internal error: no answer"),
        "{e}"
    );
    let m = runs_on(e).to_string();
    let hint = "no answer. So it is still running. `kill --force` saves what it can and stops it all the same; the \
                next start goes on from there";
    assert!(m.ends_with(hint), "{m}");
    // One without a name goes by its id; and of the machine's disk only that it is full.
    i.name = None;
    let on = |free| {
        let host = FsSpace { free, total: 1 << 40 };
        unsaved(&i, no_answer(), Some(host)).to_string()
    };
    assert!(on(0).contains(&format!("{}'s world", i.id)), "{}", on(0));
    let full = "no answer (the machine's disk is full: 3 MiB are free)";
    assert!(on(3 << 20).ends_with(full), "{}", on(3 << 20));
    assert!(on(HOST_ROOM).ends_with("no answer"), "{}", on(HOST_ROOM));
}

#[test]
fn what_a_guest_cannot_save_is_known_before_it_is_asked_to() {
    let asked = |unsaveable: Option<&str>| {
        use std::io::{BufRead, Write};
        let (host, guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let health = serde_json::json!({"uptime_ms": 1, "java": {"pid": 1, "state": "running", "exit_code": null},
            "mem": {"total": 1, "free": 1, "available": 1}, "ov_upper_bytes": 0, "unsaveable": unsaveable});
        std::thread::spawn(move || {
            let mut line = String::new();
            std::io::BufReader::new(&guest).read_line(&mut line).unwrap();
            assert!(line.contains(r#""op":"health""#), "{line}");
            writeln!(&guest, r#"{{"id":1,"ok":true,"result":{health}}}"#).unwrap();
        });
        can_save(&mut Control::on(host).unwrap(), &|| false)
    };
    asked(None).unwrap();
    let e = asked(Some("the volume is full")).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::FlushFailed);
    assert!(e.to_string().contains("the volume is full"), "{e}");
}

#[test]
fn a_volume_is_attached_to_its_live_or_sleeping_instance() {
    let mut t = Table::default();
    let (tx, _rx) = mpsc::channel();
    t.live.insert(
        "ins_a".into(),
        Live {
            recorder: Recorder::new(
                tempfile::tempdir().unwrap().path(),
                record(1, InstanceState::Ready, None),
            ),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            durable: Some(Arc::new(Ctl::new("vol_a".into(), tx))),
            ckpt: None,
            mds_frozen: false,
            server: super::super::plugins::ServerUse::default(),
        },
    );
    t.sleeping
        .insert("ins_b".into(), record(2, InstanceState::Asleep, Some("vol_b")));
    assert_eq!(t.attached("vol_a"), ["ins_a"]);
    assert_eq!(t.attached("vol_b"), ["ins_b"]);
    assert!(t.attached("vol_c").is_empty());
    // Sleeping instances are listed (not live), with their state.
    let l = t.listed(Path::new("/run/propel"));
    assert_eq!(l.len(), 2);
    assert_eq!(l[1].state(), InstanceState::Asleep);
}

#[test]
fn reconcile_keeps_a_record_whose_volume_it_cannot_read() {
    let (d, store) = store();
    let a = new_volume(&d, &store, "a");
    let asleep = record(1, InstanceState::Asleep, Some(&a.id));
    instance::persist(&store, &asleep).unwrap();
    // A newer daemon's record (a downgrade), or a disk error: not proof the volume is gone.
    let json = volume::dir(&store, &a.id).join("volume.json");
    std::fs::write(&json, b"{\"schema\":\"propel.volume/v9\"}").unwrap();
    let (kept, _, stopped_n) = reconcile(&store);
    assert_eq!(stopped_n, 0);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].instance.state, InstanceState::Asleep);
    assert_eq!(instance::persisted(&store).len(), 1);
}

#[test]
fn wake_policies_live_on_the_record_and_a_running_ones_waits_for_its_end() {
    let mut r = record(1, InstanceState::Ready, Some("vol_x"));
    assert!(
        !on_join(&r),
        "no policy: no gateway (a record from before wake on join)"
    );
    assert_eq!(slot_of(&r), Some(0));
    r.instance.slot = None;
    assert_eq!(slot_of(&r), None);
    set_policy(&mut r, WakePolicy::default());
    assert!(on_join(&r));
    // A new policy keeps the counters and the gateway.
    r.instance.wake.as_mut().unwrap().stats.count = 3;
    r.instance.wake.as_mut().unwrap().gateway = Some("127.0.0.1:25600".into());
    set_policy(
        &mut r,
        WakePolicy {
            on_join: false,
            ..WakePolicy::default()
        },
    );
    assert!(!on_join(&r));
    let w = r.instance.wake.clone().unwrap();
    assert_eq!(
        (w.stats.count, w.gateway.as_deref()),
        (3, Some("127.0.0.1:25600"))
    );
    // Set while the VM runs: the record takes it only through the Ctl's overlay.
    let (tx, _rx) = mpsc::channel();
    let ctl = Ctl::new("vol_x".into(), tx);
    let mut before = r.clone();
    ctl.overlay(&mut before);
    assert_eq!(before, r, "nothing set: unchanged");
    *guard(&ctl.policy) = Some(WakePolicy::default());
    ctl.overlay(&mut r);
    assert!(on_join(&r));
}

#[test]
fn reconcile_keeps_what_a_gateway_needs_across_a_restart() {
    let (d, store) = store();
    let a = new_volume(&d, &store, "a");
    let b = new_volume(&d, &store, "b");
    let status = crate::mc::handshake::placeholder_status("captured");
    let mut asleep = record(2, InstanceState::Asleep, Some(&a.id));
    set_policy(
        &mut asleep,
        WakePolicy {
            known_players: Some(vec!["Alice".into()]),
            ..WakePolicy::default()
        },
    );
    asleep.gateway_status = Some(status.clone());
    let mut died = record(3, InstanceState::Ready, Some(&b.id));
    set_policy(&mut died, WakePolicy::default());
    for r in [&asleep, &died] {
        instance::persist(&store, r).unwrap();
    }
    let (kept, _, stopped_n) = reconcile(&store);
    assert_eq!(stopped_n, 1);
    // Slot, policy and captured status survive (the gateway comes back on the same port); a VM
    // that died with the daemon is stopped, its gateway coming back all the same.
    assert_eq!(kept[0].instance.slot, Some(1));
    assert_eq!(kept[0].gateway_status, Some(status));
    assert_eq!(kept[0].instance.wake, asleep.instance.wake);
    assert_eq!(
        (kept[1].instance.state, kept[1].instance.slot),
        (InstanceState::Stopped, Some(2))
    );
    assert!(on_join(&kept[1]));
    // Persisted as such: the next daemon reads the same.
    let again = instance::persisted(&store);
    assert_eq!(again[0].gateway_status, kept[0].gateway_status);
}

/// Who asks whether a world can be saved, and what comes of it: a stop does; with `--force`, and as the daemon
/// stops, the server is told to save whatever the answer is.
#[cfg(target_os = "linux")]
#[test]
fn a_world_that_cannot_be_saved_ends_a_stop_but_not_a_forced_one_nor_the_daemons() {
    use super::super::tests::{idle_daemon, live};
    use crate::net::slots::SlotNet;
    use propel_guest_init::testkit::fake_vm_with_a_volume;
    const ID: &str = "ins_a";
    let d = tempfile::tempdir().unwrap();
    let fx = crate::daemon::disk::tests::Fx::new();
    let sv = idle_daemon(d.path(), &fx.store, SlotNet::default(), Arc::default());
    let run = |is_lost: bool| {
        let vm = fake_vm_with_a_volume();
        if is_lost {
            vm.guest.disk.lose("it broke".into());
        }
        let dir = instance::dir_of(sv.inner.run(), ID);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&vm.uds, dir.join(crate::fc::config::VSOCK_UDS)).unwrap();
        let mut live = live(&dir, ID);
        live.durable = Some(Arc::new(Ctl::new("vol_x".into(), mpsc::channel().0)));
        guard(&sv.inner.table).live.insert(ID.into(), live);
        vm
    };
    let saves = |vm: &propel_guest_init::testkit::FakeVm| {
        let (lines, _) = vm
            .guest
            .logs
            .read(0, propel_guest_init::logstore::MAX_READ)
            .unwrap();
        lines.iter().filter(|l| l.text.contains("Saved the game")).count()
    };

    let vm = run(false);
    sv.inner.flush_before_kill(ID, false).unwrap();
    assert_eq!(saves(&vm), 1);

    let vm = run(true);
    let e = sv.inner.end_instance(ID, false).unwrap_err().to_string();
    assert!(e.contains("it broke") && e.contains("still running"), "{e}");
    assert_eq!(saves(&vm), 0, "nobody asked the server");
    assert!(guard(&sv.inner.table).live.contains_key(ID));
    let e = sv.inner.flush_before_kill(ID, true).unwrap_err().to_string();
    assert!(e.contains("it broke") && !e.contains("still running"), "{e}");
    assert_eq!(saves(&vm), 1);
    sv.inner.end_instance(ID, true).unwrap();
    assert_eq!(saves(&vm), 2);
    assert!(!guard(&sv.inner.table).live.contains_key(ID));

    let vm = run(true);
    sv.shut_down(&|| (), &|| crate::daemon::ending::Why::Stop);
    assert_eq!(saves(&vm), 1);
}
