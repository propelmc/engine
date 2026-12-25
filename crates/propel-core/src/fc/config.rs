//! The Firecracker configuration of a cold boot (spec §4.1), as the exact API calls in order.
//!
//! The paths a snapshot records — drives, the vsock socket, the TAP — must be stable (§2.1
//! absolute-path invariant): drives are content-addressed absolute paths, the vsock is the
//! relative `v.sock` (every Firecracker runs with `cwd` = its instance directory), and the TAP is
//! always `tap0` inside the slot's own netns. A durable boot's server drive is the relative
//! `vol.ext4` too: a symlink in the instance directory to the volume's `disk.ext4`, so a
//! hibernate snapshot restored in another instance directory reopens the same volume.

use crate::instance::Drive;
use propel_proto::guest::{GUEST_CID, GUEST_MAC, GuestMode, VOLUME_DRIVE, boot_cmdline};
/// The TAP inside every slot netns, and the vsock socket and the console's log relative to the
/// instance directory (Firecracker's cwd) — shared with the guest side of the contract and with
/// macOS's VM host.
pub use propel_proto::guest::{SERIAL_LOG, TAP, VSOCK_UDS};
use serde_json::{Value, json};
use std::path::PathBuf;

pub const API_SOCK: &str = "api.sock";
pub const FC_LOG: &str = "fc.log";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootConfig {
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    /// The server image (ignored in durable mode, whose drive is always [`VOLUME_DRIVE`]).
    pub server: PathBuf,
    pub mode: GuestMode,
    pub vcpus: u32,
    pub mem_mib: u32,
    /// Boot without `init_on_free=1` ([`propel_proto::guest::KERNEL_CMDLINE_FAST`]).
    pub fast_boot: bool,
}

/// One `PUT` API call (every boot-time call is a `PUT`).
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub path: &'static str,
    pub body: Value,
}

fn put(path: &'static str, body: Value) -> Call {
    Call { path, body }
}

/// On x86, the guest isn't offered `KVM_FEATURE_PV_UNHALT` (bit 7 of EAX in KVM's CPUID leaf), and so has no
/// paravirtual spinlocks. With those a CPU that waits for a lock halts, interrupts off, until the lock's owner has KVM
/// wake it, and a host kernel from 6.15 on forgets that when a page arrives for the same CPU just then: it sleeps for
/// good, and the server with it. (`kvm_arch_async_page_present` goes through `kvm_set_mp_state`, which clears
/// `pv_unhalted`.) A restore through userfaultfd has thousands of pages arrive: on some hosts one in five never
/// answered. The guest's kernel then takes the lock it has for virtual machines. (`nopvspin` gives it the one for real
/// machines, which it avoids where a CPU can be taken from it.)
fn cpu_call(arch: &str) -> Option<Call> {
    (arch == "x86_64").then(|| {
        let bitmap = format!("0b{}0{}", "x".repeat(24), "x".repeat(7));
        put(
            "/cpu-config",
            json!({"cpuid_modifiers": [{"leaf": "0x40000001", "subleaf": "0x0", "flags": 0,
                "modifiers": [{"register": "eax", "bitmap": bitmap}]}]}),
        )
    })
}

impl BootConfig {
    /// The guest kernel's command line.
    pub fn cmdline(&self) -> String {
        boot_cmdline(self.mode, self.fast_boot, self.mem_mib)
    }

    /// Every configuration call, then `InstanceStart`. Boot memory is always ordinary
    /// memory (no `huge_pages`), so one snapshot restores under both memory backings (§6.2); the
    /// kernel makes its 2 MiB pages (`crate::thp`).
    pub fn calls(&self) -> Vec<Call> {
        let [root, server] = self.drive_calls();
        let mut calls = vec![
            put(
                "/boot-source",
                json!({"kernel_image_path": self.kernel, "boot_args": self.cmdline()}),
            ),
            root,
            server,
            put(
                "/machine-config",
                json!({"vcpu_count": self.vcpus, "mem_size_mib": self.mem_mib, "smt": false}),
            ),
            put(
                "/network-interfaces/eth0",
                json!({"iface_id": "eth0", "guest_mac": GUEST_MAC, "host_dev_name": TAP}),
            ),
            put("/vsock", json!({"guest_cid": GUEST_CID, "uds_path": VSOCK_UDS})),
            put("/entropy", json!({})),
        ];
        calls.extend(cpu_call(std::env::consts::ARCH));
        calls.push(put("/actions", json!({"action_type": "InstanceStart"})));
        calls
    }
}

