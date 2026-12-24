use super::*;
use propel_core::daemon::Backend;
use propel_core::daemon::fake::FakeBackend;

#[test]
fn an_idle_daemon_is_replaced_and_a_busy_one_only_drained() {
    let mut h = FakeBackend::new().health();
    let both = |h: &Health, replaceable| {
        [Policy::Strict, Policy::Lenient].map(|p| verdict(h, false, replaceable, p))
    };
    assert_eq!(verdict(&h, true, true, Policy::Strict), Verdict::Current);
    assert_eq!(both(&h, true), [Verdict::Replace; 2]);
    assert_eq!(both(&h, false), [Verdict::Refuse, Verdict::Drain]);
    h.busy = Some(true);
    assert_eq!(both(&h, true), [Verdict::Refuse, Verdict::Drain]);
    // One of another API version can't even be drained.
    h.api += 1;
    assert_eq!(both(&h, true), [Verdict::Refuse; 2]);
}

/// A daemon busy by its own answer with nothing counted (a network group, a wake in flight) is
/// busy all the same, and says what holds it up; one idle by its own answer is idle whatever
/// the counts.
#[test]
fn busy_of_takes_the_daemons_own_answer() {
    let c = Client::with(
        crate::client::Target::Tcp {
            addr: "127.0.0.1:1".into(),
            token: None,
        },
        None,
    );
    let mut h = FakeBackend::new().health();
    assert_eq!(busy_of(&h, &c), None);
    h.busy = Some(true);
    assert_eq!(
        busy_of(&h, &c).as_deref(),
        Some("0 instance(s) and 0 build(s), and holds a network group, a wake or a push or pull in flight")
    );
    h.busy = Some(false);
    h.instances = 2;
    assert_eq!(busy_of(&h, &c), None);
}
