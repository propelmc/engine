//! `POST /v1/instances/{id}/plugins`: [`late_plugins`] on a live instance.
//!
//! No server that is half done becomes a snapshot: a load and a checkpoint of one instance exclude each
//! other ([`ServerUse`]), and an instance that a failed load has changed ([`LoadError::changed`]) takes
//! neither any more. A reset or a kill doesn't wait for a load. It ends the VM, and the load with it.

use super::{Inner, Table, guard, not_running};
use crate::digest::Sha256Hex;
use crate::instance::Listed;
use crate::late_plugins::{self, LoadError, Loaded, PluginFile};
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::api::{InstanceState, LoadPluginsRequest, LoadPluginsResponse, features};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What is being done to an instance's server that needs all of it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum ServerUse {
    #[default]
    Free,
    Loading,
    Checkpoint,
    /// Plugins failed in it, and why: it may have a part of them.
    Broken(String),
}

impl ServerUse {
    /// Takes the server of instance `id` for `what`.
    fn claim(&mut self, id: &str, what: ServerUse) -> Result<()> {
        let taken = match self {
            ServerUse::Free => {
                *self = what;
                return Ok(());
            }
            ServerUse::Broken(why) => {
                return Err(PropelError::PluginLoadFailed {
                    message: format!("{why} ({id} may have a part of them: reset it, or start another)"),
                    log_tail: Vec::new(),
                });
            }
            ServerUse::Loading => "plugins being loaded into it",
            ServerUse::Checkpoint => "a checkpoint of it",
        };
        Err(in_use(id, taken))
    }
}

fn in_use(id: &str, why: &str) -> PropelError {
    PropelError::InUse {
        kind: "instance".into(),
        id: id.to_owned(),
        dependents: vec![why.into()],
    }
}

/// An instance's server, taken until this drops.
pub(super) struct ClaimedServer<'a> {
    table: &'a Mutex<Table>,
    id: String,
    /// Set by whatever ends the instance.
    stop: Arc<AtomicBool>,
    /// What the server is afterwards.
    then: ServerUse,
}

impl<'a> ClaimedServer<'a> {
    /// Takes live instance `l`'s server for `what`.
    pub(super) fn new(table: &'a Mutex<Table>, l: &Listed, what: ServerUse) -> Result<ClaimedServer<'a>> {
        Ok(ClaimedServer {
            table,
            id: l.id.clone(),
            stop: guard(table).claim_server(l, what)?,
            then: ServerUse::Free,
        })
    }
}

impl Drop for ClaimedServer<'_> {
    fn drop(&mut self) {
        if let Some(l) = guard(self.table).live.get_mut(&self.id) {
            l.server = std::mem::take(&mut self.then);
        }
    }
}

impl Table {
    /// Takes the server of live instance `l` for `what`; its stop flag.
    fn claim_server(&mut self, l: &Listed, what: ServerUse) -> Result<Arc<AtomicBool>> {
        let live = self.live.get_mut(&l.id).ok_or_else(|| not_running(l))?;
        if live.mds_frozen {
            return Err(in_use(&l.id, "a reset or checkpoint that replaces it"));
        }
        live.server.claim(&l.id, what)?;
        Ok(live.stop.clone())
    }
}

/// All that isn't as after a start in the server that `l` was loaded into: who asked for that server has it
/// as it is.
fn otherwise(l: &Loaded) -> Vec<String> {
    let names: Vec<&str> = l.plugins.iter().map(|p| p.name.as_str()).collect();
    let off = |p: &String| format!("{p} doesn't run, and may at a start with {}", names.join(", "));
    let unlike = l.unlike.iter().map(|u| u.what.clone());
    let is_new = |p: &String| names.contains(&p.as_str());
    let shared = l.shared.iter().filter(|s| s.of.keys().any(is_new)).map(|s| {
        let all = s.of.keys().map(String::as_str).collect::<Vec<_>>().join(" and ");
        let has = if s.has.is_empty() { "the server" } else { &s.has };
        format!(
            "of {all}, {has} gets the command /{}: at a start it may be another",
            s.command
        )
    });
    let all = unlike.chain(shared).chain(l.off.iter().map(off));
    all.chain(l.problems.iter().cloned()).collect()
}

