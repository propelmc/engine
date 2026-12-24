//! The other end of the guest's network card: a small TCP/IP stack in this process, so there is no
//! root, no bridge and no TAP. It is the guest's gateway, [`GUEST_GATEWAY`], the same for every guest.
//!
//! - **In:** a client of a forwarded port (a listener on the host's loopback) becomes a connection
//!   from the gateway to the guest's port.
//! - **Out**, with egress only: once a guest's SYN arrives, the connection is made from here, and
//!   the guest gets its answer when the other side has accepted, else a reset. UDP is relayed, one
//!   socket per flow. Nothing that is [`off_limits`] is ever reached: no guest opens a connection to
//!   this machine, its network or another guest.
//! - **To another guest's game port**, the one exception, only for a server that was made a proxy of it
//!   ([`Backend`]), with or without egress. This side goes to the other VM's own Unix socket and says
//!   [`GAME`] there, and the stack behind that one makes a client of it: from the gateway, as any other.
//!   The list of them changes while the VM runs ([`Link::reach`]); a connection to one that is no longer
//!   in it ends with that. A backend knows nothing of it, and a server without a group has an empty list.
//!
//! [`card`] is the device, reached by the CPUs; [`stack`] runs on a thread of its own ([`start`]), with
//! [`flow`] as one TCP connection and [`frame`] what it makes and reads of frames by itself. What holds
//! for all of it, whatever the guest does:
//!
//! - **Every queue has an end.** The card's holds what the guest hasn't taken yet: while it is full
//!   the stack sends nothing (TCP waits by itself) and reads no datagrams. Frames from a guest that
//!   sends faster than the stack takes them are dropped, as on any cable, and so are those that say
//!   they come from somebody else.
//! - **Every connection ends** with either of its two sides, and one that the guest never answers
//!   after [`ANSWER`]. The other side always hears of it: of a goodbye once everything before it has
//!   arrived, else of a reset, which waits for room if there is none. (Between two VMs' programs there is
//!   no reset, only the end: what the other side says after that is what gets one.) Clients and the
//!   guest's own connections are counted apart, so that neither can take all the room of the other.
//! - **A listener lives for one frame**, the SYN it was made for: smoltcp's know a port, not whom they
//!   wait for, and would take any other connection's. One that the guest resets before it is up
//!   listens again in smoltcp; it is closed before the next frame (`Stack::frame`).
//! - **Nobody sleeps on work.** The stack looks for room with the card locked, and says there if it
//!   waits for some; the card rings once there is. A guest that takes nothing more is asked now and
//!   then whether it does again.

mod card;
mod flow;
mod frame;
mod stack;

pub use card::{Card, Link, Shared};

use crate::wire::Backend;
use propel_proto::egress::nat_blocked;
#[cfg(doc)]
use propel_proto::guest::GUEST_GATEWAY;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::time::Duration;

/// Frames waiting in either direction.
const WAITING: usize = 1024;
/// How long the guest has to answer a new connection, or to take its reset.
const ANSWER: Duration = Duration::from_secs(10);

/// What a proxy's side says first on the vsock of a backend's VM, for its game port. The guest's own words
/// come after it, and nobody reads those as anything else.
pub const GAME: &str = "GAME\n";

/// Whether no guest may reach `ip`: it is in one of [`propel_proto::egress::NAT_BLOCKED`], or this
/// machine's own, whatever network it is on (Linux's rules drop what a guest sends to the host itself).
pub fn off_limits(ip: Ipv4Addr) -> bool {
    nat_blocked(ip) || own().is_none_or(|own| own.contains(&ip))
}

/// The addresses this machine has right now: they come and go with its networks.
fn own() -> Option<Vec<Ipv4Addr>> {
    let mut all = Vec::new();
    // SAFETY: a list that getifaddrs made, walked to its end and then given back; an address of family
    // AF_INET is a sockaddr_in.
    unsafe {
        let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&raw mut first) != 0 {
            return None;
        }
        let mut at = first;
        while let Some(i) = at.as_ref() {
            if !i.ifa_addr.is_null() && i32::from((*i.ifa_addr).sa_family) == libc::AF_INET {
                let a = i.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                all.push(Ipv4Addr::from_bits(u32::from_be(a.sin_addr.s_addr)));
            }
            at = i.ifa_next;
        }
        libc::freeifaddrs(first);
    }
    Some(all)
}

/// What the network of one guest is.
#[derive(Debug)]
pub struct Setup {
    /// Listeners of the host and the guest ports behind them.
    pub ports: Vec<(TcpListener, u16)>,
    /// Whether the guest reaches the internet, and what of it not ([`off_limits`]).
    pub egress: bool,
    pub off_limits: fn(Ipv4Addr) -> bool,
    /// The other guests it reaches all the same.
    pub backends: Vec<Backend>,
}

/// Starts the stack behind `dev`, once, on a thread of its own.
pub fn start(dev: Shared, setup: Setup) -> io::Result<()> {
    let mut s = stack::Stack::new(dev, setup)?;
    std::thread::Builder::new()
        .name("net".into())
        .stack_size(256 << 10)
        .spawn(move || {
            loop {
                s.step();
            }
        })
        .map(drop)
}

#[cfg(test)]
mod tests;
