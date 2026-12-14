//! Milestone A2: cgroup v2 limits. Every test that could hurt the host if
//! the limit were missing is bounded on its own (a fixed number of forks, a
//! string that stops doubling at 128 MiB), so a broken loopbox, or a mutant
//! in the mutation run, fails the test instead of taking the machine down.
#![cfg(target_os = "linux")]

mod common;

use common::*;
use std::fs;
use std::time::{Duration, Instant};

#[test]
fn memory_limit_kills_the_whole_container() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    // A shell string that doubles 27 times reaches 128 MiB, four times the
    // limit. With swap allowed it would survive by swapping, so this also
    // proves memory.swap.max = 0 (the dev machine has 2 GiB of swap).
    let script = "x=a; i=0; while [ $i -lt 27 ]; do x=$x$x; i=$((i+1)); done; echo survived";
    let out = in_box(&root, &["--memory", "32m"], &["sh", "-c", script]);
    assert!(!stdout(&out).contains("survived"), "the limit did not hold");
    assert_eq!(out.status.code(), Some(137), "killed by SIGKILL: {out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("out of memory"),
        "OOM must be reported: {stderr}"
    );

    // The same script with room to spare runs to the end, and nothing is
    // reported: the message comes from memory.events, not from the 137.
    let out = in_box(&root, &["--memory", "1g"], &["sh", "-c", script]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "survived\n");
    let out = in_box(&root, &[], &["sh", "-c", "kill -9 $$"]);
    assert_eq!(out.status.code(), Some(137));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("out of memory"));
}

#[test]
fn pids_limit_stops_a_fork_storm() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    // A child shell tries to start 100 background sleeps under a limit of
    // 16 tasks. busybox ash aborts its whole script when a fork fails, so
    // the storm runs in a child shell and this one survives to count, with
    // builtins only: at the limit, even `ls` could not be started.
    let script = "sh -c 'i=0; while [ $i -lt 100 ]; do sleep 30 & i=$((i+1)); done' 2>/dev/null; \
                  n=0; for d in /proc/[0-9]*; do n=$((n+1)); done; echo $n";
    let out = in_box(&root, &["--pids", "16"], &["sh", "-c", script]);
    assert_ok(&out);
    let n: u32 = stdout(&out).trim().parse().unwrap();
    // init + sh + the sleeps that fitted: exactly the limit, give or take
    // a fork still in flight.
    assert!((14..=16).contains(&n), "{n} processes under pids.max = 16");

    let out = in_box(&root, &[], &["sh", "-c", script]);
    let n: u32 = stdout(&out).trim().parse().unwrap();
    assert!(n > 100, "without --pids all 100 fit, got {n}");
}

#[test]
fn cpu_limit_is_enforced() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let name = unique_name("cpu");
    let (mut child, _) = spawn_until_ready(&[
        "run",
        "--rootfs",
        root.path(),
        "--name",
        &name,
        "--cpus",
        "0.5",
        "--",
        "sh",
        "-c",
        "echo ready; while :; do :; done",
    ]);
    let stat = cgroup_dir(&name).join("cpu.stat");
    let read = |key: &str| -> u64 {
        let text = fs::read_to_string(&stat).unwrap();
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.parse().ok())
            .unwrap()
    };
    std::thread::sleep(Duration::from_millis(300));
    let (cpu0, t0) = (read("usage_usec"), Instant::now());
    std::thread::sleep(Duration::from_secs(2));
    let (cpu1, wall) = (read("usage_usec"), t0.elapsed());
    let throttled = read("nr_throttled");

    signal(child.id(), "-TERM");
    let status = wait_with_limit(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(143), "the busy loop dies of SIGTERM");

    let share = (cpu1 - cpu0) as f64 / wall.as_micros() as f64;
    eprintln!("cpu share under --cpus 0.5: {share:.3}, throttled {throttled} times");
    // A busy loop alone would take a whole core (1.0). The quota caps it at
    // 0.5; the lower bound only guards against a machine too busy to run it.
    assert!((0.35..=0.56).contains(&share), "share {share:.3}");
    assert!(throttled > 0);
    assert!(!cgroup_dir(&name).exists(), "cgroup removed after exit");
}

#[test]
fn cgroup_lives_exactly_as_long_as_the_container() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let name = unique_name("life");
    let dir = cgroup_dir(&name);
    assert!(!dir.exists());
    let (mut child, before) = spawn_until_ready(&[
        "run",
        "--rootfs",
        root.path(),
        "--name",
        &name,
        "--memory",
        "64m",
        "--pids",
        "50",
        "--cpus",
        "1.5",
        "--",
        "sh",
        "-c",
        "cat /proc/self/cgroup; echo ready; while true; do sleep 1; done",
    ]);
    // Inside: a cgroup namespace, so the container sees itself at the root.
    assert_eq!(before, ["0::/"]);

    // Outside: the processes sit in /loopbox/<name>, with the limits set.
    let init = children_of(child.id())[0];
    let workload = children_of(init)[0];
    for pid in [init, workload] {
        let cg = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        assert_eq!(cg.trim_end(), format!("0::/loopbox/{name}"));
    }
    let file = |f: &str| {
        fs::read_to_string(dir.join(f))
            .unwrap()
            .trim_end()
            .to_string()
    };
    assert_eq!(file("memory.max"), (64u64 << 20).to_string());
    assert_eq!(file("memory.swap.max"), "0");
    assert_eq!(file("memory.oom.group"), "1");
    assert_eq!(file("pids.max"), "50");
    assert_eq!(file("cpu.max"), "150000 100000");
    // The supervisor stays outside: it must survive the container's OOM.
    let own = fs::read_to_string(format!("/proc/{}/cgroup", child.id())).unwrap();
    assert!(
        !own.contains("/loopbox/"),
        "supervisor inside the cgroup: {own}"
    );

    // A second container with the same name is refused, the first unharmed.
    let out = run(&[
        "run",
        "--rootfs",
        root.path(),
        "--name",
        &name,
        "--",
        "true",
    ]);
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
    assert!(alive(workload));

    signal(child.id(), "-TERM");
    wait_with_limit(&mut child, Duration::from_secs(10));
    assert!(!dir.exists(), "cgroup left behind: {}", dir.display());
    assert!(!alive(init) && !alive(workload));
}

#[test]
fn no_limits_means_unlimited_but_still_a_cgroup() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let name = unique_name("plain");
    let (mut child, _) = spawn_until_ready(&[
        "run",
        "--rootfs",
        root.path(),
        "--name",
        &name,
        "--",
        "sh",
        "-c",
        "echo ready; while true; do sleep 1; done",
    ]);
    let file = |f: &str| {
        fs::read_to_string(cgroup_dir(&name).join(f))
            .unwrap()
            .trim_end()
            .to_string()
    };
    assert_eq!(file("memory.max"), "max");
    assert_eq!(file("pids.max"), "max");
    assert_eq!(file("cpu.max"), "max 100000");
    signal(child.id(), "-TERM");
    wait_with_limit(&mut child, Duration::from_secs(10));
    assert!(!cgroup_dir(&name).exists());
}
