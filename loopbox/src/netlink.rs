//! A tiny rtnetlink client: just what `ip link`, `ip addr` and `ip route`
//! do for loopbox, written against the kernel's wire format.
//!
//! A request is one netlink message:
//!
//! ```text
//! nlmsghdr (16 bytes)  len, type (RTM_*), flags, seq, pid
//! family header        ifinfomsg (16) | ifaddrmsg (8) | rtmsg (12)
//! attributes           rtattr: len u16, type u16, value, padded to 4
//! ```
//!
//! Every request asks for an ACK (NLM_F_ACK); the kernel answers with an
//! NLMSG_ERROR message whose error field is 0 on success or -errno.

use std::ffi::CString;
use std::io;
use std::net::Ipv4Addr;
use std::os::raw::{c_char, c_int, c_uint, c_void};

const AF_NETLINK: c_int = 16;
const AF_INET: u8 = 2;
const NETLINK_ROUTE: c_int = 0;
const SOCK_RAW: c_int = 3;
const SOCK_CLOEXEC: c_int = 0o2_000_000;

const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_SETLINK: u16 = 19;
const RTM_NEWADDR: u16 = 20;
const RTM_NEWROUTE: u16 = 24;

const IFLA_IFNAME: u16 = 3;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const NLA_F_NESTED: u16 = 1 << 15;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_GATEWAY: u16 = 5;

const IFF_UP: u32 = 1;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_BOOT: u8 = 3;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;

#[repr(C)]
struct SockaddrNl {
    family: u16,
    pad: u16,
    pid: u32,
    groups: u32,
}

extern "C" {
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn sendto(
        fd: c_int,
        buf: *const c_void,
        len: usize,
        flags: c_int,
        addr: *const SockaddrNl,
        addrlen: c_uint,
    ) -> isize;
    fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    fn close(fd: c_int) -> c_int;
    fn if_nametoindex(name: *const c_char) -> c_uint;
}

/// A request under construction.
struct Message {
    buf: Vec<u8>,
    nests: Vec<usize>,
}