/// What the caller hears of a load, and what the server is after it: no use if a load that came to
/// nothing changed it. `ended`: the instance was killed or replaced meanwhile, so whatever went wrong is
/// that.
fn outcome(
    id: &str,
    r: std::result::Result<Loaded, LoadError>,
    ended: bool,
) -> (ServerUse, Result<LoadPluginsResponse>) {
    match r {
        Ok(l) => (
            ServerUse::Free,
            Ok(LoadPluginsResponse {
                problems: otherwise(&l),
                loaded: l.plugins,
                duration_ms: l.load_ms,
            }),
        ),
        Err(_) if ended => (
            ServerUse::Free,
            Err(PropelError::NotFound {
                kind: "running instance".into(),
                id: format!("{id} (it ended while plugins were loaded into it)"),
            }),
        ),
        Err(LoadError { error, changed, .. }) => {
            let why = match &error {
                PropelError::PluginLoadFailed { message, .. } => message.clone(),
                e => e.to_string(),
            };
            let after = if changed {
                ServerUse::Broken(why)
            } else {
                ServerUse::Free
            };
            (after, Err(error))
        }
    }
}

/// Loads what `req` names, from the blobs of `store`, into live instance `l` of `table`.
fn load(
    table: &Mutex<Table>,
    store: &Store,
    l: &Listed,
    req: &LoadPluginsRequest,
) -> Result<LoadPluginsResponse> {
    let wanted = late_plugins::requested(req)?;
    let r = l.record.as_ref().ok_or_else(|| not_running(l))?;
    if let Some(v) = &r.instance.volume {
        let v = r.instance.volume_name.as_deref().unwrap_or(v);
        return Err(late_plugins::volume_refused(&l.id, v));
    }
    if r.instance.state != InstanceState::Ready {
        return Err(not_running(l));
    }
    let files = {
        let _store = store.lock_shared()?;
        // There, and not to be pruned before they are sent.
        let there = |(dest, sha256): (String, Sha256Hex)| {
            let (_, bytes) = store.open_blob(&sha256)?;
            store.renew_blob(&sha256);
            Ok(PluginFile {
                dest,
                path: store.blob(&sha256),
                sha256,
                bytes,
            })
        };
        wanted.into_iter().map(there).collect::<Result<Vec<_>>>()?
    };
    let mut server = ClaimedServer::new(table, l, ServerUse::Loading)?;
    let stop = server.stop.clone();
    let ended = || stop.load(Ordering::SeqCst);
    let loaded = late_plugins::load(
        &l.dir.join(crate::fc::config::VSOCK_UDS),
        &files,
        Duration::from_millis(req.timeout_ms),
        || match ended() {
            true => Err(not_running(l)),
            false => Ok(()),
        },
    );
    let (then, answer) = outcome(&l.id, loaded, ended());
    server.then = then;
    match &answer {
        Ok(a) => {
            let names: Vec<&str> = a.loaded.iter().map(|p| p.name.as_str()).collect();
            let (id, ms) = (&l.id, a.duration_ms);
            crate::logln!(
                "propel-engine serve: {id}: loaded {} in {ms} ms",
                names.join(", ")
            );
        }
        Err(e) => crate::logln!("propel-engine serve: {}: plugins not loaded: {e}", l.id),
    }
    answer
}

impl Inner {
    pub(super) fn load_plugins(&self, arg: &str, req: &LoadPluginsRequest) -> Result<LoadPluginsResponse> {
        self.refuse_if_shut()?;
        self.require(
            features::INSTANCES_PLUGINS,
            "loading plugins into a running server",
        )?;
        load(&self.table, &self.cfg.store, &self.find_live(arg)?, req)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Live, Recorder};
    use super::*;
    use propel_guest_init::testkit::load_agent;
    use propel_proto::ErrorCode;
    use propel_proto::plugins::{LoadedPlugin, Shared, Unlike};
    use std::path::Path;

