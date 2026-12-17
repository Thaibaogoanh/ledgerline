//! Hand-written bindings for the Linux syscalls loopbox needs.
//!
//! std already links the C library, so each function here is just declared
//! with its C signature and wrapped so that `-1` becomes an `io::Error`
//! carrying `errno`. Only x86_64 and aarch64 are supported; the constants
//! that differ between them are selected with `cfg`.

use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("loopbox supports x86_64 and aarch64 only");

pub type Pid = c_int;

// Namespaces (linux/sched.h).
pub const CLONE_NEWNS: c_int = 0x0002_0000;
pub const CLONE_NEWCGROUP: c_int = 0x0200_0000;
pub const CLONE_NEWUTS: c_int = 0x0400_0000;
pub const CLONE_NEWIPC: c_int = 0x0800_0000;
pub const CLONE_NEWPID: c_int = 0x2000_0000;
pub const CLONE_NEWNET: c_int = 0x4000_0000;

// mount(2) flags (linux/mount.h).
pub const MS_NOSUID: c_ulong = 2;
pub const MS_NODEV: c_ulong = 4;
pub const MS_NOEXEC: c_ulong = 8;
pub const MS_BIND: c_ulong = 4096;
pub const MS_REC: c_ulong = 16384;
pub const MS_PRIVATE: c_ulong = 1 << 18;
pub const MS_SLAVE: c_ulong = 1 << 19;
pub const MS_STRICTATIME: c_ulong = 1 << 24;
pub const MNT_DETACH: c_int = 2;

// Signals. These numbers are the same on x86_64 and aarch64.
pub const SIGHUP: c_int = 1;
pub const SIGINT: c_int = 2;
pub const SIGQUIT: c_int = 3;
pub const SIGKILL: c_int = 9;
pub const SIGUSR1: c_int = 10;
pub const SIGUSR2: c_int = 12;
pub const SIGTERM: c_int = 15;
pub const SIGCHLD: c_int = 17;
pub const SIGSTOP: c_int = 19;
pub const SIGWINCH: c_int = 28;
/// `si_code` of a signal the kernel itself sent, e.g. Ctrl-C at a terminal.
pub const SI_KERNEL: c_int = 0x80;

const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
const SIG_DFL: usize = 0;
const WNOHANG: c_int = 1;
const PR_SET_PDEATHSIG: c_int = 1;
const O_RDONLY: c_int = 0;
pub const O_WRONLY: c_int = 1;
const O_RDWR: c_int = 2;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2_000_000;
const O_PATH: c_int = 0o10_000_000;
const POLLIN: i16 = 1;
const POLLHUP: i16 = 0x10;
// flock(2)
pub const LOCK_SH: c_int = 1;
pub const LOCK_EX: c_int = 2;
pub const LOCK_NB: c_int = 4;
// Same number on x86_64 and aarch64: syscalls added after 4.20 share one
// table across architectures.
const SYS_PIDFD_SEND_SIGNAL: c_long = 424;
const SYS_PIDFD_OPEN: c_long = 434;
const AF_INET: c_int = 2;
const SOCK_DGRAM: c_int = 2;
const SOCK_CLOEXEC: c_int = 0o2_000_000;
const SIOCGIFFLAGS: c_ulong = 0x8913;
const SIOCSIFFLAGS: c_ulong = 0x8914;
const IFF_UP: i16 = 1;
pub const X_OK: c_int = 1;

// More mount(2) flags, for remounting read-only.
pub const MS_RDONLY: c_ulong = 1;
pub const MS_REMOUNT: c_ulong = 32;

// prctl(2) options (linux/prctl.h).
const PR_SET_KEEPCAPS: c_int = 8;
const PR_SET_SECCOMP: c_int = 22;
const PR_CAPBSET_DROP: c_int = 24;
const PR_SET_NO_NEW_PRIVS: c_int = 38;
const PR_CAP_AMBIENT: c_int = 47;
const PR_CAP_AMBIENT_RAISE: c_ulong = 2;
const PR_CAP_AMBIENT_CLEAR_ALL: c_ulong = 4;
const SECCOMP_MODE_FILTER: c_ulong = 2;
/// linux/capability.h: 64-bit capability sets, two 32-bit words.
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

