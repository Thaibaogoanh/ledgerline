//! Milestone A3: what a process in the container may do. Most checks run
//! `loopbox probe` inside the container: it reports uid, capabilities,
//! no_new_privs and seccomp mode from /proc/self/status, and tries
//! clone3, an x32 syscall, unshare and mount (each harmless even if it
//! succeeded; see src/probe.rs).
#![cfg(target_os = "linux")]

mod common;

use common::*;
use std::fs;
use std::time::Duration;

const NO_CAPS: &str = "0000000000000000";

#[test]
fn by_default_the_command_has_no_privileges_at_all() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new().with_probe();
    let p = probe(&root, &[], "/bin/loopbox");
    // Still uid 0, but root in name only: every capability set is empty.
    assert_eq!(p["uid"], "0 0 0 0");
    assert_eq!(p["groups"], "", "supplementary groups cleared");
    for set in ["cap_eff", "cap_prm", "cap_inh", "cap_bnd", "cap_amb"] {
        assert_eq!(p[set], NO_CAPS, "{set}");
    }
    assert_eq!(p["no_new_privs"], "1");
    assert_eq!(p["seccomp"], "2", "2 = filter mode");
    // The filter's answers (see seccomp.rs for why each one).
    assert_eq!(p["clone3"], "ENOSYS");
    assert_eq!(p["x32_getpid"], "EPERM");
    assert_eq!(p["unshare_user"], "EPERM");
    assert_eq!(p["unshare_net"], "EPERM");
    assert_eq!(p["mount"], "EPERM");
}

#[test]
fn seccomp_stops_what_a_granted_capability_would_allow() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new().with_probe();
    // CAP_SYS_ADMIN granted on purpose. Without the filter, mount reaches
    // the kernel's filesystem lookup (ENODEV for our fake type) and a new
    // network namespace is created.
    let open = probe(
        &root,
        &["--cap-add", "SYS_ADMIN", "--seccomp", "unconfined"],
        "/bin/loopbox",
    );
    assert_eq!(open["seccomp"], "0");
    assert_eq!(open["mount"], "ENODEV");
    assert_eq!(open["unshare_net"], "ok");
    assert_eq!(
        open["clone3"], "EINVAL",
        "clone3(NULL, 0) reaches the kernel"
    );
    // ENOSYS where the kernel is built without the x32 ABI, "ok" where it
    // has it: the WSL 6.6 kernel does, so there the x32 door is real.
    assert!(
        ["ok", "ENOSYS"].contains(&open["x32_getpid"].as_str()),
        "{}",
        open["x32_getpid"]
    );

    // With the filter, the same capability gets nowhere.
    let filtered = probe(&root, &["--cap-add", "SYS_ADMIN"], "/bin/loopbox");
    assert_eq!(
        filtered["cap_eff"], "0000000000200000",
        "CAP_SYS_ADMIN is bit 21"
    );
    assert_eq!(filtered["mount"], "EPERM");
    assert_eq!(filtered["unshare_net"], "EPERM");
    assert_eq!(filtered["unshare_user"], "EPERM");
    assert_eq!(filtered["clone3"], "ENOSYS");
}

#[test]
fn a_non_root_user_keeps_exactly_the_capabilities_asked_for() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new().with_probe();
    let p = probe(
        &root,
        &["--user", "1000:2000", "--cap-add", "NET_BIND_SERVICE"],
        "/bin/loopbox",
    );
    assert_eq!(p["uid"], "1000 1000 1000 1000");
    assert_eq!(p["gid"], "2000 2000 2000 2000");
    assert_eq!(p["groups"], "");
    // Bit 10, in every set: the ambient set is what carried it through
    // execve for a non-root user.
    for set in ["cap_eff", "cap_prm", "cap_inh", "cap_bnd", "cap_amb"] {
        assert_eq!(p[set], "0000000000000400", "{set}");
    }

    let p = probe(&root, &["--user", "1000"], "/bin/loopbox");
    assert_eq!(
        p["gid"], "1000 1000 1000 1000",
        "GID defaults to UID, not 0"
    );
    assert_eq!(p["cap_eff"], NO_CAPS);
}

