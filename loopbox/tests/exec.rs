//! `loopbox exec`: a process in a running container gets the container's
//! world and exactly the container's restrictions, never more.
//! Needs root; skipped otherwise (CI runs them with sudo).

mod common;

use common::*;
use std::collections::BTreeMap;
use std::fs;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// A container whose COMMAND records its own `loopbox probe`, then waits.
fn recorder(root: &StateRoot, name: &str, rootfs: &Rootfs, extra: &[&str]) {
    let mut opts = vec!["--read-only"]; // /tmp is then a 1777 tmpfs any user can write
    opts.extend_from_slice(extra);
    root.create(
        name,
        rootfs,
        &opts,
        &[
            "sh",
            "-c",
            "loopbox probe > /tmp/own; echo marker > /tmp/marker; exec sleep 1000",
        ],
    );
    assert_ok(&root.lb(&["start", name]));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root
        .lb(&["exec", name, "--", "cat", "/tmp/marker"])
        .status
        .success()
    {
        assert!(
            Instant::now() < deadline,
            "the container never wrote its marker"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn parse_probe(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(|l| {
            let (k, v) = l.split_once(' ').unwrap_or((l, ""));
            (k.to_string(), v.to_string())
        })
        .collect()
}

/// The core promise, for three different security settings: what an exec'd
/// process may do is exactly what COMMAND may do. Every line of `loopbox
/// probe` (uid, gid, groups, all five capability sets, no_new_privs, the
/// seccomp mode, and the syscalls the filter refuses) must match.
#[test]
fn exec_gets_exactly_the_restrictions_of_command() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    for (i, extra) in [
        &[][..],
        &["--user", "1000:1000", "--cap-add", "NET_BIND_SERVICE"],
        &["--seccomp", "unconfined", "--cap-add", "CHOWN"],
    ]
    .iter()
    .enumerate()
    {
        let name = unique_name(&format!("exec-sec{i}"));
        recorder(&root, &name, &rootfs, extra);
        let own = root.lb(&["exec", &name, "--", "cat", "/tmp/own"]);
        assert_ok(&own);
        let exec = root.lb(&["exec", &name, "--", "loopbox", "probe"]);
        assert_ok(&exec);
        let (own, exec) = (parse_probe(&stdout(&own)), parse_probe(&stdout(&exec)));
        assert!(own.len() >= 10, "probe output too short: {own:?}");
        assert_eq!(own, exec, "settings {extra:?}: exec differs from COMMAND");
        // And not by accident: the settings really differ between rounds.
        match i {
            0 => assert_eq!(
                (
                    own["uid"].as_str(),
                    own["seccomp"].as_str(),
                    own["cap_eff"].as_str()
                ),
                ("0 0 0 0", "2", "0000000000000000")
            ),
            1 => assert_eq!(
                (own["uid"].as_str(), own["cap_eff"].as_str()),
                ("1000 1000 1000 1000", "0000000000000400")
            ),
            _ => assert_eq!(own["seccomp"], "0"),
        }
        assert_eq!(own["no_new_privs"], "1");
        assert_ok(&root.lb(&["delete", "--force", &name]));
    }
}

/// The exec'd process lives in the container's world: its files, hostname,
/// PID, network and cgroup namespaces, its environment.
#[test]
fn exec_sees_the_container_not_the_host() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    let name = unique_name("exec-world");
    recorder(
        &root,
        &name,
        &rootfs,
        &[
            "--hostname",
            "inside",
            "--env",
            "GREETING=hello there",
            "--cwd",
            "/tmp",
        ],
    );
    let sh = |script: &str| {
        let out = root.lb(&["exec", &name, "--", "sh", "-c", script]);
        assert_ok(&out);
        stdout(&out).trim().to_string()
    };
    assert_eq!(sh("cat /tmp/marker"), "marker"); // the container's own tmpfs
    assert_eq!(sh("hostname"), "inside");
    assert_eq!(sh("echo $GREETING"), "hello there");
    assert_eq!(sh("pwd"), "/tmp");
    // cgroup namespace: the container's cgroup is its root.
    assert_eq!(sh("cat /proc/self/cgroup"), "0::/");
    // PID namespace: only the container's processes (init, sleep, this sh
    // and its cat; never the host's).
    let pids: Vec<u32> = sh("ls /proc")
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    assert!(pids.contains(&1) && pids.len() <= 6, "pids seen: {pids:?}");
    // --net none: the container's network namespace has only lo.
    let links = sh("cat /proc/net/dev | tail -n +3 | wc -l");
    assert_eq!(links, "1", "interfaces besides lo are visible");
    // The read-only root stays read-only.
    let out = root.lb(&["exec", &name, "--", "touch", "/etc-new"]);
    assert!(!out.status.success(), "wrote to the read-only root");
}

#[test]
fn exit_status_and_errors() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    let name = unique_name("exec-exit");
    recorder(&root, &name, &rootfs, &[]);
    assert_eq!(
        root.lb(&["exec", &name, "--", "sh", "-c", "exit 7"])
            .status
            .code(),
        Some(7)
    );
    assert_eq!(
        root.lb(&["exec", &name, "--", "no-such-program"])
            .status
            .code(),
        Some(127)
    );
    assert_eq!(
        root.lb(&["exec", &name, "--", "sh", "-c", "kill -9 $$"])
            .status
            .code(),
        Some(137)
    );

    // Only running containers.
    let created = unique_name("exec-created");
    root.create(&created, &rootfs, &[], &["sleep", "1000"]);
    let out = root.lb(&["exec", &created, "--", "true"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("not running"));
    let done = unique_name("exec-done");
    root.create(&done, &rootfs, &[], &["true"]);
    assert_ok(&root.lb(&["start", &done]));
    root.lb(&["wait", &done]);
    assert!(!root.lb(&["exec", &done, "--", "true"]).status.success());
    assert!(!root
        .lb(&["exec", "nonexistent", "--", "true"])
        .status
        .success());

    // A damaged exec.conf refuses the exec: never fall back to defaults
    // (root, no filter).
    fs::write(root.container(&name).join("exec.conf"), "uid=0\n").unwrap();
    let out = root.lb(&["exec", &name, "--", "true"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("exec.conf"));
}

/// The state file only records a pid number. If the init died and the
/// kernel handed that number to a host process, exec must refuse rather than
/// join the host's namespaces.
#[test]
fn a_reused_pid_is_not_entered() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    let name = unique_name("exec-reuse");
    recorder(&root, &name, &rootfs, &[]);
    let mut stranger = std::process::Command::new("sleep")
        .arg("1000")
        .spawn()
        .unwrap();
    let file = root.container(&name).join("state");
    let real = fs::read_to_string(&file).unwrap();
    let init = root.state(&name)["init_pid"].clone();
    let forged = real.replace(
        &format!("init_pid={init}\n"),
        &format!("init_pid={}\n", stranger.id()),
    );
    assert_ne!(forged, real, "state has no init_pid line");
    fs::write(&file, forged).unwrap();
    let out = root.lb(&["exec", &name, "--", "true"]);
    fs::write(&file, real).unwrap();
    let _ = stranger.kill();
    let _ = stranger.wait();
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("not the init"),
        "exec entered a process that is not the container's init: {out:?}"
    );
    // The real init still works.
    assert_ok(&root.lb(&["exec", &name, "--", "true"]));
}

