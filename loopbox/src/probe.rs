//! `loopbox probe`: report this process's privileges and try a few system
//! calls that a contained process must not be able to make. Run inside a
//! container, it shows what the container really got (the same idea as
//! the `amicontained` tool). The tests use it as their eyes.
//!
//! Every probe is harmless even when it succeeds: namespaces are created
//! in a throwaway child, and mount uses a filesystem type that does not
//! exist, so the best it can reach is the kernel's "no such filesystem".

use crate::sys::{self, Fork};
use std::ffi::c_ulong;
use std::fs;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const MOUNT: i64 = 165;
    pub const UNSHARE: i64 = 272;
    pub const CLONE3: i64 = 435;
    pub const GETPID: i64 = 39;
    pub const X32_BIT: i64 = 0x4000_0000;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const MOUNT: i64 = 40;
    pub const UNSHARE: i64 = 97;
    pub const CLONE3: i64 = 435;
    pub const GETPID: i64 = 172;
    pub const X32_BIT: i64 = 0; // no x32 ABI on aarch64
}

const CLONE_NEWUSER: c_ulong = 0x1000_0000;
const CLONE_NEWNET: c_ulong = 0x4000_0000;

pub fn run() -> i32 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| -> String {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|| "?".into())
    };
    for (key, name) in [
        ("uid", "Uid"),
        ("gid", "Gid"),
        ("groups", "Groups"),
        ("cap_eff", "CapEff"),
        ("cap_prm", "CapPrm"),
        ("cap_inh", "CapInh"),
        ("cap_bnd", "CapBnd"),
        ("cap_amb", "CapAmb"),
        ("no_new_privs", "NoNewPrivs"),
        ("seccomp", "Seccomp"),
    ] {
        println!("{key} {}", field(name));
    }

    // clone3(NULL, 0) is invalid (EINVAL) unless a filter answers first.
    println!("clone3 {}", outcome(sys::raw_syscall(nr::CLONE3, [0; 5])));
    if nr::X32_BIT != 0 {
        // getpid through the x32 ABI: ENOSYS on kernels without x32.
        let x32 = sys::raw_syscall(nr::X32_BIT | nr::GETPID, [0; 5]);
        println!("x32_getpid {}", outcome(x32));
    }
    println!("unshare_user {}", in_child(|| unshare(CLONE_NEWUSER)));
    println!("unshare_net {}", in_child(|| unshare(CLONE_NEWNET)));
    println!("mount {}", in_child(mount_nothing));
    0
}

fn unshare(flag: c_ulong) -> Result<i64, i32> {
    sys::raw_syscall(nr::UNSHARE, [flag, 0, 0, 0, 0])
}

/// mount("none", "/", "loopbox-no-such-fs"): EPERM without CAP_SYS_ADMIN
/// or under seccomp; ENODEV if it reached the filesystem lookup.
fn mount_nothing() -> Result<i64, i32> {
    let (source, target, fstype) = (c"none", c"/", c"loopbox-no-such-fs");
    sys::raw_syscall(
        nr::MOUNT,
        [
            source.as_ptr() as c_ulong,
            target.as_ptr() as c_ulong,
            fstype.as_ptr() as c_ulong,
            0,
            0,
        ],
    )
}

/// Runs `probe` in a child and reports its result, so that a probe that
/// succeeds (a new namespace) changes nothing for this process.
fn in_child(probe: fn() -> Result<i64, i32>) -> String {
    match sys::fork_process() {
        Ok(Fork::Child) => sys::exit_now(match probe() {
            Ok(_) => 0,
            Err(errno) => errno.clamp(1, 255),
        }),
        Ok(Fork::Parent(pid)) => loop {
            match sys::try_wait(pid) {
                Ok(Some((_, status))) => {
                    return match sys::exit_code(status) {
                        0 => "ok".into(),
                        code if code < 128 => errno_name(code),
                        code => format!("killed by signal {}", code - 128),
                    }
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(1)),
                Err(err) => return format!("wait failed: {err}"),
            }
        },
        Err(err) => format!("fork failed: {err}"),
    }
}

fn outcome(result: Result<i64, i32>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(errno) => errno_name(errno),
    }
}

fn errno_name(errno: i32) -> String {
    match errno {
        1 => "EPERM".into(),
        13 => "EACCES".into(),
        19 => "ENODEV".into(),
        22 => "EINVAL".into(),
        28 => "ENOSPC".into(),
        38 => "ENOSYS".into(),
        n => format!("errno {n}"),
    }
}
