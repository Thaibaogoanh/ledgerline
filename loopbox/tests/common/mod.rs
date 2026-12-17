//! Shared by the loopbox integration tests: a busybox rootfs, running the
//! real binary with a time limit, and process helpers.
#![allow(dead_code)] // each test file uses a different subset

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const APPLETS: [&str; 19] = [
    "sh", "cat", "ls", "echo", "sleep", "hostname", "kill", "ip", "true", "seq", "grep", "mount",
    "id", "env", "readlink", "touch", "chown", "stat", "wc",
];

pub fn can_run() -> bool {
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
pub struct Rootfs {
    pub dir: PathBuf,
}

pub static NEXT: AtomicUsize = AtomicUsize::new(0);

impl Rootfs {
    pub fn new() -> Rootfs {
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

    pub fn path(&self) -> &str {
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
pub fn busybox() -> PathBuf {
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
pub fn has_interpreter(elf: &[u8]) -> bool {
    assert_eq!(&elf[..4], b"\x7fELF");
    let u16_at = |o: usize| u16::from_le_bytes([elf[o], elf[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(elf[0x20..0x28].try_into().unwrap()) as usize;
    let (size, count) = (u16_at(0x36), u16_at(0x38));
    (0..count).any(|i| {
        let at = phoff + i * size;
        u32::from_le_bytes(elf[at..at + 4].try_into().unwrap()) == 3
    })
}

pub fn loopbox() -> Command {
    Command::new(env!("CARGO_BIN_EXE_loopbox"))
}

/// Runs loopbox with `args` and a 20 s limit, so a broken init cannot hang
/// the test suite.
pub fn run(args: &[&str]) -> Output {
    let child = loopbox()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_output(child, Duration::from_secs(20))
}

pub fn wait_output(mut child: Child, limit: Duration) -> Output {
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

pub fn wait_with_limit(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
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

pub fn in_box(rootfs: &Rootfs, extra: &[&str], command: &[&str]) -> Output {
    let mut args = vec!["run", "--rootfs", rootfs.path()];
    args.extend_from_slice(extra);
    args.push("--");
    args.extend_from_slice(command);
    run(&args)
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

pub fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "status {:?}\nstdout: {}\nstderr: {}",
        out.status,
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Host pids of a process's children (needs CONFIG_PROC_CHILDREN).
pub fn children_of(pid: u32) -> Vec<u32> {
    fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect()
}

pub fn alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z')),
        Err(_) => false,
    }
}

/// A name no other test (or earlier run) uses: `t-<test pid>-<tag>`.
pub fn unique_name(tag: &str) -> String {
    format!("t-{}-{tag}", std::process::id())
}

pub fn cgroup_dir(name: &str) -> PathBuf {
    PathBuf::from("/sys/fs/cgroup/loopbox").join(name)
}

/// Starts loopbox with `args` and reads its stdout up to a line `ready`.
/// Returns the child and the lines printed before `ready`.
// The child is returned on success and waited for by the caller.
#[allow(clippy::zombie_processes)]
pub fn spawn_until_ready(args: &[&str]) -> (Child, Vec<String>) {
    use std::io::{BufRead, BufReader};
    let mut child = loopbox()
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut before = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            let _ = child.kill();
            let status = child.wait();
            panic!("loopbox exited before printing ready ({status:?}); got {before:?}");
        }
        if line == "ready\n" {
            return (child, before);
        }
        before.push(line.trim_end().to_string());
    }
}

/// Sends `signal` (e.g. "-TERM") to a process with the host's kill.
pub fn signal(pid: u32, signal: &str) {
    assert!(Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
        .unwrap()
        .success());
}

impl Rootfs {
    /// Adds the loopbox binary itself as /bin/loopbox (to run `loopbox
    /// probe` inside), its shared libraries at the same paths as on the
    /// host, and a setuid-root copy as /bin/loopbox-suid.
    pub fn with_probe(self) -> Rootfs {
        use std::os::unix::fs::PermissionsExt;
        let binary = env!("CARGO_BIN_EXE_loopbox");
        let ldd = Command::new("ldd").arg(binary).output().expect("ldd");
        let text = String::from_utf8(ldd.stdout).unwrap();
        for line in text.lines() {
            // "libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x...)" or
            // "/lib64/ld-linux-x86-64.so.2 (0x...)"; linux-vdso has no file.
            let path = line
                .split("=>")
                .last()
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap_or("");
            if !path.starts_with('/') {
                continue;
            }
            let target = self.dir.join(path.trim_start_matches('/'));
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::copy(path, &target).unwrap();
        }
        let bin = self.dir.join("bin");
        fs::copy(binary, bin.join("loopbox")).unwrap();
        let suid = bin.join("loopbox-suid");
        fs::copy(binary, &suid).unwrap();
        // Owned by root (the tests run as root), setuid bit on.
        fs::set_permissions(&suid, fs::Permissions::from_mode(0o4755)).unwrap();
        self
    }
}

/// Runs `loopbox probe` (or `program probe`) in a container and returns
/// its "key value" lines as a map.
pub fn probe(
    rootfs: &Rootfs,
    extra: &[&str],
    program: &str,
) -> std::collections::BTreeMap<String, String> {
    let out = in_box(rootfs, extra, &[program, "probe"]);
    assert_ok(&out);
    stdout(&out)
        .lines()
        .map(|l| {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            (k.to_string(), v.to_string())
        })
        .collect()
}

/// A throwaway state root. On drop, every container left in it is force
/// deleted (so a failing test leaks no process or cgroup), then the root
/// is removed if nothing is mounted inside it.
pub struct StateRoot {
    pub dir: PathBuf,
}

impl StateRoot {
    pub fn new() -> StateRoot {
        let dir = std::env::temp_dir().join(format!(
            "loopbox-state-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        StateRoot { dir }
    }

    pub fn lb(&self, args: &[&str]) -> Output {
        let mut all = vec!["--root", self.dir.to_str().unwrap()];
        all.extend_from_slice(args);
        run(&all)
    }

    pub fn container(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// `loopbox state NAME` as a map.
    pub fn state(&self, name: &str) -> std::collections::BTreeMap<String, String> {
        let out = self.lb(&["state", name]);
        assert_ok(&out);
        stdout(&out)
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub fn create(&self, name: &str, rootfs: &Rootfs, extra: &[&str], command: &[&str]) {
        let mut args = vec!["create", "--name", name, "--rootfs", rootfs.path()];
        args.extend_from_slice(extra);
        args.push("--");
        args.extend_from_slice(command);
        assert_ok(&self.lb(&args));
    }
}

impl Drop for StateRoot {
    fn drop(&mut self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().into_string().unwrap();
            let _ = self.lb(&["delete", "--force", &name]);
        }
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let prefix = self.dir.to_str().unwrap();
        if mounts
            .lines()
            .any(|l| l.split(' ').nth(4).is_some_and(|m| m.starts_with(prefix)))
        {
            panic!("{prefix} still has mounts; not deleting it");
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}
