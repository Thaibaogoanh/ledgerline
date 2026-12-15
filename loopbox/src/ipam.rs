//! IP addresses for bridged containers: one subnet, one gateway, a lease
//! file under a lock. Platform independent except for the locking.
//!
//! ```text
//! loopbr0      10.88.0.1/16   the bridge, the containers' gateway
//! lb0a580002   host end of the veth of the container with 10.88.0.2
//! eth0         10.88.0.2/16   the other end, inside the container
//! ```
//!
//! The host end is named after the address (`lb` + the address in hex), so
//! a lease names its veth and a lease whose veth is gone is known to be
//! dead: when a container's network namespace dies, the kernel destroys
//! both ends of the pair. A lease is written and its veth created under the
//! same lock, so outside the lock every live lease has its veth.

use std::net::Ipv4Addr;

pub const BRIDGE: &str = "loopbr0";
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 88, 0, 1);
pub const PREFIX: u8 = 16;
/// Addresses handed out: 10.88.0.2 to 10.88.255.254.
const FIRST: u32 = u32::from_be_bytes([10, 88, 0, 2]);
const LAST: u32 = u32::from_be_bytes([10, 88, 255, 254]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub addr: Ipv4Addr,
    pub owner: String,
}

/// The host end of the veth of the container that holds `addr`.
pub fn veth_name(addr: Ipv4Addr) -> String {
    format!("lb{:08x}", u32::from(addr))
}

pub fn parse(text: &str) -> Result<Vec<Lease>, String> {
    let mut leases: Vec<Lease> = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (addr, owner) = line
            .split_once(' ')
            .ok_or_else(|| format!("bad lease line {line:?}"))?;
        let addr: Ipv4Addr = addr
            .parse()
            .map_err(|_| format!("bad lease address {addr:?}"))?;
        if !(FIRST..=LAST).contains(&u32::from(addr)) {
            return Err(format!("lease {addr} is outside the subnet"));
        }
        if leases.iter().any(|l| l.addr == addr) {
            return Err(format!("{addr} is leased twice"));
        }
        leases.push(Lease {
            addr,
            owner: owner.to_string(),
        });
    }
    Ok(leases)
}

pub fn format(leases: &[Lease]) -> String {
    leases
        .iter()
        .map(|l| format!("{} {}\n", l.addr, l.owner))
        .collect()
}

/// The lowest free address, after dropping leases whose veth is gone.
/// `alive(veth)` says whether a host interface exists.
pub fn allocate(
    leases: &mut Vec<Lease>,
    owner: &str,
    alive: impl Fn(&str) -> bool,
) -> Result<Ipv4Addr, String> {
    leases.retain(|l| alive(&veth_name(l.addr)));
    if leases.iter().any(|l| l.owner == owner) {
        return Err(format!("{owner} already has an address"));
    }
    let taken: std::collections::BTreeSet<u32> = leases.iter().map(|l| u32::from(l.addr)).collect();
    let free = (FIRST..=LAST)
        .find(|a| !taken.contains(a))
        .ok_or("no free address left in 10.88.0.0/16")?;
    let addr = Ipv4Addr::from(free);
    leases.push(Lease {
        addr,
        owner: owner.to_string(),
    });
    Ok(addr)
}

pub fn release(leases: &mut Vec<Lease>, addr: Ipv4Addr) {
    leases.retain(|l| l.addr != addr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hands_out_the_lowest_free_address_and_reclaims_dead_ones() {
        let mut leases = Vec::new();
        let a = allocate(&mut leases, "a", |_| true).unwrap();
        let b = allocate(&mut leases, "b", |_| true).unwrap();
        assert_eq!(
            (a, b),
            (Ipv4Addr::new(10, 88, 0, 2), Ipv4Addr::new(10, 88, 0, 3))
        );
        assert!(
            allocate(&mut leases, "a", |_| true).is_err(),
            "one lease per owner"
        );
        release(&mut leases, a);
        assert_eq!(allocate(&mut leases, "c", |_| true).unwrap(), a);
        // b's veth is gone: its lease is reclaimed by the next allocation.
        let dead = veth_name(b);
        let d = allocate(&mut leases, "d", |v| v != dead).unwrap();
        assert_eq!(d, b);
        assert_eq!(leases.len(), 2);
    }

    #[test]
    fn veth_names_fit_and_are_unique() {
        assert_eq!(veth_name(Ipv4Addr::new(10, 88, 0, 2)), "lb0a580002");
        assert_eq!(veth_name(Ipv4Addr::new(10, 88, 255, 254)).len(), 10);
    }

    #[test]
    fn lease_files_round_trip_and_are_strict() {
        let leases = vec![
            Lease {
                addr: Ipv4Addr::new(10, 88, 0, 2),
                owner: "web".into(),
            },
            Lease {
                addr: Ipv4Addr::new(10, 88, 1, 9),
                owner: "db".into(),
            },
        ];
        assert_eq!(parse(&format(&leases)).unwrap(), leases);
        for bad in [
            "10.88.0.2",
            "nonsense web",
            "10.88.0.1 gateway",
            "192.168.0.2 x",
            "10.88.0.2 a\n10.88.0.2 b",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_subnet_can_fill_up() {
        let mut leases: Vec<Lease> = (FIRST..=LAST)
            .map(|a| Lease {
                addr: Ipv4Addr::from(a),
                owner: a.to_string(),
            })
            .collect();
        assert!(allocate(&mut leases, "late", |_| true).is_err());
    }
}