#[cfg(target_arch = "x86_64")]
const SYS_PIVOT_ROOT: c_long = 155;
#[cfg(target_arch = "aarch64")]
const SYS_PIVOT_ROOT: c_long = 41;
#[cfg(target_arch = "x86_64")]
const SYS_CAPSET: c_long = 126;
#[cfg(target_arch = "aarch64")]
const SYS_CAPSET: c_long = 91;

/// glibc's and musl's `sigset_t`: 1024 bits.
#[repr(C)]
pub struct SigSet {
    _bits: [u64; 16],
}

/// The head of `siginfo_t` (128 bytes in total); only these fields are read.
#[repr(C, align(8))]
pub struct SigInfo {
    pub signo: c_int,
    pub errno: c_int,
    pub code: c_int,
    _rest: [u8; 116],
}

extern "C" {
    fn unshare(flags: c_int) -> c_int;
    fn setns(fd: c_int, nstype: c_int) -> c_int;
    fn fork() -> Pid;
    fn waitpid(pid: Pid, status: *mut c_int, options: c_int) -> Pid;
    fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char)
        -> c_int;
    fn _exit(code: c_int) -> !;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn umount2(target: *const c_char, flags: c_int) -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
    fn chdir(path: *const c_char) -> c_int;
    fn fchdir(fd: c_int) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    fn sethostname(name: *const c_char, len: usize) -> c_int;
    fn geteuid() -> u32;
    fn kill(pid: Pid, sig: c_int) -> c_int;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, sig: c_int) -> c_int;
    fn sigprocmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    fn sigwaitinfo(set: *const SigSet, info: *mut SigInfo) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn prctl(option: c_int, ...) -> c_int;
    fn access(path: *const c_char, mode: c_int) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn setresuid(ruid: u32, euid: u32, suid: u32) -> c_int;
    fn setresgid(rgid: u32, egid: u32, sgid: u32) -> c_int;
    fn setgroups(size: usize, list: *const u32) -> c_int;
    fn statvfs(path: *const c_char, buf: *mut [u64; 16]) -> c_int;
    fn flock(fd: c_int, operation: c_int) -> c_int;
    fn mkfifo(path: *const c_char, mode: u32) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout_ms: c_int) -> c_int;
    fn setsid() -> Pid;
    fn dup3(old: c_int, new: c_int, flags: c_int) -> c_int;
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

fn check(ret: c_int) -> io::Result<c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// A path as a C string. Paths never contain NUL on Linux, but a user
/// argument could, so this reports it instead of panicking.
pub fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

pub fn is_root() -> bool {
    // SAFETY: geteuid cannot fail and touches no memory.
    unsafe { geteuid() == 0 }
}

pub fn unshare_namespaces(flags: c_int) -> io::Result<()> {
    // SAFETY: plain syscall with an integer argument.
    check(unsafe { unshare(flags) }).map(drop)
}

pub enum Fork {
    Parent(Pid),
    Child,
}

/// fork(2). Callers must be single-threaded: loopbox never starts a thread,
/// so the child may keep using the allocator and the rest of std.
pub fn fork_process() -> io::Result<Fork> {
    // SAFETY: loopbox is single-threaded when it forks (see above).
    match check(unsafe { fork() })? {
        0 => Ok(Fork::Child),
        pid => Ok(Fork::Parent(pid)),
    }
}

/// Exits immediately, without running destructors or flushing std buffers
/// that the child shares with its parent.
pub fn exit_now(code: i32) -> ! {
    // SAFETY: _exit never returns.
    unsafe { _exit(code) }
}

/// Non-blocking waitpid. `Ok(None)` means nothing (more) to reap.
pub fn try_wait(pid: Pid) -> io::Result<Option<(Pid, c_int)>> {
    let mut status: c_int = 0;
    // SAFETY: status is a valid out-pointer.
    let ret = unsafe { waitpid(pid, &mut status, WNOHANG) };
    match ret {
        0 => Ok(None),
        -1 => {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(10) {
                // ECHILD: no children left at all.
                Ok(None)
            } else {
                Err(err)
            }
        }
        reaped => Ok(Some((reaped, status))),
    }
}

/// Shell convention for a wait status: the exit code, or 128 + signal.
pub fn exit_code(status: c_int) -> i32 {
    let signal = status & 0x7f;
    if signal == 0 {
        (status >> 8) & 0xff
    } else {
        128 + signal
    }
}