impl BootConfig {
    /// The guest's drives: `/dev/vda`, its root, and `/dev/vdb`, the server: the image read-only in a
    /// run boot, read-write in a bake; in a durable boot the volume through the relative
    /// [`VOLUME_DRIVE`].
    pub fn drives(&self) -> [Drive; 2] {
        let root = Drive {
            path: self.rootfs.clone(),
            read_only: true,
        };
        let server = match self.mode {
            GuestMode::Durable => Drive {
                path: VOLUME_DRIVE.into(),
                read_only: false,
            },
            mode => Drive {
                path: self.server.clone(),
                read_only: mode == GuestMode::Run,
            },
        };
        [root, server]
    }

    /// The calls for [`BootConfig::drives`]. A volume has a write-back cache, so that the guest's
    /// flush is a host `fsync`.
    fn drive_calls(&self) -> [Call; 2] {
        let [root, server] = self.drives();
        let mut volume = json!({"drive_id": "server", "path_on_host": server.path, "is_root_device": false,
            "is_read_only": server.read_only});
        if self.mode == GuestMode::Durable {
            volume["cache_type"] = "Writeback".into();
        }
        [
            put(
                "/drives/rootfs",
                json!({"drive_id": "rootfs", "path_on_host": root.path, "is_root_device": true,
                    "is_read_only": root.read_only}),
            ),
            put("/drives/server", volume),
        ]
    }
}

/// `firecracker` argv after the binary: the API socket and log, both relative to the cwd.
pub fn args() -> Vec<String> {
    ["--api-sock", API_SOCK, "--level", "Warning", "--log-path", FC_LOG]
        .map(str::to_owned)
        .to_vec()
}