#[test]
fn setuid_programs_cannot_raise_privileges() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new().with_probe();

    // Control, on the host: the setuid-root copy does make a plain user
    // root (euid 0) when no_new_privs is off. Without this the check
    // below would prove nothing.
    let suid = root.dir.join("bin/loopbox-suid");
    let host = std::process::Command::new("setpriv")
        .args(["--reuid=65534", "--regid=65534", "--clear-groups", "--"])
        .arg(&suid)
        .arg("probe")
        .output()
        .expect("setpriv");
    let host = String::from_utf8_lossy(&host.stdout).into_owned();
    assert!(
        host.lines().any(|l| l == "uid 65534 0 0 0"),
        "control failed, setuid did not work on the host: {host}"
    );

    // In the container, as user 1000: no_new_privs ignores the bit.
    let p = probe(&root, &["--user", "1000"], "/bin/loopbox-suid");
    assert_eq!(p["uid"], "1000 1000 1000 1000");
    assert_eq!(p["cap_eff"], NO_CAPS);
}

#[test]
fn init_keeps_only_cap_kill() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let out = in_box(&root, &[], &["cat", "/proc/1/status"]);
    assert_ok(&out);
    let text = stdout(&out);
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .unwrap()
            .trim()
            .to_string()
    };
    assert_eq!(field("CapEff"), "0000000000000020", "CAP_KILL is bit 5");
    assert_eq!(field("CapBnd"), "0000000000000020");
    assert_eq!(field("NoNewPrivs"), "1");

    // And CAP_KILL is enough to forward SIGTERM to a workload running as
    // another user.
    let (mut child, _) = spawn_until_ready(&[
        "run",
        "--rootfs",
        root.path(),
        "--user",
        "1000",
        "--",
        "sh",
        "-c",
        "trap 'exit 42' TERM; echo ready; while true; do sleep 1; done",
    ]);
    signal(child.id(), "-TERM");
    let status = wait_with_limit(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(42));
}

#[test]
fn root_without_capabilities_cannot_chown_but_can_when_granted() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let script = "touch /tmp/f && chown 1000 /tmp/f && stat -c %u /tmp/f";
    let out = in_box(&root, &[], &["sh", "-c", script]);
    assert!(
        !out.status.success(),
        "chown needs CAP_CHOWN, even for uid 0"
    );
    let out = in_box(&root, &["--cap-add", "CHOWN"], &["sh", "-c", script]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "1000\n");
}

#[test]
fn read_only_root_with_a_private_tmp() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let script = "if echo x > /written; then echo root-writable; fi; \
                  echo y > /tmp/f && cat /tmp/f";
    let out = in_box(&root, &["--read-only"], &["sh", "-c", script]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "y\n");
    assert!(!root.dir.join("written").exists());
    assert!(!root.dir.join("tmp/f").exists(), "/tmp was a tmpfs");

    // Without --read-only the rootfs directory is written directly (until
    // A4 puts an overlay in between).
    let out = in_box(&root, &[], &["sh", "-c", script]);
    assert_eq!(stdout(&out), "root-writable\ny\n");
    assert!(root.dir.join("written").exists());
}

#[test]
fn host_kernel_knobs_in_proc_are_out_of_reach() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    // `: > file` opens for writing and writes nothing, so even if the
    // protection were missing, nothing would happen to the host.
    // The subshell matters: a failed redirection on the special builtin
    // `:` makes ash abandon the whole script (POSIX says so).
    let script = "for f in /proc/sysrq-trigger /proc/sys/vm/drop_caches; do \
                    if (: > $f) 2>/dev/null; then echo writable $f; fi; done; \
                  stat -c %s /proc/kcore; wc -c < /proc/keys";
    let out = in_box(&root, &["--cap-add", "SYS_ADMIN"], &["sh", "-c", script]);
    assert_ok(&out);
    let text = stdout(&out);
    assert!(!text.contains("writable"), "{text}");
    // /proc/kcore (the host's memory, as an ELF core) and /proc/keys
    // are /dev/null now: zero bytes.
    let numbers: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(numbers, ["0", "0"], "{text}");
    // The masks are mounts, not deletions: the host still has them.
    assert!(fs::metadata("/proc/kcore").unwrap().len() > 0);
}