pub fn mount_fs(
    source: Option<&str>,
    target: &Path,
    fstype: Option<&str>,
    flags: c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let source = source.map(|s| CString::new(s).unwrap());
    let fstype = fstype.map(|s| CString::new(s).unwrap());
    let data = data.map(|s| CString::new(s).unwrap());
    let target = cpath(target)?;
    let ptr = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
    // SAFETY: every pointer is null or a live NUL-terminated string.
    check(unsafe {
        mount(
            ptr(&source),
            target.as_ptr(),
            ptr(&fstype),
            flags,
            ptr(&data).cast(),
        )
    })
    .map(drop)
}

pub fn bind_mount(source: &Path, target: &Path, flags: c_ulong) -> io::Result<()> {
    let source = cpath(source)?;
    let target = cpath(target)?;
    // SAFETY: both pointers are live NUL-terminated strings.
    check(unsafe {
        mount(
            source.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            MS_BIND | flags,
            std::ptr::null(),
        )
    })
    .map(drop)
}

pub fn unmount(target: &Path, flags: c_int) -> io::Result<()> {
    let target = cpath(target)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { umount2(target.as_ptr(), flags) }).map(drop)
}

/// pivot_root(2); glibc has no wrapper for it.
pub fn pivot_root(new_root: &Path, put_old: &Path) -> io::Result<()> {
    let new_root = cpath(new_root)?;
    let put_old = cpath(put_old)?;
    // SAFETY: both pointers are live NUL-terminated strings.
    let ret = unsafe { syscall(SYS_PIVOT_ROOT, new_root.as_ptr(), put_old.as_ptr()) };
    check(ret as c_int).map(drop)
}

pub fn change_dir(path: &Path) -> io::Result<()> {
    let path = cpath(path)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { chdir(path.as_ptr()) }).map(drop)
}

/// A file descriptor closed on drop.
pub struct Fd(c_int);

impl Fd {
    pub fn raw(&self) -> c_int {
        self.0
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own the descriptor.
        unsafe { close(self.0) };
    }
}

/// Opens a directory read-only (enough for fchdir), close-on-exec.
pub fn open_dir(path: &Path) -> io::Result<Fd> {
    let path = cpath(path)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { open(path.as_ptr(), O_RDONLY | O_CLOEXEC) }).map(Fd)
}

pub fn change_dir_fd(fd: &Fd) -> io::Result<()> {
    // SAFETY: fd is open.
    check(unsafe { fchdir(fd.0) }).map(drop)
}

/// A close-on-exec pipe: (read end, write end).
pub fn pipe() -> io::Result<(Fd, Fd)> {
    let mut fds = [0 as c_int; 2];
    // SAFETY: fds has room for two descriptors.
    check(unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) })?;
    Ok((Fd(fds[0]), Fd(fds[1])))
}

/// Writes all of `data`; best effort, used only to report errors.
pub fn write_all(fd: &Fd, mut data: &[u8]) {
    while !data.is_empty() {
        // SAFETY: data is a live buffer of the given length.
        let n = unsafe { write(fd.0, data.as_ptr().cast(), data.len()) };
        if n <= 0 {
            return;
        }
        data = &data[n as usize..];
    }
}

/// Reads until end of file.
pub fn read_to_end(fd: &Fd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        // SAFETY: buf is a live buffer of the given length.
        let n = unsafe { read(fd.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
        } else if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return out;
        }
    }
}

pub fn set_hostname(name: &str) -> io::Result<()> {
    // SAFETY: name is a live buffer of the given length.
    check(unsafe { sethostname(name.as_ptr().cast(), name.len()) }).map(drop)
}

pub fn send_signal(pid: Pid, sig: c_int) -> io::Result<()> {
    // SAFETY: plain syscall with integer arguments.
    check(unsafe { kill(pid, sig) }).map(drop)
}

/// Asks the kernel to send `sig` to this process when its parent dies.
pub fn die_with_parent(sig: c_int) -> io::Result<()> {
    // SAFETY: PR_SET_PDEATHSIG takes one integer argument.
    check(unsafe { prctl(PR_SET_PDEATHSIG, sig as c_ulong) }).map(drop)
}

pub fn signal_set(signals: &[c_int]) -> SigSet {
    let mut set = SigSet { _bits: [0; 16] };
    // SAFETY: set is a valid sigset_t.
    unsafe {
        sigemptyset(&mut set);
        for &sig in signals {
            sigaddset(&mut set, sig);
        }
    }
    set
}

