//! The guest's mounts (spec §4.1, §4.2 step 1), as data: the plan is pure and tested; only
//! [`linux::apply`] calls `mount(2)`.
//!
//! Run mode: `/dev/vdb` read-only (`noload`: no journal replay on a read-only image) at
//! `/srv/paper`, an overlay with its upper layer on the `/run` tmpfs at `/srv/server`, so every
//! runtime write lands in guest RAM and therefore inside the snapshot. Bake mode mounts
//! `/dev/vdb` read-write directly at `/srv/server`: the bake writes the image itself. Durable
//! mode mounts the same way: `/dev/vdb` is the instance's persistent volume, and every write
//! goes to it.

pub use propel_proto::guest::SERVER_DEVICE;
use propel_proto::guest::{GuestMode, LaunchVm, SERVER_DIR, SERVER_LOWER_DIR};

pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;

pub const OV_UPPER: &str = "/run/ov/upper";
pub const OV_WORK: &str = "/run/ov/work";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub source: &'static str,
    pub target: &'static str,
    pub fstype: &'static str,
    pub flags: u64,
    pub data: String,
    /// Directories created (under an already-mounted parent) before mounting.
    pub mkdir: &'static [&'static str],
    /// `EBUSY` means "already mounted" and is fine (the kernel may automount devtmpfs).
    pub busy_ok: bool,
}

fn m(source: &'static str, target: &'static str, fstype: &'static str, flags: u64, data: &str) -> Mount {
    Mount {
        source,
        target,
        fstype,
        flags,
        data: data.to_owned(),
        mkdir: &[],
        busy_ok: false,
    }
}