impl Message {
    fn new(kind: u16, flags: u16) -> Message {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&0u32.to_ne_bytes()); // length, set in finish()
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        buf.extend_from_slice(&1u32.to_ne_bytes()); // sequence number
        buf.extend_from_slice(&0u32.to_ne_bytes()); // port id: the kernel's
        Message {
            buf,
            nests: Vec::new(),
        }
    }

    /// struct ifinfomsg.
    fn ifinfo(mut self, index: u32, flags: u32, change: u32) -> Message {
        self.buf.push(0); // family: AF_UNSPEC
        self.buf.push(0);
        self.buf.extend_from_slice(&0u16.to_ne_bytes()); // device type
        self.buf.extend_from_slice(&(index as i32).to_ne_bytes());
        self.buf.extend_from_slice(&flags.to_ne_bytes());
        self.buf.extend_from_slice(&change.to_ne_bytes());
        self
    }

    fn attr(mut self, kind: u16, value: &[u8]) -> Message {
        let len = 4 + value.len();
        self.buf.extend_from_slice(&(len as u16).to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.pad();
        self
    }

    fn str_attr(self, kind: u16, value: &str) -> Message {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.attr(kind, &bytes)
    }

    fn u32_attr(self, kind: u16, value: u32) -> Message {
        self.attr(kind, &value.to_ne_bytes())
    }

    fn begin(mut self, kind: u16) -> Message {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&0u16.to_ne_bytes());
        self.buf
            .extend_from_slice(&(kind | NLA_F_NESTED).to_ne_bytes());
        self
    }

    fn end(mut self) -> Message {
        let at = self.nests.pop().expect("end() without begin()");
        let len = (self.buf.len() - at) as u16;
        self.buf[at..at + 2].copy_from_slice(&len.to_ne_bytes());
        self
    }

    /// Raw bytes in the middle of an attribute list (the ifinfomsg that
    /// VETH_INFO_PEER carries).
    fn raw(mut self, bytes: &[u8]) -> Message {
        self.buf.extend_from_slice(bytes);
        self
    }

    fn pad(&mut self) {
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        assert!(self.nests.is_empty(), "unbalanced nesting");
        let len = self.buf.len() as u32;
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

/// An open NETLINK_ROUTE socket in the caller's network namespace.
pub struct Netlink {
    fd: c_int,
}

impl Drop for Netlink {
    fn drop(&mut self) {
        // SAFETY: we own the descriptor.
        unsafe { close(self.fd) };
    }
}

impl Netlink {
    pub fn open() -> io::Result<Netlink> {
        // SAFETY: integer arguments only.
        let fd = unsafe { socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Netlink { fd })
    }

    /// Sends one request and waits for its ACK.
    fn request(&self, message: Message) -> io::Result<()> {
        let bytes = message.finish();
        let kernel = SockaddrNl {
            family: AF_NETLINK as u16,
            pad: 0,
            pid: 0,
            groups: 0,
        };
        // SAFETY: bytes and kernel are live for the call.
        let sent = unsafe {
            sendto(
                self.fd,
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
                &kernel,
                std::mem::size_of::<SockaddrNl>() as c_uint,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut reply = [0u8; 4096];
        loop {
            // SAFETY: reply is a live buffer of the given size.
            let n = unsafe { recv(self.fd, reply.as_mut_ptr().cast(), reply.len(), 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return parse_ack(&reply[..n as usize]);
        }
    }

    /// `ip link add NAME type bridge`.
    pub fn add_bridge(&self, name: &str) -> io::Result<()> {
        check_name(name)?;
        self.request(
            Message::new(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL)
                .ifinfo(0, 0, 0)
                .str_attr(IFLA_IFNAME, name)
                .begin(IFLA_LINKINFO)
                .str_attr(IFLA_INFO_KIND, "bridge")
                .end(),
        )
    }

    /// `ip link add HOST type veth peer name PEER`.
    pub fn add_veth(&self, host: &str, peer: &str) -> io::Result<()> {
        check_name(host)?;
        check_name(peer)?;
        // The peer is described by its own ifinfomsg plus attributes,
        // nested inside VETH_INFO_PEER.
        let peer_info = [0u8; 16];
        self.request(
            Message::new(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL)
                .ifinfo(0, 0, 0)
                .str_attr(IFLA_IFNAME, host)
                .begin(IFLA_LINKINFO)
                .str_attr(IFLA_INFO_KIND, "veth")
                .begin(IFLA_INFO_DATA)
                .begin(VETH_INFO_PEER)
                .raw(&peer_info)
                .str_attr(IFLA_IFNAME, peer)
                .end()
                .end()
                .end(),
        )
    }

    /// `ip link del` by index.
    pub fn delete_link(&self, index: u32) -> io::Result<()> {
        self.request(Message::new(RTM_DELLINK, 0).ifinfo(index, 0, 0))
    }

    /// `ip link set up`.
    pub fn set_up(&self, index: u32) -> io::Result<()> {
        self.request(Message::new(RTM_SETLINK, 0).ifinfo(index, IFF_UP, IFF_UP))
    }

    /// `ip link set master BRIDGE`.
    pub fn set_master(&self, index: u32, bridge: u32) -> io::Result<()> {
        self.request(
            Message::new(RTM_SETLINK, 0)
                .ifinfo(index, 0, 0)
                .u32_attr(IFLA_MASTER, bridge),
        )
    }

    /// `ip link set netns FD`: moves the link into the network namespace
    /// that `ns_fd` (an open /proc/<pid>/ns/net) refers to. It disappears
    /// from this one. A descriptor, not a pid: IFLA_NET_NS_PID would be read
    /// in the sender's PID namespace, where init is pid 1.
    pub fn move_to_netns_fd(&self, index: u32, ns_fd: c_int) -> io::Result<()> {
        self.request(
            Message::new(RTM_SETLINK, 0)
                .ifinfo(index, 0, 0)
                .u32_attr(IFLA_NET_NS_FD, ns_fd as u32),
        )
    }

    /// `ip link set name NEW` (the link must be down).
    pub fn rename(&self, index: u32, name: &str) -> io::Result<()> {
        check_name(name)?;
        self.request(
            Message::new(RTM_SETLINK, 0)
                .ifinfo(index, 0, 0)
                .str_attr(IFLA_IFNAME, name),
        )
    }

    /// `ip addr add ADDR/PREFIX dev INDEX`.
    pub fn add_address(&self, index: u32, addr: Ipv4Addr, prefix: u8) -> io::Result<()> {
        let mut header = Message::new(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL);
        // struct ifaddrmsg: family, prefixlen, flags, scope, index.
        header
            .buf
            .extend_from_slice(&[AF_INET, prefix, 0, RT_SCOPE_UNIVERSE]);
        header.buf.extend_from_slice(&index.to_ne_bytes());
        self.request(
            header
                .attr(IFA_LOCAL, &addr.octets())
                .attr(IFA_ADDRESS, &addr.octets()),
        )
    }

    /// `ip route add default via GATEWAY`.
    pub fn add_default_route(&self, gateway: Ipv4Addr) -> io::Result<()> {
        let mut header = Message::new(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL);
        // struct rtmsg: family, dst_len, src_len, tos, table, protocol,
        // scope, type, then u32 flags. dst_len 0 is the default route.
        header.buf.extend_from_slice(&[
            AF_INET,
            0,
            0,
            0,
            RT_TABLE_MAIN,
            RTPROT_BOOT,
            RT_SCOPE_UNIVERSE,
            RTN_UNICAST,
        ]);
        header.buf.extend_from_slice(&0u32.to_ne_bytes());
        self.request(header.attr(RTA_GATEWAY, &gateway.octets()))
    }
}

/// The index of an interface in the caller's namespace, if it exists.
pub fn index_of(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    // SAFETY: live NUL-terminated string.
    let index = unsafe { if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

fn check_name(name: &str) -> io::Result<()> {
    // IFNAMSIZ is 16 with the NUL; '/' and whitespace would confuse sysfs.
    if name.is_empty()
        || name.len() > 15
        || name.contains(|c: char| c == '/' || c.is_whitespace() || c == '\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad interface name {name:?}"),
        ));
    }
    Ok(())
}

/// The kernel's answer: an NLMSG_ERROR with error 0 is the ACK.
fn parse_ack(reply: &[u8]) -> io::Result<()> {
    let short = || io::Error::new(io::ErrorKind::InvalidData, "short netlink reply");
    let header = reply.get(..20).ok_or_else(short)?;
    let kind = u16::from_ne_bytes([header[4], header[5]]);
    if kind != NLMSG_ERROR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected netlink reply type {kind}"),
        ));
    }
    let error = i32::from_ne_bytes([header[16], header[17], header[18], header[19]]);
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(-error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_laid_out_like_the_kernel_expects() {
        let bytes = Message::new(RTM_NEWLINK, NLM_F_CREATE)
            .ifinfo(7, IFF_UP, IFF_UP)
            .str_attr(IFLA_IFNAME, "br0")
            .begin(IFLA_LINKINFO)
            .str_attr(IFLA_INFO_KIND, "bridge")
            .end()
            .finish();
        // 16 header + 16 ifinfomsg + 8 (IFNAME "br0\0") + 4 + 12 (KIND
        // "bridge\0" padded from 11 to 12).
        assert_eq!(bytes.len(), 56);
        assert_eq!(u32::from_ne_bytes(bytes[..4].try_into().unwrap()), 56);
        assert_eq!(u16::from_ne_bytes([bytes[4], bytes[5]]), RTM_NEWLINK);
        let flags = u16::from_ne_bytes([bytes[6], bytes[7]]);
        assert_eq!(flags, NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE);
        assert_eq!(i32::from_ne_bytes(bytes[20..24].try_into().unwrap()), 7);
        assert_eq!(&bytes[32..36], &[8, 0, 3, 0][..]);
        assert_eq!(&bytes[36..40], b"br0\0");
        // The nest's length covers its own header and the padded KIND
        // attribute.
        assert_eq!(u16::from_ne_bytes([bytes[40], bytes[41]]), 4 + 12);
        assert_eq!(
            u16::from_ne_bytes([bytes[42], bytes[43]]),
            IFLA_LINKINFO | NLA_F_NESTED
        );
        assert_eq!(bytes.len() % 4, 0);
    }

    #[test]
    fn acks_and_errors_are_told_apart() {
        let mut ack = vec![0u8; 36];
        ack[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        assert!(parse_ack(&ack).is_ok());
        ack[16..20].copy_from_slice(&(-17i32).to_ne_bytes()); // EEXIST
        assert_eq!(parse_ack(&ack).unwrap_err().raw_os_error(), Some(17));
        ack[4..6].copy_from_slice(&3u16.to_ne_bytes()); // NLMSG_DONE
        assert!(parse_ack(&ack).is_err());
        assert!(parse_ack(&ack[..10]).is_err());
    }

    #[test]
    fn interface_names_are_checked() {
        for bad in ["", "a/b", "a b", "sixteen-chars-xx"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name("loopbr0").is_ok());
        assert!(check_name("fifteen-chars-x").is_ok());
    }
}