/// Adds `set` to the blocked signals of the calling thread.
pub fn block_signals(set: &SigSet) -> io::Result<()> {
    // SAFETY: set is a valid sigset_t; the old mask is not wanted.
    check(unsafe { sigprocmask(SIG_BLOCK, set, std::ptr::null_mut()) }).map(drop)
}

/// Unblocks every signal and resets every handler to the default, as a
/// freshly started program expects. Rust's runtime ignores SIGPIPE, and an
/// ignored signal stays ignored across execve, so this matters.
pub fn reset_signals() -> io::Result<()> {
    let empty = signal_set(&[]);
    // SAFETY: empty is a valid sigset_t.
    check(unsafe { sigprocmask(SIG_SETMASK, &empty, std::ptr::null_mut()) })?;
    for sig in 1..=31 {
        if sig != SIGKILL && sig != SIGSTOP {
            // SAFETY: SIG_DFL is always a valid disposition.
            unsafe { signal(sig, SIG_DFL) };
        }
    }
    Ok(())
}

/// Waits for one of the (blocked) signals in `set`: (signal, si_code).
pub fn wait_signal(set: &SigSet) -> io::Result<(c_int, c_int)> {
    loop {
        let mut info = SigInfo {
            signo: 0,
            errno: 0,
            code: 0,
            _rest: [0; 116],
        };
        // SAFETY: set and info are valid.
        let sig = unsafe { sigwaitinfo(set, &mut info) };
        if sig != -1 {
            return Ok((sig, info.code));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub fn is_executable(path: &CStr) -> bool {
    // SAFETY: live NUL-terminated string.
    unsafe { access(path.as_ptr(), X_OK) == 0 }
}

/// execve(2). Returns only on failure.
pub fn exec(path: &CStr, argv: &[CString], envp: &[CString]) -> io::Error {
    let mut args: Vec<*const c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    args.push(std::ptr::null());
    let mut env: Vec<*const c_char> = envp.iter().map(|e| e.as_ptr()).collect();
    env.push(std::ptr::null());
    // SAFETY: both arrays are NULL-terminated and point at live strings.
    unsafe { execve(path.as_ptr(), args.as_ptr(), env.as_ptr()) };
    io::Error::last_os_error()
}

/// Brings an interface up with SIOCSIFFLAGS, the same ioctl `ifconfig` uses.
/// A new network namespace starts with `lo` down, so even 127.0.0.1 fails
/// until this runs.
pub fn interface_up(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 15 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bad interface name",
        ));
    }
    // struct ifreq: char name[16], then a union whose first member we use is
    // `short ifr_flags`; 40 bytes in total on 64-bit Linux.
    let mut ifreq = [0u8; 40];
    ifreq[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: plain syscall with integer arguments.
    let sock = Fd(check(unsafe {
        socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0)
    })?);
    // SAFETY: ifreq is a live 40-byte struct ifreq.
    check(unsafe { ioctl(sock.0, SIOCGIFFLAGS, ifreq.as_mut_ptr()) })?;
    let flags = i16::from_ne_bytes([ifreq[16], ifreq[17]]) | IFF_UP;
    ifreq[16..18].copy_from_slice(&flags.to_ne_bytes());
    // SAFETY: as above.
    check(unsafe { ioctl(sock.0, SIOCSIFFLAGS, ifreq.as_mut_ptr()) })?;
    Ok(())
}

/// PR_SET_NO_NEW_PRIVS: from now on, execve can never grant privileges
/// (setuid bits and file capabilities are ignored). Inherited, irreversible.
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: integer arguments only.
    check(unsafe {
        prctl(
            PR_SET_NO_NEW_PRIVS,
            1 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
    .map(drop)
}

/// Removes `cap` from the bounding set: no execve can ever give it back.
pub fn drop_bounding(cap: u32) -> io::Result<()> {
    // SAFETY: integer arguments only.
    check(unsafe { prctl(PR_CAPBSET_DROP, cap as c_ulong) }).map(drop)
}

/// Keep the permitted capabilities across a change to a non-zero uid.
pub fn set_keep_caps(on: bool) -> io::Result<()> {
    // SAFETY: integer arguments only.
    check(unsafe { prctl(PR_SET_KEEPCAPS, on as c_ulong) }).map(drop)
}

/// capset(2) for the calling thread; each set is a 64-bit mask.
pub fn set_caps(effective: u64, permitted: u64, inheritable: u64) -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: c_int,
    }
    #[repr(C)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [
        Data {
            effective: effective as u32,
            permitted: permitted as u32,
            inheritable: inheritable as u32,
        },
        Data {
            effective: (effective >> 32) as u32,
            permitted: (permitted >> 32) as u32,
            inheritable: (inheritable >> 32) as u32,
        },
    ];
    // SAFETY: header and data are valid for the duration of the call.
    let ret = unsafe { syscall(SYS_CAPSET, &header as *const Header, data.as_ptr()) };
    check(ret as c_int).map(drop)
}