/// The API filesystems, mounted first (the mode is on `/proc/cmdline`).
pub fn api() -> Vec<Mount> {
    vec![
        m("proc", "/proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, ""),
        m("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NODEV | MS_NOEXEC, ""),
        Mount {
            busy_ok: true,
            ..m("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, "mode=0755")
        },
        Mount {
            mkdir: &["/dev/pts"],
            ..m(
                "devpts",
                "/dev/pts",
                "devpts",
                MS_NOSUID | MS_NOEXEC,
                "mode=0620,ptmxmode=0666",
            )
        },
    ]
}

/// The server image, which holds `launch.json`.
pub fn server(mode: GuestMode) -> Mount {
    match mode {
        GuestMode::Run => m(SERVER_DEVICE, SERVER_LOWER_DIR, "ext4", MS_RDONLY, "noload"),
        GuestMode::Bake | GuestMode::Durable => m(SERVER_DEVICE, SERVER_DIR, "ext4", 0, ""),
    }
}

/// After `launch.json`: the size-capped tmpfs mounts, then (run mode) the overlay.
pub fn late(mode: GuestMode, vm: LaunchVm) -> Vec<Mount> {
    let mut v = vec![
        m(
            "tmpfs",
            "/run",
            "tmpfs",
            MS_NOSUID | MS_NODEV,
            &format!("size={}m,mode=0755", vm.run_mib),
        ),
        m(
            "tmpfs",
            "/tmp",
            "tmpfs",
            MS_NOSUID | MS_NODEV,
            &format!("size={}m,mode=1777", vm.tmp_mib),
        ),
    ];
    if mode == GuestMode::Run {
        v.push(Mount {
            mkdir: &["/run/ov", OV_UPPER, OV_WORK],
            // `redirect_dir`: without it the kernel refuses to rename a directory of the image
            // (EXDEV). Java's `File.renameTo` just says no then, and Paper up to 1.21, which moves
            // a world's `DIM-1` and `DIM1` out of it as it starts, goes on without them.
            ..m(
                "overlay",
                SERVER_DIR,
                "overlay",
                0,
                &format!("lowerdir={SERVER_LOWER_DIR},upperdir={OV_UPPER},workdir={OV_WORK},redirect_dir=on"),
            )
        });
    }
    v
}

/// Where `launch.json` is once [`server`] is mounted.
pub fn launch_path(mode: GuestMode, gvisor: bool) -> String {
    let dir = match mode {
        // gVisor's server dir is in its root (run) or a bind mount (bake): never a lower dir.
        _ if gvisor => SERVER_DIR,
        GuestMode::Run => SERVER_LOWER_DIR,
        GuestMode::Bake | GuestMode::Durable => SERVER_DIR,
    };
    format!("{dir}/{}", propel_proto::guest::LAUNCH_PATH)
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::Mount;
    use std::ffi::CString;
    use std::io;

    pub fn apply(mounts: &[Mount]) -> io::Result<()> {
        for mt in mounts {
            for d in mt.mkdir {
                match std::fs::create_dir(d) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(io::Error::new(e.kind(), format!("mkdir {d}: {e}"))),
                }
            }
            let c = |s: &str| CString::new(s).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput));
            let (src, tgt, fs, data) = (c(mt.source)?, c(mt.target)?, c(mt.fstype)?, c(&mt.data)?);
            // SAFETY: all pointers are valid C strings for the duration of the call.
            let r = unsafe {
                libc::mount(
                    src.as_ptr(),
                    tgt.as_ptr(),
                    fs.as_ptr(),
                    mt.flags as libc::c_ulong,
                    if mt.data.is_empty() {
                        std::ptr::null()
                    } else {
                        data.as_ptr().cast()
                    },
                )
            };
            if r != 0 {
                let e = io::Error::last_os_error();
                if !(mt.busy_ok && e.raw_os_error() == Some(libc::EBUSY)) {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("mount {} on {} ({}): {e}", mt.source, mt.target, mt.fstype),
                    ));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn mount_errors_name_the_mount() {
            let mt = super::super::m("none", "/nonexistent/propel-mnt", "tmpfs", 0, "");
            let e = super::apply(&[mt]).unwrap_err();
            assert!(
                e.to_string()
                    .contains("mount none on /nonexistent/propel-mnt (tmpfs)"),
                "{e}"
            );
            let mk = super::Mount {
                mkdir: &["/nonexistent/propel/a"],
                ..super::super::m("x", "/", "x", 0, "")
            };
            assert!(
                super::apply(&[mk])
                    .unwrap_err()
                    .to_string()
                    .starts_with("mkdir /nonexistent/propel/a")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_mode_mounts_the_image_read_only_under_an_overlay() {
        let e = api();
        let targets: Vec<_> = e.iter().map(|m| m.target).collect();
        assert_eq!(targets, ["/proc", "/sys", "/dev", "/dev/pts"]);
        let vdb = server(GuestMode::Run);
        assert_eq!(
            (vdb.source, vdb.fstype, vdb.flags, vdb.data.as_str()),
            ("/dev/vdb", "ext4", MS_RDONLY, "noload")
        );
        assert!(e[2].busy_ok && !e[0].busy_ok);
        assert_eq!(e[3].mkdir, ["/dev/pts"]);

        let l = late(
            GuestMode::Run,
            LaunchVm {
                run_mib: 768,
                tmp_mib: 256,
            },
        );
        assert_eq!(l[0].data, "size=768m,mode=0755");
        assert_eq!(l[1].data, "size=256m,mode=1777");
        let ov = &l[2];
        assert_eq!((ov.target, ov.fstype), ("/srv/server", "overlay"));
        assert_eq!(
            ov.data,
            "lowerdir=/srv/paper,upperdir=/run/ov/upper,workdir=/run/ov/work,redirect_dir=on"
        );
        assert_eq!(ov.mkdir, ["/run/ov", "/run/ov/upper", "/run/ov/work"]);
        assert_eq!(
            launch_path(GuestMode::Run, false),
            "/srv/paper/.propel/launch.json"
        );
        assert_eq!(
            launch_path(GuestMode::Run, true),
            "/srv/server/.propel/launch.json"
        );
        assert_eq!(
            launch_path(GuestMode::Bake, true),
            "/srv/server/.propel/launch.json"
        );
    }

    #[test]
    fn durable_mode_mounts_the_volume_read_write_with_no_overlay() {
        let vdb = server(GuestMode::Durable);
        assert_eq!(
            (vdb.source, vdb.target, vdb.flags, vdb.data.as_str()),
            ("/dev/vdb", "/srv/server", 0, "")
        );
        let l = late(
            GuestMode::Durable,
            LaunchVm {
                run_mib: 64,
                tmp_mib: 8,
            },
        );
        let targets: Vec<_> = l.iter().map(|m| m.target).collect();
        assert_eq!(targets, ["/run", "/tmp"]);
        assert_eq!(
            launch_path(GuestMode::Durable, false),
            "/srv/server/.propel/launch.json"
        );
    }

    #[test]
    fn bake_mode_mounts_the_image_read_write_with_no_overlay() {
        let vdb = server(GuestMode::Bake);
        assert_eq!((vdb.target, vdb.flags, vdb.data.as_str()), ("/srv/server", 0, ""));
        let l = late(
            GuestMode::Bake,
            LaunchVm {
                run_mib: 64,
                tmp_mib: 8,
            },
        );
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].data, "size=64m,mode=0755");
        assert_eq!(
            launch_path(GuestMode::Bake, false),
            "/srv/server/.propel/launch.json"
        );
    }
}
