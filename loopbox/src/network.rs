//! `--net bridge`: a veth pair from the container to the bridge `loopbr0`.
//!
//! Host side (the supervisor or monitor, before init exists):
//!   1. under the IPAM lock: make the bridge if missing, lease an address,
//!      create the veth pair, attach the host end to the bridge, bring it up;
//!   2. bind the published ports and fork the proxy.
//!
//! Container side (init, while it still has every capability):
//!   3. before unshare(CLONE_NEWNET): open a netlink socket. A socket stays
//!      in the namespace it was created in, whatever its owner does later;
//!   4. after: open /proc/self/ns/net and, through the old socket, move the
//!      peer end into that namespace (IFLA_NET_NS_FD). No handshake with the
//!      host is needed;
//!   5. through a new socket, in the new namespace: rename the peer to eth0,
//!      give it the address, bring it and lo up, add the default route.
//!
//! When the container's network namespace dies, the kernel destroys both
//! ends of the pair. The supervisor then deletes the host end if it is
//! still there (setup failed before step 4) and returns the lease.
//!
//! Leases live in /run/loopbox/net/<inode of the network namespace>/, one
//! IPAM per namespace, exactly as the bridge is one per namespace.

use crate::container::annotate;
use crate::ipam::{self, Lease};
use crate::netlink::{self, Netlink};
use crate::sys::{self, Pid};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

const NET_ROOT: &str = "/run/loopbox/net";

/// One container's place on the bridge.
#[derive(Debug)]
pub struct Attachment {
    pub addr: Ipv4Addr,
    pub host: String,
    pub peer: String,
    dir: PathBuf,
    proxy: Option<Pid>,
}

fn state_dir() -> io::Result<PathBuf> {
    let netns = fs::metadata("/proc/self/ns/net")?.ino();
    let dir = PathBuf::from(NET_ROOT).join(netns.to_string());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

/// Runs `f` with the IPAM lock held and the leases loaded; saves them after.
fn with_leases<T>(
    dir: &std::path::Path,
    f: impl FnOnce(&Netlink, &mut Vec<Lease>) -> io::Result<T>,
) -> io::Result<T> {
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))?;
    sys::lock(lock.as_raw_fd(), sys::LOCK_EX)?;
    let path = dir.join("leases");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut leases =
        ipam::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let nl = Netlink::open()?;
    let result = f(&nl, &mut leases)?;
    let tmp = dir.join("leases.tmp");
    fs::write(&tmp, ipam::format(&leases))?;
    fs::rename(&tmp, &path)?;
    Ok(result)
    // `lock` closes here, releasing the flock.
}

fn ensure_bridge(nl: &Netlink) -> io::Result<u32> {
    let index = match netlink::index_of(ipam::BRIDGE) {
        Some(index) => index,
        None => {
            nl.add_bridge(ipam::BRIDGE)
                .map_err(|e| annotate(e, "create bridge loopbr0"))?;
            let index = netlink::index_of(ipam::BRIDGE).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "bridge loopbr0 vanished")
            })?;
            nl.add_address(index, ipam::GATEWAY, ipam::PREFIX)
                .map_err(|e| annotate(e, "address of loopbr0"))?;
            index
        }
    };
    nl.set_up(index)
        .map_err(|e| annotate(e, "bring loopbr0 up"))?;
    Ok(index)
}

/// Host side, steps 1 and 2. `publish` is (host port, container port).
pub fn attach(name: &str, publish: &[(u16, u16)]) -> io::Result<Attachment> {
    // Ports first: a port in use fails the container before anything is
    // created that would need undoing.
    let mut listeners = Vec::new();
    for &(host, _) in publish {
        let listener = TcpListener::bind(("0.0.0.0", host))
            .map_err(|e| annotate(e, &format!("publish port {host}")))?;
        listeners.push(listener);
    }
    let dir = state_dir().map_err(|e| annotate(e, NET_ROOT))?;
    let (addr, host, peer) = with_leases(&dir, |nl, leases| {
        let bridge = ensure_bridge(nl)?;
        let addr = ipam::allocate(leases, name, |veth| netlink::index_of(veth).is_some())
            .map_err(|e| io::Error::new(io::ErrorKind::AddrNotAvailable, e))?;
        let host = ipam::veth_name(addr);
        let peer = format!("lp{:08x}", u32::from(addr));
        let created = nl
            .add_veth(&host, &peer)
            .map_err(|e| annotate(e, &format!("create veth {host}")))
            .and_then(|()| {
                let index = netlink::index_of(&host).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, format!("veth {host} vanished"))
                })?;
                nl.set_master(index, bridge)?;
                nl.set_up(index)
            });
        if let Err(err) = created {
            if let Some(index) = netlink::index_of(&host) {
                let _ = nl.delete_link(index);
            }
            ipam::release(leases, addr);
            return Err(err);
        }
        Ok((addr, host, peer))
    })?;
    let mut attachment = Attachment {
        addr,
        host,
        peer,
        dir,
        proxy: None,
    };
    if !listeners.is_empty() {
        let ports: Vec<(TcpListener, SocketAddrV4)> = listeners
            .into_iter()
            .zip(publish)
            .map(|(l, &(_, port))| (l, SocketAddrV4::new(addr, port)))
            .collect();
        match sys::fork_process() {
            Ok(sys::Fork::Child) => {
                // The proxy lives exactly as long as whoever forked it.
                let _ = sys::die_with_parent(sys::SIGKILL);
                keep_only(&ports);
                crate::proxy::serve(ports)
            }
            Ok(sys::Fork::Parent(pid)) => attachment.proxy = Some(pid),
            Err(err) => {
                attachment.release();
                return Err(annotate(err, "fork the port proxy"));
            }
        }
    }
    Ok(attachment)
}

