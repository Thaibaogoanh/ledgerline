//! A seccomp filter written by hand as a classic BPF program.
//!
//! The kernel runs the program on every system call the container makes,
//! with a `struct seccomp_data` as input:
//!
//! ```text
//! offset 0   int   nr                  system call number
//! offset 4   u32   arch                AUDIT_ARCH_* of the calling ABI
//! offset 8   u64   instruction_pointer
//! offset 16  u64   args[6]             (little-endian: low 32 bits first)
//! ```
//!
//! The program's return value decides: allow, fail with an errno, or kill.
//!
//! This is a deny-list, like Docker's default profile in spirit (Docker's is
//! an allow-list of ~350 calls): it blocks the calls that let a process in a
//! container reach the host kernel's global state. Most of them already need
//! a capability the container does not have; seccomp is the second wall, for
//! when a capability is granted on purpose or a kernel bug skips the check.

use crate::sys::BpfInsn;

// Classic BPF opcodes (linux/bpf_common.h, linux/filter.h).
const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K

// Return values (linux/seccomp.h).
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const RET_ERRNO: u32 = 0x0005_0000;
pub const RET_ALLOW: u32 = 0x7fff_0000;
pub const EPERM: u32 = 1;
pub const ENOSYS: u32 = 38;

const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_ARG0_LOW: u32 = 16;

pub const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
/// x86_64 numbers ORed with this bit belong to the x32 ABI, a second way
/// into the same kernel entry points; without a check, every rule below
/// could be dodged by calling e.g. mount as 165 | 0x4000_0000.
pub const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Namespace flags of clone(2): a container must not make new namespaces
/// (a new user namespace in particular hands out a full set of capabilities
/// inside it, and with them a large, often buggy, kernel attack surface).
pub const CLONE_NEW_MASK: u32 = 0x0002_0000 // NEWNS
    | 0x0200_0000 // NEWCGROUP
    | 0x0400_0000 // NEWUTS
    | 0x0800_0000 // NEWIPC
    | 0x1000_0000 // NEWUSER
    | 0x2000_0000 // NEWPID
    | 0x4000_0000; // NEWNET

/// System calls refused with EPERM, x86_64 numbers.
pub const DENIED_X86_64: [(&str, u32); 31] = [
    ("mount", 165),
    ("umount2", 166),
    ("pivot_root", 155),
    ("swapon", 167),
    ("swapoff", 168),
    ("reboot", 169),
    ("acct", 163),
    ("settimeofday", 164),
    ("clock_settime", 227),
    ("adjtimex", 159),
    ("clock_adjtime", 305),
    ("iopl", 172),
    ("ioperm", 173),
    ("init_module", 175),
    ("finit_module", 313),
    ("delete_module", 176),
    ("kexec_load", 246),
    ("kexec_file_load", 320),
    ("quotactl", 179),
    ("syslog", 103),
    ("lookup_dcookie", 212),
    ("perf_event_open", 298),
    ("bpf", 321),
    ("userfaultfd", 323),
    ("keyctl", 250),
    ("add_key", 248),
    ("request_key", 249),
    ("unshare", 272),
    ("setns", 308),
    // The "Shocker" escape (2014): open_by_handle_at opens any inode of the
    // host filesystem by its handle, ignoring the container's root.
    ("open_by_handle_at", 304),
    ("name_to_handle_at", 303),
];
pub const CLONE_X86_64: u32 = 56;
/// clone3 takes its flags in a struct in memory, which seccomp cannot
/// read. Answering ENOSYS makes glibc fall back to clone, whose flags are
/// a register the filter can check. Docker and Podman do the same.
pub const CLONE3_X86_64: u32 = 435;