/// Ambient capabilities survive execve for a non-root user (they must also
/// be permitted and inheritable). Clears the ambient set, then raises `caps`.
pub fn set_ambient(caps: &[u32]) -> io::Result<()> {
    // SAFETY: integer arguments only.
    check(unsafe {
        prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_CLEAR_ALL,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })?;
    for &cap in caps {
        // SAFETY: integer arguments only.
        check(unsafe {
            prctl(
                PR_CAP_AMBIENT,
                PR_CAP_AMBIENT_RAISE,
                cap as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            )
        })?;
    }
    Ok(())
}

/// Becomes uid:gid with no supplementary groups. Groups first: once the
/// uid is not 0, CAP_SETGID is gone and the groups could no longer change.
pub fn become_user(uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: an empty list with size 0.
    check(unsafe { setgroups(0, std::ptr::null()) })?;
    // SAFETY: integer arguments only.
    check(unsafe { setresgid(gid, gid, gid) })?;
    // SAFETY: integer arguments only.
    check(unsafe { setresuid(uid, uid, uid) }).map(drop)
}

/// One classic BPF instruction (struct sock_filter).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BpfInsn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

/// Installs a seccomp filter. Requires no_new_privs first (or
/// CAP_SYS_ADMIN): otherwise a filter could fool a setuid program.
pub fn install_seccomp(program: &[BpfInsn]) -> io::Result<()> {
    #[repr(C)]
    struct Fprog {
        len: u16,
        filter: *const BpfInsn,
    }
    let len = u16::try_from(program.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "BPF program too long"))?;
    let prog = Fprog {
        len,
        filter: program.as_ptr(),
    };
    // SAFETY: prog points at `len` valid instructions for the call.
    check(unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &prog as *const Fprog,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
    .map(drop)
}

/// A raw syscall with up to five integer arguments, for `loopbox probe`.
/// Returns the result or the errno.
pub fn raw_syscall(number: c_long, args: [c_ulong; 5]) -> Result<c_long, i32> {
    // SAFETY: probes only pass integers or null pointers, which the kernel
    // validates; a bad pointer yields EFAULT, never memory unsafety here.
    let ret = unsafe { syscall(number, args[0], args[1], args[2], args[3], args[4]) };
    if ret == -1 {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        Ok(ret)
    }
}

/// The nosuid/nodev/noexec flags of the mount holding `path` (statvfs's
/// ST_* values equal the MS_* ones for these three). A bind remount must
/// repeat them, or it would try to clear them.
pub fn mount_flags(path: &Path) -> io::Result<c_ulong> {
    let path = cpath(path)?;
    // struct statvfs is 11 unsigned longs then int[6] on 64-bit glibc and
    // musl (88 + 24 bytes); 128 bytes leaves room. f_flag is the 10th.
    let mut buf = [0u64; 16];
    // SAFETY: buf is larger than struct statvfs.
    check(unsafe { statvfs(path.as_ptr(), &mut buf) })?;
    Ok((buf[9] as c_ulong) & (MS_NOSUID | MS_NODEV | MS_NOEXEC))
}

