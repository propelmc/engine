use super::*;
use crate::PropelError;
use crate::setup::RecordingRunner;
use std::cell::RefCell;

fn rec(fail: &[&'static str]) -> RecordingRunner {
    RecordingRunner::failing(fail)
}

#[test]
fn slot_names_addresses_and_ports_follow_the_spec_table() {
    let net = SlotNet::default();
    let s3 = net.slot(3).unwrap();
    assert_eq!(s3.netns(), "propel-s3");
    assert_eq!(s3.netns_path(), Path::new("/run/netns/propel-s3"));
    assert_eq!((s3.host_veth(), s3.ns_veth()), ("pvh3".into(), "pvn3".into()));
    assert_eq!(s3.host_ip(), Ipv4Addr::new(10, 201, 3, 1));
    assert_eq!(s3.direct(25565).to_string(), "10.201.3.2:25565");
    assert_eq!(s3.host_port(0), 25660);
    assert_eq!(s3.host_port(19), 25679);
    assert_eq!(
        s3.host_ports(3),
        [s3.host_port(0), s3.host_port(1), s3.host_port(2)]
    );
    assert_eq!(s3.host_ports(20).len(), 20);
    let (direct, host) = s3.game();
    assert_eq!(
        (direct.to_string(), host.to_string()),
        ("10.201.3.2:25565".into(), "127.0.0.1:25660".into())
    );
    assert_eq!(net.slot(7).unwrap().host_port(19), 25759);
    assert_eq!(net.cidr(), "10.201.0.0/16");
    assert!(net.slot(256).unwrap_err().contains("out of range"));
    let high = SlotNet {
        port_base: 65000,
        ..net
    };
    assert!(high.slot(40).unwrap_err().contains("beyond 65535"));
    let other = SlotNet {
        base: Ipv4Addr::new(10, 77, 0, 0),
        ..net
    };
    assert_eq!(other.slot(1).unwrap().direct_ip(), Ipv4Addr::new(10, 77, 1, 2));
}

#[test]
#[should_panic(expected = "port index 20 out of range")]
fn port_index_is_bounded() {
    SlotNet::default().slot(0).unwrap().host_port(20);
}

#[test]
fn ensure_builds_the_slot_from_a_clean_state() {
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(2).unwrap();
    m.ensure(&slot).unwrap();
    let log = r.lines();
    assert_eq!(
        log,
        [
            "ip netns del propel-s2",
            "ip link del pvh2",
            "ip netns add propel-s2",
            "ip link add pvh2 type veth peer name pvn2 netns propel-s2",
            "ip addr add 10.201.2.1/24 dev pvh2",
            "ip link set pvh2 up",
            "ip -n propel-s2 link set lo up",
            "ip -n propel-s2 addr add 10.201.2.2/24 dev pvn2",
            "ip -n propel-s2 link set pvn2 up",
            "ip -n propel-s2 tuntap add dev tap0 mode tap",
            "ip -n propel-s2 addr add 172.16.0.1/30 dev tap0",
            "ip -n propel-s2 link set tap0 up",
            "ip netns exec propel-s2 sysctl -qw net.ipv4.ip_forward=1",
            "ip netns exec propel-s2 iptables -w -t nat -A PREROUTING -i pvn2 -j DNAT --to-destination 172.16.0.2",
            "ip netns exec propel-s2 iptables -w -t nat -A POSTROUTING -s 172.16.0.0/30 -o pvn2 -j MASQUERADE",
            "ip netns exec propel-s2 iptables -w -A FORWARD -i tap0 -d 10.201.0.0/16 -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP",
            "ip netns exec propel-s2 iptables -w -A INPUT -i tap0 -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP",
        ]
    );
}

#[test]
fn a_failed_build_tears_the_half_built_slot_down() {
    let r = rec(&["tuntap", "netns del"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let e = m.ensure(&m.net.slot(0).unwrap()).unwrap_err();
    assert!(
        e.to_string().contains("tuntap add dev tap0 mode tap failed"),
        "{e}"
    );
    let log = r.lines();
    assert_eq!(
        log[log.len() - 2..],
        ["ip netns del propel-s0", "ip link del pvh0"]
    );
}

#[test]
fn egress_toggles_the_netns_default_route_and_nat_needs_host_rules_once() {
    let r = rec(&["-C"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(1).unwrap();
    m.set_egress(&slot, LaunchEgress::Nat).unwrap();
    m.set_egress(&slot, LaunchEgress::None).unwrap();
    let log = r.lines();
    let est = "-m conntrack --ctstate RELATED,ESTABLISHED";
    let new = "-m conntrack ! --ctstate RELATED,ESTABLISHED";
    assert_eq!(
        log,
        [
            "sysctl -qw net.ipv4.ip_forward=1".to_owned(),
            "iptables -w -t nat -C POSTROUTING -s 10.201.0.0/16 ! -d 10.201.0.0/16 -j MASQUERADE".into(),
            "iptables -w -t nat -I POSTROUTING -s 10.201.0.0/16 ! -d 10.201.0.0/16 -j MASQUERADE".into(),
            // The groups' chain exists before anything jumps to it.
            "iptables -w -t filter -N PROPEL-GROUPS".into(),
            // The first failed check rebuilds the whole chain, in order.
            "iptables -w -t filter -C PROPEL-FORWARD -j PROPEL-GROUPS".into(),
            "iptables -w -t filter -N PROPEL-FORWARD".into(),
            "iptables -w -t filter -F PROPEL-FORWARD".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -j PROPEL-GROUPS".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -o pvh+ -j DROP".into(),
            format!("iptables -w -t filter -A PROPEL-FORWARD -o pvh+ {est} -j ACCEPT"),
            "iptables -w -t filter -A PROPEL-FORWARD -o pvh+ -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 169.254.0.0/16 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 168.63.129.16/32 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 10.0.0.0/8 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 172.16.0.0/12 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 192.168.0.0/16 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 100.64.0.0/10 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 127.0.0.0/8 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 0.0.0.0/8 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 192.0.0.0/24 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 224.0.0.0/4 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 240.0.0.0/4 -j DROP".into(),
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -j ACCEPT".into(),
            format!("iptables -w -t filter -C PROPEL-INPUT -i pvh+ {new} -j DROP"),
            "iptables -w -t filter -N PROPEL-INPUT".into(),
            "iptables -w -t filter -F PROPEL-INPUT".into(),
            format!("iptables -w -t filter -A PROPEL-INPUT -i pvh+ {new} -j DROP"),
            "iptables -w -t filter -C FORWARD -j PROPEL-FORWARD".into(),
            "iptables -w -t filter -I FORWARD -j PROPEL-FORWARD".into(),
            "iptables -w -t filter -C INPUT -j PROPEL-INPUT".into(),
            "iptables -w -t filter -I INPUT -j PROPEL-INPUT".into(),
            "ip -n propel-s1 route replace default via 10.201.1.1".into(),
            "ip -n propel-s1 route flush exact 0.0.0.0/0".into(),
        ]
    );

    // Everything already present: only the checks run (and the groups' `-N`, a no-op).
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    m.ensure_host_nat().unwrap();
    assert!(
        r.log
            .borrow()
            .iter()
            .skip(1)
            .all(|l| l.contains(" -C ") || l.ends_with("-N PROPEL-GROUPS")),
        "{:?}",
        r.lines()
    );

    // A failing insert, flush, append or route is an error; a failing `-N` (the chain exists)
    // is not.
    for needle in [" -I ", " -F ", " -A ", "route replace"] {
        let r = rec(&["-C", needle]);
        let m = SlotManager {
            net: SlotNet::default(),
            runner: &r,
        };
        assert!(m.set_egress(&slot, LaunchEgress::Nat).is_err(), "{needle}");
    }
    let r = rec(&["-C", " -N "]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    m.ensure_host_nat().unwrap();
    let r = rec(&["ip_forward"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    assert!(m.ensure_host_nat().is_err());
}

/// The isolation rules, rule by rule: what a guest-started connection meets.
#[test]
fn host_filter_rules_drop_new_connections_into_slots_and_onto_the_host() {
    let rules: Vec<String> = host_filter_rules()
        .iter()
        .map(|r| r.argv("-A").join(" "))
        .collect();
    assert_eq!(
        rules,
        [
            // Network groups' connections (their own chain), ahead of everything else.
            "iptables -w -t filter -A PROPEL-FORWARD -j PROPEL-GROUPS",
            // Any other slot-to-slot packet, even of an established flow (a group's link that
            // came down): dropped ahead of the replies' accept.
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -o pvh+ -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -o pvh+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT",
            // Anything else into a slot not a reply (the LAN): dropped before the accept below.
            "iptables -w -t filter -A PROPEL-FORWARD -o pvh+ -j DROP",
            // `nat` egress is the public internet only: cloud metadata, the LAN, Docker
            // bridges, CGNAT and loopback are dropped before the accept.
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 169.254.0.0/16 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 168.63.129.16/32 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 10.0.0.0/8 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 172.16.0.0/12 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 192.168.0.0/16 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 100.64.0.0/10 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 127.0.0.0/8 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 0.0.0.0/8 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 192.0.0.0/24 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 224.0.0.0/4 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -d 240.0.0.0/4 -j DROP",
            "iptables -w -t filter -A PROPEL-FORWARD -i pvh+ -j ACCEPT",
            "iptables -w -t filter -A PROPEL-INPUT -i pvh+ -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP",
        ]
    );
}

#[test]
fn host_nat_removal_deletes_duplicates_and_the_chains() {
    struct Twice(RefCell<u32>, RefCell<Vec<String>>);
    impl Runner for Twice {
        fn run(&self, argv: &[&str]) -> crate::Result<()> {
            let line = argv.join(" ");
            self.1.borrow_mut().push(line.clone());
            if !line.contains(" -D ") {
                return Ok(());
            }
            let mut n = self.0.borrow_mut();
            *n += 1;
            // Each rule deletes twice, then is gone.
            if (*n).is_multiple_of(3) {
                Err(PropelError::Internal("gone".into()))
            } else {
                Ok(())
            }
        }
    }
    let r = Twice(RefCell::new(0), RefCell::default());
    SlotManager {
        net: SlotNet::default(),
        runner: &r,
    }
    .remove_host_nat();
    let log = r.1.borrow();
    // Two jumps and the MASQUERADE, three `-D` each; `-F` and `-X` per chain.
    assert_eq!(log.iter().filter(|l| l.contains(" -D ")).count(), 9);
    assert_eq!(
        log.iter().filter(|l| !l.contains(" -D ")).collect::<Vec<_>>(),
        [
            "iptables -w -t filter -F PROPEL-FORWARD",
            "iptables -w -t filter -X PROPEL-FORWARD",
            "iptables -w -t filter -F PROPEL-INPUT",
            "iptables -w -t filter -X PROPEL-INPUT",
            "iptables -w -t filter -F PROPEL-GROUPS",
            "iptables -w -t filter -X PROPEL-GROUPS",
        ]
    );
    assert!(log.last().unwrap().contains("-t nat -D POSTROUTING"));
}

// Slot locks are the Linux daemon's; Windows' locks are mandatory, so a holder's name can't be read.
#[cfg(unix)]
#[test]
fn a_slot_lock_is_exclusive_names_its_holder_and_frees_on_drop() {
    let d = tempfile::tempdir().unwrap();
    let locks = d.path().join("slots");
    let slot = SlotNet::default().slot(3).unwrap();
    let held = slot.lock(&locks).unwrap();
    assert_eq!(
        std::fs::read_to_string(locks.join("3.lock")).unwrap(),
        format!("{}\n", std::process::id())
    );
    // flock is per open file description, so a second open in this process still conflicts.
    let e = slot.lock(&locks).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    assert!(
        e.to_string().contains(&format!("pid {}", std::process::id())),
        "{e}"
    );
    // Another slot is independent.
    let _other = SlotNet::default().slot(4).unwrap().lock(&locks).unwrap();
    drop(held);
    slot.lock(&locks).expect("free again once dropped");
    // An unopenable lock directory is an I/O error, not `in use`.
    let file = d.path().join("file");
    std::fs::write(&file, "").unwrap();
    assert_ne!(
        slot.lock(&file).unwrap_err().code(),
        propel_proto::ErrorCode::InUse
    );
}

#[test]
fn release_flushes_conntrack_best_effort() {
    let r = rec(&["conntrack"]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    m.release(&m.net.slot(4).unwrap());
    assert_eq!(r.lines(), ["ip netns exec propel-s4 conntrack -F"]);
}

#[test]
fn reconcile_tears_down_every_leftover_slot_nobody_holds() {
    let d = tempfile::tempdir().unwrap();
    let locks = d.path().join("locks");
    for name in [
        "propel-s0",
        "propel-s5",
        "propel-s7",
        "propel-s999",
        "propel-sx",
        "other",
    ] {
        std::fs::write(d.path().join(name), "").unwrap();
    }
    assert_eq!(leftover_slots(d.path()), [0, 5, 7, 999]);
    let r = rec(&[]);
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    // Slot 7 belongs to a live boot.
    let _live = m.net.slot(7).unwrap().lock(&locks).unwrap();
    assert_eq!(m.reconcile(d.path(), &locks).unwrap(), [0, 5]);
    assert_eq!(
        r.lines(),
        [
            "ip netns del propel-s0",
            "ip link del pvh0",
            "ip netns del propel-s5",
            "ip link del pvh5"
        ]
    );
    assert!(leftover_slots(&d.path().join("missing")).is_empty());
    assert!(format!("{m:?}").contains("SlotNet"));
    // A broken lock directory is an error rather than a silent teardown.
    let file = d.path().join("other");
    assert!(m.reconcile(d.path(), &file).is_err());
}

/// The real commands, in a privileged Linux environment with iproute2 and iptables (CI's
/// `netns` job runs the ignored tests as root).
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs root, iproute2 and iptables"]
fn real_slot_lifecycle_when_privileged() {
    let r = crate::setup::RealRunner;
    let m = SlotManager {
        net: SlotNet::default(),
        runner: &r,
    };
    let slot = m.net.slot(250).unwrap();
    m.ensure(&slot).unwrap();
    assert!(slot.exists());
    assert!(leftover_slots(Path::new(NETNS_DIR)).contains(&250));
    // `none` on a fresh slot (no default route yet) is fine, and both directions are repeatable.
    let (none, nat) = (LaunchEgress::None, LaunchEgress::Nat);
    for e in [none, nat, nat, none, none] {
        m.set_egress(&slot, e).unwrap();
    }
    m.release(&slot);
    // A second `nat` set-up finds every host rule in place and adds none.
    m.ensure_host_nat().unwrap();
    for r in host_filter_rules().iter().chain(&host_jumps()) {
        let argv = r.argv("-D");
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        crate::setup::RealRunner.run(&refs).unwrap();
        assert!(
            crate::setup::RealRunner.run(&refs).is_err(),
            "{argv:?} was duplicated"
        );
    }
    m.ensure_host_nat().unwrap();
    // Over an existing slot: torn down and rebuilt.
    m.ensure(&slot).unwrap();
    m.teardown(&slot);
    assert!(!slot.exists());
    m.remove_host_nat();
}

#[test]
fn a_gvisor_slot_has_no_tap_and_isolates_its_veth() {
    let net = SlotNet {
        link: GuestLink::Veth,
        ..SlotNet::default()
    };
    assert_eq!(GuestLink::Tap.name(), "tap0");
    assert_eq!(GuestLink::Veth.name(), "gv0");
    assert_eq!(GuestLink::default(), GuestLink::Tap);
    let plan: Vec<String> = net
        .slot(1)
        .unwrap()
        .create_plan()
        .iter()
        .map(|c| c.join(" "))
        .collect();
    assert!(plan.iter().all(|c| !c.contains("tap0")), "{plan:?}");
    // The sandbox plumbs gv0 itself (crate::gvisor::plumb_plan); the slot's rules name it.
    assert!(plan.iter().all(|c| !c.contains("tuntap")));
    assert_eq!(
        plan[plan.len() - 2..],
        [
            "ip netns exec propel-s1 iptables -w -A FORWARD -i gv0 -d 10.201.0.0/16 -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP",
            "ip netns exec propel-s1 iptables -w -A INPUT -i gv0 -m conntrack ! --ctstate RELATED,ESTABLISHED -j DROP",
        ]
    );
    assert_eq!(plan.len(), 12, "the Tap plan less its 3 tuntap lines");
}

#[test]
fn a_taken_host_port_is_in_use_and_named() {
    let slot = SlotNet::default().slot(2).unwrap();
    let taken = std::io::Error::new(std::io::ErrorKind::AddrInUse, "bind 127.0.0.1:25641: taken");
    let e = slot.cannot_listen(&taken);
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    assert!(e.to_string().contains("25641: taken"), "{e}");
    let e = slot.cannot_listen(&std::io::Error::other("no threads left"));
    assert_eq!(e.code(), propel_proto::ErrorCode::Internal);
}
