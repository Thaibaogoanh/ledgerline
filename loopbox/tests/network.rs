//! A5: bridge networking. Needs root; skipped otherwise.
//!
//! Every test works in a network namespace of its own, held open by
//! `unshare --net sleep 1000` and entered with `nsenter --net=...`: the
//! bridge, the veth pairs and the published ports never touch the host's
//! real network, and all of it vanishes when the holder dies.

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

struct NetNs {
    holder: Child,
    ns: String,
    /// --root for create/start/...
    state: PathBuf,
    /// Where loopbox keeps this namespace's leases.
    leases: PathBuf,
    containers: Vec<String>,
}

impl NetNs {
    fn new() -> NetNs {
        let holder = Command::new("unshare")
            .args(["--net", "sleep", "1000"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let ns = format!("/proc/{}/ns/net", holder.id());
        let own = fs::read_link("/proc/self/ns/net").unwrap();
        // unshare execs sleep once the namespace exists.
        let start = Instant::now();
        while fs::read_link(&ns).ok().is_none_or(|l| l == own) {
            assert!(start.elapsed() < Duration::from_secs(5), "no new netns");
            std::thread::sleep(Duration::from_millis(10));
        }
        let inode = fs::metadata(&ns).unwrap().ino();
        let state = std::env::temp_dir().join(format!(
            "loopbox-state-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let net = NetNs {
            holder,
            ns,
            state,
            leases: PathBuf::from(format!("/run/loopbox/net/{inode}")),
            containers: Vec::new(),
        };
        // A new namespace starts with lo down; a real host has it up, and
        // published ports are reached through 127.0.0.1.
        assert_ok(&net.exec(
            busybox().to_str().unwrap(),
            &["ip", "link", "set", "lo", "up"],
        ));
        net
    }

    /// Runs `program args` inside the namespace, with a time limit.
    fn exec(&self, program: &str, args: &[&str]) -> Output {
        let child = Command::new("nsenter")
            .arg(format!("--net={}", self.ns))
            .arg(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_output(child, Duration::from_secs(60))
    }

    fn lb(&self, args: &[&str]) -> Output {
        let mut all = vec!["--root", self.state.to_str().unwrap()];
        all.extend_from_slice(args);
        self.exec(env!("CARGO_BIN_EXE_loopbox"), &all)
    }

    fn create(&mut self, name: &str, rootfs: &Rootfs, extra: &[&str], command: &[&str]) -> Output {
        let mut args = vec!["create", "--name", name, "--rootfs", rootfs.path()];
        args.extend_from_slice(extra);
        args.push("--");
        args.extend_from_slice(command);
        let out = self.lb(&args);
        if out.status.success() {
            self.containers.push(name.to_string());
        }
        out
    }

    fn state_of(&self, name: &str, key: &str) -> String {
        let out = self.lb(&["state", name]);
        assert_ok(&out);
        stdout(&out)
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")).map(String::from))
            .unwrap_or_default()
    }

    /// Interface names in the namespace.
    fn links(&self) -> Vec<String> {
        let out = self.exec(busybox().to_str().unwrap(), &["ip", "-o", "link"]);
        assert_ok(&out);
        stdout(&out)
            .lines()
            .filter_map(|l| l.split(": ").nth(1))
            .map(|n| n.split('@').next().unwrap().to_string())
            .collect()
    }

    fn lease_lines(&self) -> Vec<String> {
        fs::read_to_string(self.leases.join("leases"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
}

impl Drop for NetNs {
    fn drop(&mut self) {
        for name in self.containers.clone() {
            let _ = self.lb(&["delete", "--force", &name]);
        }
        let _ = self.holder.kill();
        let _ = self.holder.wait();
        let _ = fs::remove_dir_all(&self.leases);
        let _ = fs::remove_dir_all(&self.state);
    }
}

/// A busybox rootfs that can serve and fetch HTTP.
fn web_rootfs() -> Rootfs {
    let rootfs = Rootfs::new();
    for applet in ["httpd", "wget"] {
        std::os::unix::fs::symlink("busybox", rootfs.dir.join("bin").join(applet)).unwrap();
    }
    fs::create_dir_all(rootfs.dir.join("www")).unwrap();
    fs::write(rootfs.dir.join("www/index.html"), "hello over the bridge\n").unwrap();
    rootfs
}

const SERVE: [&str; 6] = ["httpd", "-f", "-p", "8080", "-h", "/www"];

/// A shell loop that fetches `url` until the server answers (up to 10 s).
fn fetch(url: &str) -> String {
    format!("for i in $(seq 100); do wget -q -O - {url} && exit 0; sleep 0.1; done; exit 1")
}

#[test]
fn containers_on_the_bridge_reach_each_other() {
    if !can_run() {
        return;
    }
    let rootfs = web_rootfs();
    let mut net = NetNs::new();
    let server = unique_name("srv");
    assert_ok(&net.create(&server, &rootfs, &["--net", "bridge"], &SERVE));
    assert_ok(&net.lb(&["start", &server]));
    let ip = net.state_of(&server, "ip");
    assert!(ip.starts_with("10.88."), "server ip {ip:?}");

    // Another container on the same bridge fetches a page from it.
    let out = net.lb(&[
        "run",
        "--rootfs",
        rootfs.path(),
        "--net",
        "bridge",
        "--",
        "sh",
        "-c",
        &fetch(&format!("http://{ip}:8080/")),
    ]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello over the bridge\n");

    // Inside: eth0 with a 10.88 address, lo, and the default route.
    let out = net.lb(&[
        "run",
        "--rootfs",
        rootfs.path(),
        "--net",
        "bridge",
        "--",
        "sh",
        "-c",
        "ip -o -4 addr; ip route",
    ]);
    assert_ok(&out);
    let text = stdout(&out);
    assert!(
        text.contains("eth0    inet 10.88.") || text.contains("eth0 inet 10.88."),
        "{text}"
    );
    assert!(
        text.contains("lo    inet 127.0.0.1") || text.contains("lo inet 127.0.0.1"),
        "{text}"
    );
    assert!(text.contains("default via 10.88.0.1 dev eth0"), "{text}");

    // The host end of the server's veth is on the bridge in the namespace.
    let links = net.links();
    assert!(links.contains(&"loopbr0".to_string()), "{links:?}");
    assert_eq!(
        links.iter().filter(|l| l.starts_with("lb")).count(),
        1,
        "{links:?}"
    );
}

#[test]
fn a_published_port_reaches_the_container_from_the_host() {
    if !can_run() {
        return;
    }
    let rootfs = web_rootfs();
    let mut net = NetNs::new();
    let server = unique_name("pub");
    assert_ok(&net.create(
        &server,
        &rootfs,
        &["--net", "bridge", "--publish", "18080:8080"],
        &SERVE,
    ));
    assert_ok(&net.lb(&["start", &server]));
    let out = net.exec(
        busybox().to_str().unwrap(),
        &["sh", "-c", &fetch("http://127.0.0.1:18080/")],
    );
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello over the bridge\n");

    // The port is taken now: a second container asking for it is refused
    // before it gets an address or a veth.
    let leases = net.lease_lines();
    let links = net.links();
    let again = unique_name("pub2");
    let out = net.create(
        &again,
        &rootfs,
        &["--net", "bridge", "--publish", "18080:80"],
        &["true"],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("18080"), "{err}");
    assert_eq!(net.lease_lines(), leases);
    assert_eq!(net.links(), links);

    // Stopping the server closes the port and returns everything.
    assert_ok(&net.lb(&["kill", &server, "KILL"]));
    assert_eq!(net.lb(&["wait", &server]).status.code(), Some(137));
    assert!(net.lease_lines().is_empty(), "{:?}", net.lease_lines());
    assert_eq!(net.links(), ["lo", "loopbr0"]);
    let out = net.exec(
        busybox().to_str().unwrap(),
        &[
            "wget",
            "-q",
            "-T",
            "2",
            "-O",
            "-",
            "http://127.0.0.1:18080/",
        ],
    );
    assert!(!out.status.success(), "the port still answers");
}

#[test]
fn a_thousand_containers_leak_no_veth_and_no_address() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let net = NetNs::new();
    let rounds: usize = std::env::var("LOOPBOX_NET_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let start = Instant::now();
    // In batches, so 1000 containers cost 10 nsenter calls, not 1000.
    let batch = 100.min(rounds);
    let script = format!(
        "for i in $(seq {batch}); do {} run --rootfs {} --net bridge -- true || exit 1; done",
        env!("CARGO_BIN_EXE_loopbox"),
        rootfs.path()
    );
    for _ in 0..rounds / batch {
        let out = net.exec("/bin/sh", &["-c", &script]);
        assert_ok(&out);
    }
    eprintln!(
        "{} bridged containers in {:.1} s",
        rounds / batch * batch,
        start.elapsed().as_secs_f64()
    );
    assert_eq!(net.links(), ["lo", "loopbr0"]);
    assert!(net.lease_lines().is_empty(), "{:?}", net.lease_lines());
}

#[test]
fn a_lease_left_by_a_killed_monitor_is_reclaimed() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let mut net = NetNs::new();
    let first = unique_name("lost");
    assert_ok(&net.create(&first, &rootfs, &["--net", "bridge"], &["sleep", "1000"]));
    assert_ok(&net.lb(&["start", &first]));
    let ip = net.state_of(&first, "ip");
    let monitor: u32 = net.state_of(&first, "monitor_pid").parse().unwrap();
    // kill -9 the monitor: it never gets to return the lease. The container
    // dies with it (parent-death signal) and the kernel removes its veth.
    signal(monitor, "-KILL");
    // Returns once the monitor is gone (its exit code is lost with it).
    let _ = net.lb(&["wait", &first]);
    let start = Instant::now();
    while net.links().iter().any(|l| l.starts_with("lb")) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "veth still there"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        net.lease_lines().len(),
        1,
        "the lease is stale but still written"
    );

    // The next container gets the same address back.
    let second = unique_name("next");
    assert_ok(&net.create(&second, &rootfs, &["--net", "bridge"], &["true"]));
    assert_eq!(net.state_of(&second, "ip"), ip);
    assert_ok(&net.lb(&["start", &second]));
    assert_eq!(net.lb(&["wait", &second]).status.code(), Some(0));
    assert!(net.lease_lines().is_empty(), "{:?}", net.lease_lines());
}