/// A Full snapshot into `dst`, not synced to disk: `dst` is staging, read back on this boot and
/// removed, and what a snapshot keeps of it is synced at its commit
/// ([`crate::snapshots::commit`]). Firecracker's default, an `fsync` of both files before it
/// answers, would hold a dump staged on disk until its last byte is written.
pub fn snapshot_body(dst: &crate::vm::StagingDir) -> serde_json::Value {
    json!({
        "snapshot_type": "Full",
        "snapshot_path": dst.vmstate(),
        "mem_file_path": dst.mem(),
        "sync_snapshot_files": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use propel_proto::guest::kernel_cmdline;

    fn cfg(mode: GuestMode) -> BootConfig {
        BootConfig {
            kernel: "/var/lib/propel/runtime/kernel/vmlinux-6.1.155-x86_64".into(),
            rootfs: "/var/lib/propel/runtime/rootfs/sha256-ab.ext4".into(),
            server: "/var/lib/propel/images/sha256-cd.ext4".into(),
            mode,
            vcpus: 2,
            mem_mib: 2048,
            fast_boot: false,
        }
    }

    #[test]
    fn run_boot_matches_the_spec_call_sequence() {
        let calls = cfg(GuestMode::Run).calls();
        let wire: Vec<(String, Value)> = calls
            .iter()
            .filter(|c| c.path != "/cpu-config")
            .map(|c| (format!("PUT {}", c.path), c.body.clone()))
            .collect();
        assert_eq!(
            wire,
            vec![
                (
                    "PUT /boot-source".into(),
                    json!({"kernel_image_path":"/var/lib/propel/runtime/kernel/vmlinux-6.1.155-x86_64",
                    "boot_args":"console=ttyS0 reboot=k panic=1 ro root=/dev/vda rootfstype=ext4 init=/sbin/propel-guest-init quiet loglevel=3 init_on_free=1"})
                ),
                (
                    "PUT /drives/rootfs".into(),
                    json!({"drive_id":"rootfs","path_on_host":"/var/lib/propel/runtime/rootfs/sha256-ab.ext4","is_root_device":true,"is_read_only":true})
                ),
                (
                    "PUT /drives/server".into(),
                    json!({"drive_id":"server","path_on_host":"/var/lib/propel/images/sha256-cd.ext4","is_root_device":false,"is_read_only":true})
                ),
                (
                    "PUT /machine-config".into(),
                    json!({"vcpu_count":2,"mem_size_mib":2048,"smt":false})
                ),
                (
                    "PUT /network-interfaces/eth0".into(),
                    json!({"iface_id":"eth0","guest_mac":"06:00:AC:10:00:02","host_dev_name":"tap0"})
                ),
                ("PUT /vsock".into(), json!({"guest_cid":3,"uds_path":"v.sock"})),
                ("PUT /entropy".into(), json!({})),
                ("PUT /actions".into(), json!({"action_type":"InstanceStart"})),
            ]
        );
        // Never hugepage-backed boot memory.
        assert!(calls.iter().all(|c| c.body.get("huge_pages").is_none()));
    }

    #[test]
    fn an_x86_guest_has_no_paravirtual_spinlocks() {
        let call = cpu_call("x86_64").unwrap();
        assert_eq!(call.path, "/cpu-config");
        assert_eq!(
            call.body,
            json!({"cpuid_modifiers":[{"leaf":"0x40000001","subleaf":"0x0","flags":0,
                "modifiers":[{"register":"eax","bitmap":"0bxxxxxxxxxxxxxxxxxxxxxxxx0xxxxxxx"}]}]})
        );
        // Arm has none, and Firecracker refuses a CPUID there.
        assert_eq!(cpu_call("aarch64"), None);
        // Every boot has it, and before the start.
        for mode in [GuestMode::Run, GuestMode::Bake, GuestMode::Durable] {
            let calls = cfg(mode).calls();
            let at = calls.iter().position(|c| c.path == "/cpu-config");
            assert_eq!(at.is_some(), cfg!(target_arch = "x86_64"));
            assert!(at.is_none_or(|i| calls[i] == call && i + 1 < calls.len()));
            assert_eq!(calls.last().unwrap().path, "/actions");
        }
    }

    #[test]
    fn a_fast_boot_leaves_init_on_free_out_and_changes_nothing_else() {
        for mode in [GuestMode::Run, GuestMode::Bake] {
            let slow = cfg(mode).calls();
            let mut fast = BootConfig {
                fast_boot: true,
                ..cfg(mode)
            }
            .calls();
            let args = |c: &Call| c.body["boot_args"].as_str().unwrap().to_owned();
            assert!(args(&slow[0]).contains(" init_on_free=1"));
            assert_eq!(args(&fast[0]), args(&slow[0]).replace(" init_on_free=1", ""));
            fast[0] = slow[0].clone();
            assert_eq!(fast, slow);
        }
    }

    #[test]
    fn bake_boot_writes_the_server_drive_and_marks_the_cmdline() {
        let calls = cfg(GuestMode::Bake).calls();
        assert_eq!(calls[2].body["is_read_only"], false);
        assert!(
            calls[0].body["boot_args"]
                .as_str()
                .unwrap()
                .ends_with(" propel.mode=bake")
        );
        assert_eq!(calls[1].body["is_read_only"], true, "the root stays read-only");
    }

    #[test]
    fn durable_boot_writes_the_volume_through_its_relative_link() {
        let calls = cfg(GuestMode::Durable).calls();
        assert_eq!(
            calls[2].body,
            json!({"drive_id":"server","path_on_host":"vol.ext4","is_root_device":false,
                   "is_read_only":false,"cache_type":"Writeback"})
        );
        assert!(
            calls[0].body["boot_args"]
                .as_str()
                .unwrap()
                .ends_with(" propel.mode=durable")
        );
        assert_eq!(calls[1].body["is_read_only"], true, "the root stays read-only");
    }

    #[test]
    fn drive_order_matches_the_guest_device_names() {
        // Firecracker attaches drives as virtio-blk in configuration order: the first is
        // `/dev/vda`, the second `/dev/vdb`. The guest mounts by those names.
        use propel_proto::guest::{ROOT_DEVICE, SERVER_DEVICE};
        let calls = cfg(GuestMode::Run).calls();
        let drives: Vec<_> = calls
            .iter()
            .filter(|c| c.path.starts_with("/drives/"))
            .map(|c| c.body["drive_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(drives, ["rootfs", "server"]);
        assert_eq!(ROOT_DEVICE, "/dev/vda");
        assert_eq!(SERVER_DEVICE, "/dev/vdb");
        assert!(kernel_cmdline(GuestMode::Run).contains(&format!("root={ROOT_DEVICE}")));
    }

    #[test]
    fn firecracker_args_are_relative_to_the_instance_dir() {
        assert_eq!(
            args(),
            [
                "--api-sock",
                "api.sock",
                "--level",
                "Warning",
                "--log-path",
                "fc.log"
            ]
        );
    }

    /// The host's paths, joined as where Firecracker runs.
    #[cfg(unix)]
    #[test]
    fn the_api_bodies_match_firecracker_1_18() {
        let dst = crate::vm::StagingDir::new("/run/propel/shm/staging/op_1");
        assert_eq!(
            snapshot_body(&dst),
            json!({"snapshot_type": "Full",
                   "snapshot_path": "/run/propel/shm/staging/op_1/vmstate",
                   "mem_file_path": "/run/propel/shm/staging/op_1/mem",
                   "sync_snapshot_files": false})
        );
    }
}