/// In the proxy: stdio on /dev/null and every other inherited descriptor
/// closed except the listeners. Whoever waits for end of file on a pipe
/// (`create` on the errors pipe, the log pump on the log pipe) must never
/// wait for the proxy, and the proxy must not keep a lock file held.
fn keep_only(ports: &[(TcpListener, SocketAddrV4)]) {
    extern "C" {
        fn close(fd: i32) -> i32;
    }
    if let Ok(null) = sys::open_null() {
        for fd in 0..3 {
            let _ = sys::duplicate_onto(&null, fd, false);
        }
    }
    let keep: Vec<i32> = ports.iter().map(|(l, _)| l.as_raw_fd()).collect();
    let open: Vec<i32> = match fs::read_dir("/proc/self/fd") {
        Ok(entries) => entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
        Err(_) => return,
    };
    // The read_dir descriptor itself is closed by now; closing its number
    // again fails with EBADF, which is harmless with a raw close(2) (an
    // OwnedFd would abort a debug build on it).
    for fd in open {
        if fd > 2 && !keep.contains(&fd) {
            // SAFETY: an inherited descriptor nothing in this process uses.
            unsafe { close(fd) };
        }
    }
}

impl Attachment {
    /// Stops the proxy, removes the host end if it is still there, and
    /// returns the address.
    pub fn release(&mut self) {
        if let Some(pid) = self.proxy.take() {
            let _ = sys::send_signal(pid, sys::SIGKILL);
            let _ = sys::wait_for(pid);
        }
        let (addr, host) = (self.addr, self.host.clone());
        let _ = with_leases(&self.dir, |nl, leases| {
            if let Some(index) = netlink::index_of(&host) {
                let _ = nl.delete_link(index);
            }
            ipam::release(leases, addr);
            Ok(())
        });
    }
}

/// What init needs, opened before it leaves the host's network namespace.
pub struct InitSide {
    host: Netlink,
    peer_index: u32,
    peer: String,
    addr: Ipv4Addr,
}

/// Container side, step 3.
pub fn before_unshare(attachment: &Attachment) -> io::Result<InitSide> {
    let peer_index = netlink::index_of(&attachment.peer).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("veth {} is missing", attachment.peer),
        )
    })?;
    Ok(InitSide {
        host: Netlink::open()?,
        peer_index,
        peer: attachment.peer.clone(),
        addr: attachment.addr,
    })
}

/// Container side, steps 4 and 5. Call right after unshare(CLONE_NEWNET).
pub fn after_unshare(side: InitSide) -> io::Result<()> {
    let own = File::open("/proc/self/ns/net")?;
    side.host
        .move_to_netns_fd(side.peer_index, own.as_raw_fd())
        .map_err(|e| annotate(e, "move veth into the container"))?;
    drop(side.host);
    let nl = Netlink::open()?;
    let index = netlink::index_of(&side.peer)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "veth did not arrive"))?;
    nl.rename(index, "eth0")?;
    nl.add_address(index, side.addr, ipam::PREFIX)
        .map_err(|e| annotate(e, "address of eth0"))?;
    nl.set_up(index).map_err(|e| annotate(e, "bring eth0 up"))?;
    let lo =
        netlink::index_of("lo").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no lo"))?;
    nl.set_up(lo).map_err(|e| annotate(e, "bring lo up"))?;
    nl.add_default_route(ipam::GATEWAY)
        .map_err(|e| annotate(e, "default route"))?;
    Ok(())
}