/// The exec'd process is in the container's cgroup: it counts against the
/// limits, and killing the container kills it. Killing `loopbox exec`
/// kills it too (PDEATHSIG), so a probe timeout leaves nothing behind.
#[test]
fn exec_processes_belong_to_the_container() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    let name = unique_name("exec-cg");
    recorder(&root, &name, &rootfs, &[]);
    let procs = || {
        fs::read_to_string(cgroup_dir(&name).join("cgroup.procs"))
            .unwrap()
            .lines()
            .count()
    };
    let before = procs();

    let spawn = || {
        loopbox()
            .args([
                "--root",
                root.dir.to_str().unwrap(),
                "exec",
                &name,
                "--",
                "sleep",
                "1000",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut first = spawn();
    let deadline = Instant::now() + Duration::from_secs(10);
    while procs() < before + 2 {
        assert!(
            Instant::now() < deadline,
            "loopbox exec and its child never joined the cgroup"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // loopbox exec itself, waiting inside the container's namespaces and
    // cgroup, holds CAP_KILL (bit 5) and nothing else, like init.
    // It confines itself right after forking: give it a moment.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut status = String::new();
    while Instant::now() < deadline {
        status = fs::read_to_string(format!("/proc/{}/status", first.id())).unwrap();
        if status.contains("CapEff:\t0000000000000020") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap()
            .trim()
            .to_string()
    };
    assert_eq!(field("CapEff:"), "0000000000000020");
    assert_eq!(field("CapPrm:"), "0000000000000020");
    assert_eq!(field("CapBnd:"), "0000000000000020");
    assert_eq!(field("NoNewPrivs:"), "1");
    // kill -9 the exec process: its child goes with it.
    let child = children_of(first.id());
    assert_eq!(child.len(), 1, "children of loopbox exec: {child:?}");
    first.kill().unwrap();
    first.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(child[0]) {
        assert!(
            Instant::now() < deadline,
            "the exec'd process outlived loopbox exec"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Deleting the container kills a running exec as well.
    let mut second = spawn();
    while procs() < before + 2 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_ok(&root.lb(&["delete", "--force", &name]));
    let status = wait_with_limit(&mut second, Duration::from_secs(10));
    assert!(!status.success(), "exec survived its container: {status:?}");
}

#[test]
fn exec_into_a_host_network_container() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new().with_probe();
    let root = StateRoot::new();
    let name = unique_name("exec-hostnet");
    recorder(&root, &name, &rootfs, &["--net", "host"]);
    assert_ok(&root.lb(&["exec", &name, "--", "true"]));
}