    fn table(dir: &Path) -> (Table, Listed) {
        let record = crate::instance::testing::record("ins_a", None, InstanceState::Ready);
        let mut t = Table::default();
        t.live.insert(
            "ins_a".into(),
            Live {
                recorder: Recorder::new(dir, record),
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
                durable: None,
                ckpt: None,
                mds_frozen: false,
                server: ServerUse::default(),
            },
        );
        let l = t.listed(dir).remove(0);
        (t, l)
    }

    #[test]
    fn a_load_and_a_checkpoint_exclude_each_other() {
        let d = tempfile::tempdir().unwrap();
        let (mut t, l) = table(d.path());
        for (first, second, why) in [
            (ServerUse::Loading, ServerUse::Checkpoint, "by plugins being"),
            (ServerUse::Loading, ServerUse::Loading, "by plugins being"),
            (ServerUse::Checkpoint, ServerUse::Loading, "by a checkpoint of it"),
        ] {
            t.live.get_mut("ins_a").unwrap().server = ServerUse::Free;
            t.claim_server(&l, first).unwrap();
            let e = t.claim_server(&l, second).unwrap_err();
            assert_eq!(e.code(), ErrorCode::InUse);
            assert!(e.to_string().contains(why), "{e}");
        }
        // One that is being replaced takes nothing for its successor.
        let live = t.live.get_mut("ins_a").unwrap();
        (live.server, live.mds_frozen) = (ServerUse::Free, true);
        let e = t.claim_server(&l, ServerUse::Loading).unwrap_err();
        assert!(e.to_string().contains("that replaces it"), "{e}");
        t.live.clear();
        let e = t.claim_server(&l, ServerUse::Loading).unwrap_err();
        assert_eq!(e.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_server_that_plugins_failed_in_is_no_use() {
        let d = tempfile::tempdir().unwrap();
        let (mut t, l) = table(d.path());
        let failed = LoadError {
            error: PropelError::PluginLoadFailed {
                message: "A didn't enable".into(),
                log_tail: vec!["at A".into()],
            },
            changed: true,
            theirs: true,
            is_lost: false,
            plugin: Some("A".into()),
        };
        let (after, answer) = outcome("ins_a", Err(failed), false);
        let o = answer.unwrap_err().to_object();
        assert_eq!(o.code, ErrorCode::PluginLoadFailed);
        assert_eq!(o.details.unwrap()["log_tail"][0], "at A");
        t.live.get_mut("ins_a").unwrap().server = after;
        for what in [ServerUse::Checkpoint, ServerUse::Loading] {
            let e = t.claim_server(&l, what).unwrap_err();
            assert_eq!(e.code(), ErrorCode::PluginLoadFailed);
            assert!(e.to_string().contains("A didn't enable (ins_a may have"), "{e}");
        }
    }

    fn request(jar: &[u8]) -> LoadPluginsRequest {
        serde_json::from_value(serde_json::json!({
            "plugins": [{"sha256": Sha256Hex::of(jar).to_string(), "file_name": "A.jar"}]
        }))
        .unwrap()
    }

    /// From the blob in the store to the server, and what the instance is afterwards.
    #[test]
    fn a_blob_is_loaded_into_a_live_instance() {
        let vm = propel_guest_init::testkit::fake_vm(0, 0, false, "");
        std::fs::create_dir(vm.dir.path().join("server")).unwrap();
        let socket = &vm.guest.paths.load_socket;
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        let (t, mut l) = table(d.path());
        let t = Mutex::new(t);
        l.dir = vm.dir.path().to_owned();
        let req = request(b"jar");
        let code = |l: &Listed| load(&t, &store, l, &req).unwrap_err().code();
        let server = || guard(&t).live["ins_a"].server.clone();

        // Nobody uploaded it.
        assert_eq!(code(&l), ErrorCode::NotFound);
        let blob = store.blob(&Sha256Hex::of(b"jar"));
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, "jar").unwrap();
        // Not what it is for.
        let mut other = l.clone();
        let i = &mut other.record.as_mut().unwrap().instance;
        i.state = InstanceState::Starting;
        assert_eq!(code(&other), ErrorCode::NotFound);
        let i = &mut other.record.as_mut().unwrap().instance;
        i.volume = Some("vol_a".into());
        assert_eq!(code(&other), ErrorCode::DurableIneligible);

        // A server without the agent is as good as before.
        assert_eq!(code(&l), ErrorCode::EnvUnsupported);
        assert_eq!(server(), ServerUse::Free);

        // Nobody waits for the store while the server loads them.
        let locked = store.clone();
        load_agent(socket, move |_| {
            drop(locked.lock_exclusive().unwrap());
            "loaded\tA\t1\nok\n".into()
        });
        assert_eq!(load(&t, &store, &l, &req).unwrap().loaded[0].name, "A");
        assert_eq!(server(), ServerUse::Free);
        std::fs::remove_file(socket).unwrap();
        load_agent(socket, |_| "failed\tA didn't enable\n".into());
        assert_eq!(code(&l), ErrorCode::PluginLoadFailed);
        assert_eq!(server(), ServerUse::Broken("A didn't enable".into()));
        // Not even asked for more.
        assert_eq!(code(&l), ErrorCode::PluginLoadFailed);
        let e = ClaimedServer::new(&t, &l, ServerUse::Checkpoint).err().unwrap();
        assert_eq!(e.code(), ErrorCode::PluginLoadFailed);

        // Killed as it loads another: there is no more to say about it.
        guard(&t).live.get_mut("ins_a").unwrap().server = ServerUse::Free;
        std::fs::remove_file(socket).unwrap();
        let stop = guard(&t).live["ins_a"].stop.clone();
        load_agent(socket, move |_| {
            stop.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            "ok\n".into()
        });
        let e = load(&t, &store, &l, &req).unwrap_err();
        assert!(e.to_string().contains("ended while plugins"), "{e}");
    }

    #[test]
    fn what_a_load_leaves() {
        let loaded = Loaded {
            plugins: vec![LoadedPlugin {
                name: "A".into(),
                version: "1".into(),
            }],
            problems: vec!["[A] no database".into()],
            shared: [("A", "x", "A"), ("A", "y", ""), ("B", "z", "Shop")]
                .map(|(one, command, has)| Shared {
                    command: command.into(),
                    has: has.into(),
                    of: [one, "Shop"].map(|p| (p.into(), "declared".into())).into(),
                })
                .into(),
            unlike: vec![Unlike {
                plugin: "A".into(),
                what: "A makes land".into(),
            }],
            off: vec!["Shop".into()],
            load_ms: 7,
            log_offset: 0,
        };
        let (after, answer) = outcome("ins_a", Ok(loaded), false);
        let a = answer.unwrap();
        assert_eq!((after, a.duration_ms, a.loaded.len()), (ServerUse::Free, 7, 1));
        // A server of somebody's isn't refused for it, as a build is.
        let off = "Shop doesn't run, and may at a start with A";
        let x = "of A and Shop, A gets the command /x: at a start it may be another";
        let y = "of A and Shop, the server gets the command /y: at a start it may be another";
        assert_eq!(a.problems, ["A makes land", x, y, off, "[A] no database"]);

        // Of use as long as nothing was changed, whoever is to blame.
        let code = |r: Result<LoadPluginsResponse>| r.unwrap_err().code();
        let error = |error: PropelError, changed| {
            Err(LoadError {
                error,
                changed,
                theirs: false,
                is_lost: false,
                plugin: None,
            })
        };
        let refused = PropelError::InvalidArgument("no".into());
        let (after, answer) = outcome("ins_a", error(refused, false), false);
        assert_eq!(
            (after, code(answer)),
            (ServerUse::Free, ErrorCode::InvalidArgument)
        );
        let gone = || PropelError::Internal("gone".into());
        let (after, _) = outcome("ins_a", error(gone(), true), false);
        assert!(matches!(after, ServerUse::Broken(w) if w.contains("gone")));
        // Killed as it loaded: that is all there is to say.
        let (_, answer) = outcome("ins_a", error(gone(), true), true);
        assert_eq!(code(answer), ErrorCode::NotFound);
    }
}
