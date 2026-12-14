//! Milestone A1: does `loopbox run` really isolate a process?
//!
//! Each test builds a tiny rootfs from a static busybox and runs the real
//! loopbox binary as root. Without root the tests are skipped with a note,
//! unless LOOPBOX_REQUIRE_ROOT_TESTS=1 (set in CI), where skipping would hide
//! a broken setup and therefore fails instead.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const APPLETS: [&str; 15] = [
    "sh", "cat", "ls", "echo", "sleep", "hostname", "kill", "ip", "true", "seq", "grep", "mount",
    "id", "env", "readlink",
];

fn can_run() -> bool {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let euid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap();
    if euid == "0" {
        return true;
    }
    if std::env::var_os("LOOPBOX_REQUIRE_ROOT_TESTS").is_some() {
        panic!("LOOPBOX_REQUIRE_ROOT_TESTS is set but the tests are not running as root");
    }
    eprintln!("skipped: loopbox tests need root (run them with sudo)");
    false
}

/// A throwaway rootfs: /bin/busybox plus applet symlinks. Removed on drop,
/// but only after checking that nothing is still mounted inside it: removing
/// a tree with a live bind mount in it would delete the mount's source too.
struct Rootfs {
    dir: PathBuf,
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

impl Rootfs {
    fn new() -> Rootfs {
        let dir = std::env::temp_dir().join(format!(
            "loopbox-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(dir.join("tmp")).unwrap();
        let busybox = busybox();
        fs::copy(&busybox, bin.join("busybox")).unwrap();
        for applet in APPLETS {
            std::os::unix::fs::symlink("busybox", bin.join(applet)).unwrap();
        }
        Rootfs { dir }
    }

    fn path(&self) -> &str {
        self.dir.to_str().unwrap()
    }
}

impl Drop for Rootfs {
    fn drop(&mut self) {
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let prefix = self.dir.to_str().unwrap();
        if mounts
            .lines()
            .any(|l| l.split(' ').nth(4).is_some_and(|m| m.starts_with(prefix)))
        {
            panic!("{prefix} still has mounts on the host; not deleting it");
        }
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// A statically linked busybox: the rootfs has no libc for a dynamic one.
fn busybox() -> PathBuf {
    let path = ["/usr/bin/busybox", "/bin/busybox"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .expect("install busybox-static");
    assert!(
        !has_interpreter(&fs::read(&path).unwrap()),
        "{} is dynamically linked; install busybox-static",
        path.display()
    );
    path
}

/// True if an ELF64 file has a PT_INTERP header, i.e. is dynamically linked.
fn has_interpreter(elf: &[u8]) -> bool {
    assert_eq!(&elf[..4], b"\x7fELF");
    let u16_at = |o: usize| u16::from_le_bytes([elf[o], elf[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(elf[0x20..0x28].try_into().unwrap()) as usize;
    let (size, count) = (u16_at(0x36), u16_at(0x38));
    (0..count).any(|i| {
        let at = phoff + i * size;
        u32::from_le_bytes(elf[at..at + 4].try_into().unwrap()) == 3
    })
}

fn loopbox() -> Command {
    Command::new(env!("CARGO_BIN_EXE_loopbox"))
}

/// Runs loopbox with `args` and a 20 s limit, so a broken init cannot hang
/// the test suite.
fn run(args: &[&str]) -> Output {
    let child = loopbox()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_output(child, Duration::from_secs(20))
}

fn wait_output(mut child: Child, limit: Duration) -> Output {
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut s = Vec::new();
        stdout.read_to_end(&mut s).unwrap();
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = Vec::new();
        stderr.read_to_end(&mut s).unwrap();
        s
    });
    let status = wait_with_limit(&mut child, limit);
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

fn wait_with_limit(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            panic!("loopbox did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn in_box(rootfs: &Rootfs, extra: &[&str], command: &[&str]) -> Output {
    let mut args = vec!["run", "--rootfs", rootfs.path()];
    args.extend_from_slice(extra);
    args.push("--");
    args.extend_from_slice(command);
    run(&args)
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status,
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn sees_only_its_own_processes() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    // `ls` replaces the workload via exec, so the container holds exactly
    // init (1) and ls (2), while the host has hundreds of processes.
    let out = in_box(&root, &[], &["ls", "/proc"]);
    assert_ok(&out);
    let mut pids: Vec<u32> = stdout(&out)
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    pids.sort();
    assert_eq!(pids, [1, 2]);

    let out = in_box(&root, &[], &["cat", "/proc/1/comm"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "loopbox\n", "PID 1 must be loopbox's init");
}

/// Every namespace is identified by an inode; `/proc/self/ns/<kind>` reads
/// as `kind:[inode]`. Different inode, different namespace.
#[test]
fn every_namespace_is_new() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let kinds = ["mnt", "pid", "uts", "ipc", "net"];
    let host: Vec<String> = kinds
        .iter()
        .map(|k| {
            fs::read_link(format!("/proc/self/ns/{k}"))
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let script: String = kinds
        .iter()
        .map(|k| format!("readlink /proc/self/ns/{k}; "))
        .collect();
    let out = in_box(&root, &[], &["sh", "-c", &script]);
    assert_ok(&out);
    let text = stdout(&out);
    let inside: Vec<&str> = text.lines().collect();
    assert_eq!(inside.len(), kinds.len(), "{text}");
    for (h, i) in host.iter().zip(&inside) {
        assert_ne!(h, i, "the container shares a namespace with the host");
    }

    // --net host shares exactly one: the network namespace.
    let out = in_box(
        &root,
        &["--net", "host"],
        &["readlink", "/proc/self/ns/net"],
    );
    assert_eq!(stdout(&out).trim_end(), host[4]);
}

#[test]
fn hostname_is_its_own() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let before = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let out = in_box(&root, &["--hostname", "ledger-db-0"], &["hostname"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "ledger-db-0\n");
    let out = in_box(&root, &["--hostname", "x"], &["sh", "-c", "echo $HOSTNAME"]);
    assert_eq!(stdout(&out), "x\n");
    assert_eq!(
        fs::read_to_string("/proc/sys/kernel/hostname").unwrap(),
        before
    );
}

#[test]
fn cannot_reach_host_files() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let secret_dir = std::env::temp_dir().join(format!("loopbox-secret-{}", std::process::id()));
    fs::create_dir_all(&secret_dir).unwrap();
    let secret = secret_dir.join("secret");
    fs::write(&secret, "host-only-content").unwrap();
    let s = secret.to_str().unwrap();
    let script = format!(
        "cat {s}; cat /proc/1/root{s}; cat ../../../../..{s}; cd /; cat ../../..{s}; \
         cat /proc/self/root{s}; echo done"
    );
    let out = in_box(&root, &[], &["sh", "-c", &script]);
    fs::remove_dir_all(&secret_dir).unwrap();
    assert_eq!(stdout(&out), "done\n");

    // / holds only the rootfs plus what loopbox mounted on it.
    let out = in_box(&root, &[], &["ls", "/"]);
    let mut top: Vec<String> = stdout(&out).split_whitespace().map(String::from).collect();
    top.sort();
    assert_eq!(top, ["bin", "dev", "proc", "tmp"]);

    // And no host mount survived pivot_root: every mount point is one
    // loopbox made.
    let out = in_box(&root, &[], &["cat", "/proc/self/mounts"]);
    assert_ok(&out);
    let allowed = [
        "/",
        "/proc",
        "/dev",
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
        "/dev/shm",
    ];
    let points: Vec<String> = stdout(&out)
        .lines()
        .map(|l| l.split(' ').nth(1).unwrap().to_string())
        .collect();
    for p in &points {
        assert!(
            allowed.contains(&p.as_str()),
            "unexpected mount {p} in {points:?}"
        );
    }
    for needed in ["/", "/proc", "/dev", "/dev/null"] {
        assert!(points.iter().any(|p| p == needed), "missing mount {needed}");
    }
}

#[test]
fn devices_work_and_dev_is_minimal() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let out = in_box(
        &root,
        &[],
        &[
            "sh",
            "-c",
            "echo gone > /dev/null && ls /dev && echo x > /dev/shm/f && cat /dev/shm/f",
        ],
    );
    assert_ok(&out);
    let text = stdout(&out);
    let mut entries: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(entries.pop(), Some("x"));
    entries.sort();
    assert_eq!(
        entries,
        [
            "fd", "full", "null", "random", "shm", "stderr", "stdin", "stdout", "tty", "urandom",
            "zero"
        ]
    );
}

#[test]
fn reaps_orphans() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    // Each `( sleep 0 & )` subshell exits at once, so its sleep is orphaned
    // and re-parented to PID 1. If init does not reap, 100 zombies remain.
    let script = "i=0; while [ $i -lt 100 ]; do ( sleep 0 & ); i=$((i+1)); done; \
                  sleep 1; cat /proc/[0-9]*/stat";
    let out = in_box(&root, &[], &["sh", "-c", script]);
    assert_ok(&out);
    let text = stdout(&out);
    let states: Vec<&str> = text
        .lines()
        .filter_map(|l| l.rsplit_once(") ").map(|(_, rest)| &rest[..1]))
        .collect();
    assert!(states.len() >= 2, "too few processes listed: {text}");
    let zombies = states.iter().filter(|s| **s == "Z").count();
    assert_eq!(zombies, 0, "zombies left: {text}");
}

#[test]
fn passes_exit_status_through() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    assert_eq!(
        in_box(&root, &[], &["sh", "-c", "exit 7"]).status.code(),
        Some(7)
    );
    assert_eq!(in_box(&root, &[], &["true"]).status.code(), Some(0));
    // Killed by a signal: 128 + 9.
    assert_eq!(
        in_box(&root, &[], &["sh", "-c", "kill -9 $$"])
            .status
            .code(),
        Some(137)
    );

    let out = in_box(&root, &[], &["no-such-command"]);
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no-such-command"));

    let out = in_box(&root, &[], &["/tmp"]);
    assert_eq!(
        out.status.code(),
        Some(126),
        "a directory is not executable"
    );

    let out = in_box(&root, &["--cwd", "/missing"], &["true"]);
    assert_eq!(out.status.code(), Some(125));
}

#[test]
fn setup_errors_are_reported() {
    if !can_run() {
        return;
    }
    let out = run(&["run", "--rootfs", "/definitely/not/here", "--", "true"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/definitely/not/here"));

    let out = run(&["run", "--rootfs", "/", "--", "true"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be the host's /"),
        "the host's / must be refused up front: {out:?}"
    );
}

#[test]
fn environment_is_clean() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let out = loopbox()
        .args([
            "run",
            "--rootfs",
            root.path(),
            "--env",
            "LEDGER=1",
            "--cwd",
            "/tmp",
            "--",
        ])
        .args(["sh", "-c", "env | grep -v '^PWD=\\|^SHLVL=\\|^_=' ; pwd"])
        .env("HOST_SECRET", "must-not-leak")
        .output()
        .unwrap();
    assert_ok(&out);
    let text = stdout(&out);
    assert!(!text.contains("must-not-leak"), "host env leaked: {text}");
    let mut lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.pop(), Some("/tmp"));
    lines.sort();
    assert_eq!(
        lines,
        [
            "HOME=/root",
            "HOSTNAME=loopbox",
            "LEDGER=1",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        ]
    );
}

#[test]
fn network_none_has_only_loopback_and_it_is_up() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let out = in_box(&root, &[], &["cat", "/proc/net/dev"]);
    assert_ok(&out);
    let names: Vec<String> = stdout(&out)
        .lines()
        .skip(2)
        .map(|l| l.split(':').next().unwrap().trim().to_string())
        .collect();
    assert_eq!(names, ["lo"]);

    let out = in_box(&root, &[], &["ip", "link", "show", "lo"]);
    assert_ok(&out);
    assert!(
        stdout(&out).contains(",UP"),
        "lo is not up: {}",
        stdout(&out)
    );

    // --net host sees the host's interfaces.
    let host = fs::read_to_string("/proc/net/dev").unwrap().lines().count();
    let out = in_box(&root, &["--net", "host"], &["cat", "/proc/net/dev"]);
    assert_eq!(stdout(&out).lines().count(), host);
}

#[test]
fn sigterm_reaches_the_command() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let mut child = loopbox()
        .args(["run", "--rootfs", root.path(), "--"])
        .args([
            "sh",
            "-c",
            "trap 'exit 42' TERM; echo ready; while true; do sleep 1; done",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let pid = child.id().to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let status = wait_with_limit(&mut child, Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(42),
        "the trap must run: SIGTERM was forwarded"
    );
}

#[test]
fn killing_loopbox_kills_the_container() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let mut child = loopbox()
        .args(["run", "--rootfs", root.path(), "--"])
        .args(["sh", "-c", "echo ready; while true; do sleep 1; done"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    let init = children_of(child.id())[0];
    let workload = children_of(init)[0];

    child.kill().unwrap(); // SIGKILL: loopbox gets no chance to clean up
    child.wait().unwrap();
    let start = Instant::now();
    while alive(init) || alive(workload) {
        if start.elapsed() > Duration::from_secs(5) {
            // Do not leave a stray loop running on the machine.
            let _ = Command::new("kill")
                .args(["-9", &workload.to_string()])
                .status();
            panic!("the container (init {init}, workload {workload}) outlived loopbox");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Host pids of a process's children (needs CONFIG_PROC_CHILDREN).
fn children_of(pid: u32) -> Vec<u32> {
    fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect()
}

fn alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z')),
        Err(_) => false,
    }
}

#[test]
fn refuses_without_root() {
    if !can_run() {
        return;
    }
    // Drop to nobody with the host's setpriv. The build directory may not
    // be readable by nobody, so run a world-readable copy of the binary.
    let copy_dir = std::env::temp_dir().join(format!("loopbox-bin-{}", std::process::id()));
    fs::create_dir_all(&copy_dir).unwrap();
    let copy = copy_dir.join("loopbox");
    fs::copy(env!("CARGO_BIN_EXE_loopbox"), &copy).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&copy_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new("setpriv")
        .args(["--reuid=65534", "--regid=65534", "--clear-groups", "--"])
        .arg(&copy)
        .args(["run", "--rootfs", "/tmp", "--", "true"])
        .output();
    fs::remove_dir_all(&copy_dir).unwrap();
    let out = out.expect("setpriv (util-linux) is needed for this test");
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("must run as root"));
}
