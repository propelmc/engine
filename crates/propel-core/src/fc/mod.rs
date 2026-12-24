//! Firecracker: the API client ([`api`]), the cold-boot configuration ([`config`]), and on
//! Linux the `fc-spawner` thread ([`spawner`]) and per-instance cgroups ([`cgroup`]).
//! [`crate::vmm`] runs a VM with them.

#[cfg(unix)]
pub mod api;
#[cfg(target_os = "linux")]
pub mod cgroup;
pub mod config;
#[cfg(target_os = "linux")]
pub mod spawner;