/// Blocking waitpid for one child; returns its raw status.
pub fn wait_for(pid: Pid) -> io::Result<c_int> {
    let mut status: c_int = 0;
    loop {
        // SAFETY: status is a valid out-pointer.
        if unsafe { waitpid(pid, &mut status, 0) } != -1 {
            return Ok(status);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// flock(2) on any descriptor (std's `File::lock` needs Rust 1.89).
/// Retries on EINTR; with LOCK_NB a held lock is `ErrorKind::WouldBlock`.
pub fn lock(fd: c_int, operation: c_int) -> io::Result<()> {
    loop {
        // SAFETY: plain syscall with integer arguments.
        if unsafe { flock(fd, operation) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub fn make_fifo(path: &Path, mode: u32) -> io::Result<()> {
    let path = cpath(path)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { mkfifo(path.as_ptr(), mode) }).map(drop)
}

/// An O_PATH descriptor: names a file without opening it for I/O, so
/// opening a FIFO this way does not block. It survives pivot_root, and the
/// file can be opened for real later through /proc/self/fd/N.
pub fn open_path(path: &Path) -> io::Result<Fd> {
    let path = cpath(path)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { open(path.as_ptr(), O_PATH | O_CLOEXEC) }).map(Fd)
}

/// Reopens an O_PATH descriptor through procfs with real access `flags`.
pub fn reopen(fd: &Fd, flags: c_int) -> io::Result<Fd> {
    let path = CString::new(format!("/proc/self/fd/{}", fd.0)).expect("no NUL");
    // SAFETY: live NUL-terminated string.
    check(unsafe { open(path.as_ptr(), flags | O_CLOEXEC) }).map(Fd)
}

/// Opens a FIFO for reading without waiting for a writer.
pub fn open_fifo_reader(path: &Path) -> io::Result<Fd> {
    let path = cpath(path)?;
    // SAFETY: live NUL-terminated string.
    check(unsafe { open(path.as_ptr(), O_RDONLY | O_NONBLOCK | O_CLOEXEC) }).map(Fd)
}

/// /dev/null for reading and writing.
pub fn open_null() -> io::Result<Fd> {
    // SAFETY: literal NUL-terminated string.
    check(unsafe { open(c"/dev/null".as_ptr(), O_RDWR | O_CLOEXEC) }).map(Fd)
}

/// Waits up to `timeout_ms` until `fd` is readable or hung up.
/// Returns false on timeout.
pub fn wait_readable(fd: &Fd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = PollFd {
        fd: fd.0,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: pfd is one valid pollfd.
    let n = check(unsafe { poll(&mut pfd, 1, timeout_ms) })?;
    Ok(n > 0 && pfd.revents & (POLLIN | POLLHUP) != 0)
}

/// One read(2): `Ok(0)` is end of file.
pub fn read_some(fd: &Fd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: buf is a live buffer of the given length.
        let n = unsafe { read(fd.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Starts a new session: no controlling terminal, so a hangup or Ctrl-C
/// at the terminal that ran `loopbox create` never reaches the container.
pub fn new_session() -> io::Result<()> {
    // SAFETY: plain syscall.
    check(unsafe { setsid() }).map(drop)
}

/// Makes descriptor `new` a copy of `old`. With `cloexec` false the copy
/// survives execve, which is how stdio is handed to COMMAND.
pub fn duplicate_onto(old: &Fd, new: c_int, cloexec: bool) -> io::Result<()> {
    duplicate_raw(old.0, new, cloexec)
}

pub fn duplicate_raw(old: c_int, new: c_int, cloexec: bool) -> io::Result<()> {
    let flags = if cloexec { O_CLOEXEC } else { 0 };
    // SAFETY: plain syscall with integer arguments.
    check(unsafe { dup3(old, new, flags) }).map(drop)
}

/// pidfd_open(2): a descriptor for one process, not for a pid number.
/// If the process exits and the number is reused, signals through the
/// descriptor fail with ESRCH instead of hitting the newcomer.
pub fn pidfd_open(pid: Pid) -> io::Result<Fd> {
    raw_syscall(SYS_PIDFD_OPEN, [pid as c_ulong, 0, 0, 0, 0])
        .map(|fd| Fd(fd as c_int))
        .map_err(io::Error::from_raw_os_error)
}

/// setns(2) with a pidfd (Linux 5.8): joins the given namespaces of that
/// process all at once. Through a pidfd, never a pid: the process cannot
/// be swapped for another one between looking it up and joining.
pub fn join_namespaces(pidfd: &Fd, flags: c_int) -> io::Result<()> {
    // SAFETY: plain syscall with integer arguments.
    check(unsafe { setns(pidfd.0, flags) }).map(drop)
}

pub fn pidfd_signal(fd: &Fd, sig: c_int) -> io::Result<()> {
    raw_syscall(
        SYS_PIDFD_SEND_SIGNAL,
        [fd.0 as c_ulong, sig as c_ulong, 0, 0, 0],
    )
    .map(drop)
    .map_err(io::Error::from_raw_os_error)
}