fn stmt(code: u16, k: u32) -> BpfInsn {
    BpfInsn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> BpfInsn {
    BpfInsn { code, jt, jf, k }
}

/// The default filter for this machine's architecture.
pub fn default_filter() -> Result<Vec<BpfInsn>, String> {
    if cfg!(target_arch = "x86_64") {
        Ok(filter_x86_64())
    } else {
        Err("the seccomp filter is only written for x86_64 so far; use --seccomp unconfined".into())
    }
}

pub fn filter_x86_64() -> Vec<BpfInsn> {
    let errno = |e: u32| stmt(RET_K, RET_ERRNO | e);
    let mut p = vec![
        // 1. Wrong ABI (i386 int 0x80 on a 64-bit kernel, for example):
        //    its numbers differ, so no rule below would match. Kill.
        stmt(LD_W_ABS, OFFSET_ARCH),
        jump(JEQ_K, AUDIT_ARCH_X86_64, 1, 0),
        stmt(RET_K, RET_KILL_PROCESS),
        // 2. x32 calls share the arch value: refuse any number with the
        //    x32 bit set.
        stmt(LD_W_ABS, OFFSET_NR),
        jump(JGE_K, X32_SYSCALL_BIT, 0, 1),
        errno(EPERM),
    ];
    // 3. The deny-list: "if nr == N then EPERM, else check the next".
    for &(_, nr) in DENIED_X86_64.iter() {
        p.push(jump(JEQ_K, nr, 0, 1));
        p.push(errno(EPERM));
    }
    // 4. clone3 → ENOSYS (see CLONE3_X86_64).
    p.push(jump(JEQ_K, CLONE3_X86_64, 0, 1));
    p.push(errno(ENOSYS));
    // 5. clone with any CLONE_NEW* flag → EPERM. Not clone: skip to allow.
    p.push(jump(JEQ_K, CLONE_X86_64, 0, 3));
    p.push(stmt(LD_W_ABS, OFFSET_ARG0_LOW));
    p.push(jump(JSET_K, CLONE_NEW_MASK, 0, 1));
    p.push(errno(EPERM));
    // 6. Everything else.
    p.push(stmt(RET_K, RET_ALLOW));
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A classic BPF interpreter for the five opcodes the filter uses,
    /// strict about jumps: the kernel's verifier rejects a program that
    /// jumps past its end or does not end in RET, and so does this.
    fn run(program: &[BpfInsn], nr: u32, arch: u32, arg0: u64) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&arch.to_le_bytes());
        data[16..24].copy_from_slice(&arg0.to_le_bytes());
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let insn = program.get(pc).expect("ran off the end of the program");
            let k = insn.k;
            let branch = |taken: bool| pc + 1 + if taken { insn.jt } else { insn.jf } as usize;
            pc = match insn.code {
                LD_W_ABS => {
                    let at = k as usize;
                    acc = u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
                    pc + 1
                }
                JEQ_K => branch(acc == k),
                JGE_K => branch(acc >= k),
                JSET_K => branch(acc & k != 0),
                RET_K => return k,
                other => panic!("opcode {other:#x} not expected"),
            };
            assert!(pc < program.len(), "jump past the end");
        }
    }

    fn x86(nr: u32) -> u32 {
        run(&filter_x86_64(), nr, AUDIT_ARCH_X86_64, 0)
    }

    #[test]
    fn denied_calls_get_eperm_and_ordinary_calls_pass() {
        for &(name, nr) in DENIED_X86_64.iter() {
            assert_eq!(x86(nr), RET_ERRNO | EPERM, "{name} must be denied");
        }
        // read, write, openat, execve, exit_group, mmap, futex, wait4,
        // capset, prctl, setresuid: what an ordinary program needs.
        for nr in [0, 1, 257, 59, 231, 9, 202, 61, 126, 157, 117] {
            assert_eq!(x86(nr), RET_ALLOW, "syscall {nr} must be allowed");
        }
    }

    #[test]
    fn other_abis_cannot_dodge_the_rules() {
        let p = filter_x86_64();
        // i386 (AUDIT_ARCH_I386) and aarch64 are killed outright.
        assert_eq!(run(&p, 21, 0x4000_0003, 0), RET_KILL_PROCESS);
        assert_eq!(run(&p, 40, 0xC000_00B7, 0), RET_KILL_PROCESS);
        // x32: mount and even getpid through the x32 bit are refused.
        assert_eq!(x86(165 | X32_SYSCALL_BIT), RET_ERRNO | EPERM);
        assert_eq!(x86(39 | X32_SYSCALL_BIT), RET_ERRNO | EPERM);
        assert_eq!(x86(39), RET_ALLOW);
    }

    #[test]
    fn clone_is_checked_by_its_flags() {
        let p = filter_x86_64();
        let sigchld = 17;
        // fork() and pthread_create() style clones pass.
        assert_eq!(run(&p, CLONE_X86_64, AUDIT_ARCH_X86_64, sigchld), RET_ALLOW);
        assert_eq!(
            run(&p, CLONE_X86_64, AUDIT_ARCH_X86_64, 0x003d_0f00),
            RET_ALLOW
        );
        // Any namespace flag is refused, alone or mixed in.
        for flag in [
            0x0002_0000,
            0x0200_0000,
            0x0400_0000,
            0x0800_0000,
            0x1000_0000,
            0x2000_0000,
            0x4000_0000,
        ] {
            let got = run(&p, CLONE_X86_64, AUDIT_ARCH_X86_64, flag | sigchld);
            assert_eq!(got, RET_ERRNO | EPERM, "flag {flag:#x}");
        }
        assert_eq!(x86(CLONE3_X86_64), RET_ERRNO | ENOSYS);
    }

    #[test]
    fn fits_the_kernel_limits() {
        let p = filter_x86_64();
        assert!(p.len() <= 4096, "BPF_MAXINSNS");
        assert_eq!(p.last().unwrap().code, RET_K);
        let mut names: Vec<_> = DENIED_X86_64.iter().map(|d| d.1).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), DENIED_X86_64.len(), "duplicate syscall number");
    }
}
