//! Wire types shared by the Propel host (daemon, CLI) and guest (`propel-guest-init`).
//!
//! This crate stays dependency-light (serde + serde_json + hex) because it is compiled into the
//! static-musl guest PID 1.
//!
//! - [`vsock`]: Firecracker hybrid-vsock `CONNECT`/`OK` handshake.
//! - [`line`]: the bounded line reader both newline-framed channels use.
//! - [`step`]: restore STEP line codec on vsock port 53 (the proven Gate B wire).
//! - [`control`]: NDJSON control protocol v1 on vsock port 52.
//! - [`guest`]: the fixed guest identity, the kernel cmdline and `.propel/launch.json`.
//! - [`api`]: HTTP/JSON API v1 DTOs.
//! - [`mds`]: the per-instance metadata service's limits and shapes.
//! - [`plugins`]: plugins for a server that runs already: the exchange, its limits and shapes.
//! - [`egress`]: what no guest reaches.
//! - [`error`]: the stable error-code vocabulary with its HTTP status and CLI exit-code mapping.
//! - [`open_enum!`]: string enums that preserve values a newer writer added.

mod open_enum;

pub mod api;
pub mod control;
pub mod egress;
pub mod error;
pub mod guest;
pub mod line;
pub mod mds;
pub mod plugins;
pub mod step;
pub mod vsock;

pub use error::{ErrorBody, ErrorCode, ErrorObject};

/// HTTP API major version served under `/v1`.
pub const API_VERSION: u32 = 1;
