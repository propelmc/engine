//! The frames that the stack doesn't make or read by itself.

use propel_proto::guest::{GUEST_GATEWAY, GUEST_IP, GUEST_MAC_BYTES};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, ETHERNET_HEADER_LEN, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, IPV4_HEADER_LEN, IpProtocol, Ipv4Packet, Ipv4Repr, TcpPacket, UDP_HEADER_LEN, UdpPacket,
    UdpRepr,
};
use std::net::SocketAddrV4;

/// The link's MTU: larger packets, fewer of them. Nothing else is on it.
pub const MTU: usize = 16000;
/// An Ethernet frame's header.
pub const ETHERNET: usize = ETHERNET_HEADER_LEN;
/// The most a datagram carries on this link.
pub const LARGEST_DATAGRAM: usize = MTU - IPV4_HEADER_LEN - UDP_HEADER_LEN;

/// [`GUEST_MAC_BYTES`], and the gateway's own.
pub const GUEST: EthernetAddress = EthernetAddress(GUEST_MAC_BYTES);
pub const GATEWAY: EthernetAddress = EthernetAddress([0x06, 0x00, 0xac, 0x10, 0x00, 0x01]);

/// A frame with `len` bytes in it, which `fill` writes.
fn frame(ethernet: EthernetRepr, len: usize, fill: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let mut b = vec![0; ETHERNET + len];
    let mut f = EthernetFrame::new_unchecked(&mut b[..]);
    ethernet.emit(&mut f);
    fill(f.payload_mut());
    b
}

/// A UDP packet from `from` to the guest's port `to`.
pub fn datagram(from: SocketAddrV4, to: u16, data: &[u8]) -> Vec<u8> {
    let ethernet = EthernetRepr {
        src_addr: GATEWAY,
        dst_addr: GUEST,
        ethertype: EthernetProtocol::Ipv4,
    };
    let ip = Ipv4Repr {
        src_addr: *from.ip(),
        dst_addr: GUEST_IP,
        next_header: IpProtocol::Udp,
        payload_len: UDP_HEADER_LEN + data.len(),
        hop_limit: 64,
    };
    let udp = UdpRepr {
        src_port: from.port(),
        dst_port: to,
    };
    frame(ethernet, IPV4_HEADER_LEN + ip.payload_len, |b| {
        let mut p = Ipv4Packet::new_unchecked(b);
        ip.emit(&mut p, &ChecksumCapabilities::default());
        udp.emit(
            &mut UdpPacket::new_unchecked(p.payload_mut()),
            &ip.src_addr.into(),
            &ip.dst_addr.into(),
            data.len(),
            |b| b.copy_from_slice(data),
            &ChecksumCapabilities::ignored(),
        );
    })
}

/// The guest's ARP question for its gateway, which tells the stack where the guest is without
/// asking it.
pub fn introduction() -> Vec<u8> {
    let ethernet = EthernetRepr {
        src_addr: GUEST,
        dst_addr: EthernetAddress::BROADCAST,
        ethertype: EthernetProtocol::Arp,
    };
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: GUEST,
        source_protocol_addr: GUEST_IP,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: GUEST_GATEWAY,
    };
    frame(ethernet, arp.buffer_len(), |b| {
        arp.emit(&mut ArpPacket::new_unchecked(b));
    })
}

/// A flow out of the guest: its port, and where it goes.
pub type Key = (u16, SocketAddrV4);

/// What a frame of the guest is about.
#[derive(Debug, PartialEq, Eq)]
pub enum Wants<'a> {
    /// A new TCP connection.
    Connect(Key),
    Udp(Key, &'a [u8]),
    /// What the stack knows: ARP, the connections there are, a ping of the gateway.
    Stack,
    /// Nothing that anybody here answers: it says that it comes from someone else, is only a part of a
    /// packet, or makes no sense.
    Nothing,
}

pub fn wants(f: &[u8]) -> Wants<'_> {
    understand(f).unwrap_or(Wants::Nothing)
}

fn understand(f: &[u8]) -> Option<Wants<'_>> {
    let f = EthernetFrame::new_checked(f).ok()?;
    if f.ethertype() == EthernetProtocol::Arp {
        return Some(Wants::Stack);
    }
    if f.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip = Ipv4Packet::new_checked(f.payload()).ok()?;
    let whole = !ip.more_frags() && ip.frag_offset() == 0;
    if usize::from(ip.header_len()) < IPV4_HEADER_LEN || ip.src_addr() != GUEST_IP || !whole {
        return None;
    }
    let to = |port| SocketAddrV4::new(ip.dst_addr(), port);
    match ip.next_header() {
        IpProtocol::Tcp => {
            let t = TcpPacket::new_checked(ip.payload()).ok()?;
            Some(if t.syn() && !t.ack() {
                Wants::Connect((t.src_port(), to(t.dst_port())))
            } else {
                Wants::Stack
            })
        }
        IpProtocol::Udp => {
            let u = UdpPacket::new_checked(ip.payload()).ok()?;
            Some(Wants::Udp((u.src_port(), to(u.dst_port())), u.payload()))
        }
        // The stack has every address, but answers for its own only.
        _ => (ip.dst_addr() == GUEST_GATEWAY).then_some(Wants::Stack),
    }
}
