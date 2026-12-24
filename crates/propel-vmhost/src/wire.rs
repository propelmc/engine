//! What a VM host and the program that started it say to each other: JSON, a line each, over the
//! host's standard input and output.
//!
//! The first line in is the [`Spec`]; the first line out, once the VM runs, is [`Reply::Ready`].
//! From then on every [`Request`] gets one [`Reply`], in order. The host ends when its input or the
//! process named by its argument ([`crate::COMMAND`]) does, so no VM outlives the program that wanted
//! it, however that ended. Everything else it has to say goes to its standard error.

use serde::{Deserialize, Serialize};
use std::net::SocketAddrV4;
use std::path::PathBuf;

/// One VM. Relative paths start at the host's working directory, where it also puts the guest's
/// vsock ([`propel_proto::guest::VSOCK_UDS`]) and what its console prints
/// ([`propel_proto::guest::SERIAL_LOG`], the last few MiB of it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub start: Start,
    /// In the order the guest sees them: `/dev/vda`, `/dev/vdb`, …
    pub disks: Vec<Disk>,
    /// The guest's TCP ports that this machine reaches.
    pub ports: Vec<u16>,
    /// Whether the guest reaches the internet.
    pub egress: bool,
    /// Whether its CPUs give way to everything that somebody waits for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub behind: bool,
}

/// The game port of another VM's guest, for this one's to connect to. No port of this machine is ever
/// named: a VM's own socket is nobody else's, however long somebody still has its path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    /// What the guest connects to.
    pub at: SocketAddrV4,
    /// That VM's vsock ([`propel_proto::guest::VSOCK_UDS`]), where its host answers for it.
    pub vsock: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Start {
    /// From the kernel on.
    Boot {
        kernel: PathBuf,
        cmdline: String,
        cpus: u32,
        mem_mib: u32,
    },
    /// From a snapshot ([`Request::Snapshot`]).
    Restore { vmstate: PathBuf, mem: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Stops the guest, for good: what follows is a snapshot or its end.
    Pause,
    /// Writes the paused guest to two files: a new one, and the memory's, which may have been made ahead
    /// (empty, its room taken).
    Snapshot { vmstate: PathBuf, mem: PathBuf },
    /// The guest reaches these from now on, whatever [`Spec::egress`] says, instead of those it did: none,
    /// at first.
    Backends(Vec<Backend>),
    /// Somebody waits for the guest now: its CPUs give way to nothing any more ([`Spec::behind`]).
    Hurry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    /// The VM runs. The port of this machine's loopback behind each of [`Spec::ports`].
    Ready {
        ports: Vec<u16>,
    },
    Paused,
    /// Written; how many bytes of memory weren't only zeroes.
    Saved {
        bytes: u64,
    },
    /// The guest reaches those backends, and its connections to any others are over.
    Linked,
    Hurried,
    /// It didn't work. As an answer to the spec, the host ends too.
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_are_what_they_look_like() {
        let s = Spec {
            start: Start::Restore {
                vmstate: "/s/vmstate".into(),
                mem: "/s/mem".into(),
            },
            disks: vec![Disk {
                path: "vol.ext4".into(),
                read_only: false,
            }],
            ports: vec![25565],
            egress: true,
            behind: false,
        };
        let line = serde_json::to_string(&s).unwrap();
        assert_eq!(
            line,
            r#"{"start":{"restore":{"vmstate":"/s/vmstate","mem":"/s/mem"}},"disks":[{"path":"vol.ext4","read_only":false}],"ports":[25565],"egress":true}"#
        );
        assert_eq!(serde_json::from_str::<Spec>(&line).unwrap(), s);
        assert_eq!(serde_json::to_string(&Request::Pause).unwrap(), r#""pause""#);
        assert_eq!(serde_json::to_string(&Request::Hurry).unwrap(), r#""hurry""#);
        assert_eq!(serde_json::to_string(&Reply::Hurried).unwrap(), r#""hurried""#);
        let b = Backend {
            at: "172.16.1.1:25565".parse().unwrap(),
            vsock: "../b/v.sock".into(),
        };
        assert_eq!(
            serde_json::to_string(&Request::Backends(vec![b])).unwrap(),
            r#"{"backends":[{"at":"172.16.1.1:25565","vsock":"../b/v.sock"}]}"#
        );
        let r = Reply::Ready { ports: vec![1] };
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"ready":{"ports":[1]}}"#);
        assert_eq!(
            serde_json::from_str::<Reply>(r#"{"failed":"no"}"#).unwrap(),
            Reply::Failed("no".into())
        );
        assert!(serde_json::from_str::<Request>(r#"{"resume":{}}"#).is_err());
    }
}
