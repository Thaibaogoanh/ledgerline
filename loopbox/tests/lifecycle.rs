//! A6: create / start / kill / wait / delete / ps / logs, with no daemon.
//! Needs root; skipped otherwise (CI runs them with sudo).

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// A throwaway state root. On drop, every container left in it is force
/// deleted (so a failing test leaks no process or cgroup), then the root
/// is removed if nothing is mounted inside it.
struct StateRoot {
    dir: PathBuf,
}

impl StateRoot {
    fn new() -> StateRoot {
        let dir = std::env::temp_dir().join(format!(
            "loopbox-state-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        StateRoot { dir }
    }

    fn lb(&self, args: &[&str]) -> Output {
        let mut all = vec!["--root", self.dir.to_str().unwrap()];
        all.extend_from_slice(args);
        run(&all)
    }

    fn container(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// `loopbox state NAME` as a map.
    fn state(&self, name: &str) -> std::collections::BTreeMap<String, String> {
        let out = self.lb(&["state", name]);
        assert_ok(&out);
        stdout(&out)
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn create(&self, name: &str, rootfs: &Rootfs, extra: &[&str], command: &[&str]) {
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

fn code(out: &Output) -> i32 {
    out.status.code().expect("loopbox exited normally")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Polls `check` every 20 ms for up to 10 s.
fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn create_sets_up_and_start_runs() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();
    let name = unique_name("life");
    let marker = rootfs.dir.join("tmp/ran");
    root.create(
        &name,
        &rootfs,
        &[],
        &[
            "sh",
            "-c",
            "touch /tmp/ran; echo to-stdout; echo to-stderr >&2; exit 7",
        ],
    );

    // Set up, cgroup and all, but COMMAND has not run.
    let state = root.state(&name);
    assert_eq!(state["status"], "created");
    assert!(!marker.exists(), "COMMAND ran before start");
    assert!(cgroup_dir(&name).is_dir());
    let ps = stdout(&root.lb(&["ps"]));
    let row = ps
        .lines()
        .find(|l| l.starts_with(&name))
        .expect("ps lists it");
    assert!(
        row.contains("created") && row.contains("touch /tmp/ran"),
        "{row}"
    );

    assert_ok(&root.lb(&["start", &name]));
    assert_eq!(code(&root.lb(&["wait", &name])), 7);
    assert!(marker.exists());

    let logs = stdout(&root.lb(&["logs", &name]));
    assert_eq!(logs, "to-stdout\nto-stderr\n");
    let state = root.state(&name);
    assert_eq!(state["status"], "stopped");
    assert_eq!(state["exit_code"], "7");
    assert_eq!(state["monitor_lost"], "false");
    assert_eq!(state["cgroup_removed"], "true");
    assert!(
        !cgroup_dir(&name).exists(),
        "the monitor removes the cgroup"
    );

    // A stopped container cannot be started again.
    let again = root.lb(&["start", &name]);
    assert_ne!(code(&again), 0);
    assert!(
        stderr(&again).contains("stopped, not created"),
        "{}",
        stderr(&again)
    );

    assert_ok(&root.lb(&["delete", &name]));
    assert!(!root.container(&name).exists());
    assert_ne!(code(&root.lb(&["state", &name])), 0);

    // wait really waits: here COMMAND outlives the time it takes to start
    // a process, so an early answer would be "still running".
    let slow = unique_name("slow");
    root.create(&slow, &rootfs, &[], &["sh", "-c", "sleep 1; exit 4"]);
    assert_ok(&root.lb(&["start", &slow]));
    let began = Instant::now();
    let waited = root.lb(&["wait", &slow]);
    assert_eq!(code(&waited), 4, "{}", stderr(&waited));
    assert!(
        began.elapsed() >= Duration::from_millis(700),
        "wait returned early"
    );

    // COMMAND running as another user still gets past the start FIFO.
    let user = unique_name("user");
    root.create(&user, &rootfs, &["--user", "1000"], &["id", "-u"]);
    assert_ok(&root.lb(&["start", &user]));
    assert_eq!(code(&root.lb(&["wait", &user])), 0);
    assert_eq!(stdout(&root.lb(&["logs", &user])), "1000\n");
}

#[test]
fn kill_forwards_signals_and_kill_9_takes_everything() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();

    // TERM reaches COMMAND, which handles it.
    let polite = unique_name("term");
    root.create(
        &polite,
        &rootfs,
        &[],
        &[
            "sh",
            "-c",
            "trap 'echo got TERM; exit 3' TERM; echo ready; while true; do sleep 0.1; done",
        ],
    );
    assert_ok(&root.lb(&["start", &polite]));
    eventually("the trap", || {
        stdout(&root.lb(&["logs", &polite])).contains("ready")
    });
    assert_ok(&root.lb(&["kill", &polite, "TERM"]));
    assert_eq!(code(&root.lb(&["wait", &polite])), 3);
    assert!(stdout(&root.lb(&["logs", &polite])).contains("got TERM"));

    // KILL goes through cgroup.kill: a COMMAND that ignores TERM, and a
    // child it put in the background, all die at once.
    let stubborn = unique_name("kill");
    root.create(
        &stubborn,
        &rootfs,
        &[],
        &[
            "sh",
            "-c",
            "trap '' TERM; sleep 1000 & echo ready; sleep 1000",
        ],
    );
    assert_ok(&root.lb(&["start", &stubborn]));
    eventually("the background sleep", || {
        stdout(&root.lb(&["logs", &stubborn])).contains("ready")
    });
    assert_ok(&root.lb(&["kill", &stubborn, "TERM"]));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        root.state(&stubborn)["status"],
        "running",
        "TERM was ignored"
    );
    assert_ok(&root.lb(&["kill", &stubborn, "KILL"]));
    assert_eq!(code(&root.lb(&["wait", &stubborn])), 137);
    assert!(!cgroup_dir(&stubborn).exists());

    // A container that was never started can be stopped too.
    let idle = unique_name("idle");
    root.create(&idle, &rootfs, &[], &["sleep", "1000"]);
    assert_ok(&root.lb(&["kill", &idle]));
    assert_eq!(code(&root.lb(&["wait", &idle])), 143);

    // Stopped containers take no signals.
    assert_ne!(code(&root.lb(&["kill", &idle])), 0);
}

#[test]
fn a_killed_monitor_is_reported_and_cleaned_up() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();
    let name = unique_name("lost");
    root.create(&name, &rootfs, &[], &["sleep", "1000"]);
    assert_ok(&root.lb(&["start", &name]));
    let state = root.state(&name);
    let monitor: u32 = state["monitor_pid"].parse().unwrap();
    let init: u32 = state["init_pid"].parse().unwrap();
    assert!(alive(monitor) && alive(init));

    // kill -9: the monitor gets no chance to write anything down.
    signal(monitor, "-KILL");
    eventually("init to die with its monitor", || !alive(init));
    eventually("the lock to be released", || {
        root.state(&name)["status"] == "stopped"
    });

    let state = root.state(&name);
    assert_eq!(state["monitor_lost"], "true");
    assert_eq!(state["exit_code"], "", "the exit status is unknown");
    let ps = stdout(&root.lb(&["ps"]));
    let row = ps.lines().find(|l| l.starts_with(&name)).unwrap();
    assert!(row.contains("stopped") && row.contains("unknown"), "{row}");
    let wait = root.lb(&["wait", &name]);
    assert_ne!(code(&wait), 0);
    assert!(
        stderr(&wait).contains("without recording"),
        "{}",
        stderr(&wait)
    );

    // The cgroup leaked (nobody was left to remove it), but it is empty:
    // PR_SET_PDEATHSIG took init down, and init's exit took the rest.
    let events = fs::read_to_string(cgroup_dir(&name).join("cgroup.events")).unwrap();
    assert!(events.contains("populated 0"), "{events}");
    assert_ok(&root.lb(&["delete", &name]));
    assert!(
        !cgroup_dir(&name).exists(),
        "delete removes the leaked cgroup"
    );
    assert!(!root.container(&name).exists());
}

#[test]
fn delete_never_reaches_through_mounts_or_symlinks() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();
    let name = unique_name("mnt");
    root.create(&name, &rootfs, &[], &["sleep", "1000"]);

    // Host data, reachable from the container's directory two ways.
    let host = std::env::temp_dir().join(format!("loopbox-hostdata-{}", std::process::id()));
    fs::create_dir_all(&host).unwrap();
    fs::write(host.join("canary"), "keep me").unwrap();
    let dir = root.container(&name);
    std::os::unix::fs::symlink(&host, dir.join("link")).unwrap();
    let mount_point = dir.join("bound");
    fs::create_dir(&mount_point).unwrap();
    let bind = std::process::Command::new("mount")
        .args([
            "--bind",
            host.to_str().unwrap(),
            mount_point.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(bind.success());

    // Refused, and refused before killing anything.
    let refused = root.lb(&["delete", "--force", &name]);
    let umount = || {
        std::process::Command::new("umount")
            .arg(&mount_point)
            .status()
            .unwrap()
    };
    if code(&refused) == 0 {
        umount();
        panic!("delete went through a bind mount");
    }
    assert!(
        stderr(&refused).contains("still mounted below it"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(root.state(&name)["status"], "created");
    assert_eq!(fs::read_to_string(host.join("canary")).unwrap(), "keep me");

    assert!(umount().success());
    assert_ok(&root.lb(&["delete", "--force", &name]));
    assert!(!dir.exists());
    // The symlink itself went, never what it pointed to.
    assert_eq!(fs::read_to_string(host.join("canary")).unwrap(), "keep me");
    fs::remove_dir_all(&host).unwrap();
}

#[test]
fn the_log_is_capped_and_keeps_the_latest_output() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();
    let name = unique_name("log");
    // seq 1 20000 prints 108,894 bytes; the cap is 5000 bytes per file,
    // deliberately not a multiple of the 4 KiB chunks output arrives in.
    root.create(
        &name,
        &rootfs,
        &["--log-max", "5000"],
        &["seq", "1", "20000"],
    );
    assert_ok(&root.lb(&["start", &name]));
    assert_eq!(code(&root.lb(&["wait", &name])), 0);

    let dir = root.container(&name);
    let current = fs::metadata(dir.join("log")).unwrap().len();
    let rotated = fs::metadata(dir.join("log.1")).unwrap().len();
    assert!(current <= 5000, "log is {current} bytes");
    assert_eq!(rotated, 5000, "log.1 is a full file");

    // log.1 then log is exactly the tail of what COMMAND wrote.
    let all: String = (1..=20000).map(|n| format!("{n}\n")).collect();
    let logs = stdout(&root.lb(&["logs", &name]));
    assert_eq!(logs.len() as u64, current + rotated);
    assert!(
        all.ends_with(&logs),
        "the log is not the tail of the output"
    );
}

#[test]
fn mistakes_are_refused_and_leave_nothing_behind() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let root = StateRoot::new();

    // A setup error is reported by create itself, with COMMAND's status.
    let missing = unique_name("missing");
    let out = root.lb(&[
        "create",
        "--name",
        &missing,
        "--rootfs",
        rootfs.path(),
        "--",
        "no-such-command",
    ]);
    assert_eq!(code(&out), 127);
    assert!(
        stderr(&out).contains("command not found"),
        "{}",
        stderr(&out)
    );
    assert!(!root.container(&missing).exists());
    assert!(!cgroup_dir(&missing).exists());

    // Names are unique; a second create does not disturb the first.
    let name = unique_name("dup");
    root.create(&name, &rootfs, &[], &["sleep", "1000"]);
    let dup = root.lb(&[
        "create",
        "--name",
        &name,
        "--rootfs",
        rootfs.path(),
        "--",
        "true",
    ]);
    assert_ne!(code(&dup), 0);
    assert!(stderr(&dup).contains("already exists"), "{}", stderr(&dup));
    assert_eq!(root.state(&name)["status"], "created");

    // Running containers are not deleted without --force.
    assert_ok(&root.lb(&["start", &name]));
    let refused = root.lb(&["delete", &name]);
    assert_ne!(code(&refused), 0);
    assert!(stderr(&refused).contains("--force"), "{}", stderr(&refused));
    assert_eq!(root.state(&name)["status"], "running");
    let init: u32 = root.state(&name)["init_pid"].parse().unwrap();
    assert_ok(&root.lb(&["delete", "--force", &name]));
    assert!(!alive(init));
    assert!(!cgroup_dir(&name).exists());

    for args in [["start", "nobody"], ["wait", "nobody"], ["logs", "nobody"]] {
        let out = root.lb(&args);
        assert_ne!(code(&out), 0);
        assert!(
            stderr(&out).contains("no container named"),
            "{}",
            stderr(&out)
        );
    }

    // The state root is root's alone.
    let mode = fs::metadata(&root.dir).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o700);
    assert!(Path::new(&root.dir).read_dir().unwrap().next().is_none());
}

/// A pid in a state file is never trusted on its own: here the file names
/// an unrelated host process as init, and a lock held by a stand-in makes
/// the "container" look alive. kill must refuse, and the process live on.
/// Same for a cgroup that has the container's name but not its id.
#[test]
fn stale_pids_and_reused_names_are_never_hit() {
    if !can_run() {
        return;
    }
    let root = StateRoot::new();
    assert_ok(&root.lb(&["ps"])); // creates the state root
    let name = unique_name("stale");
    let dir = root.container(&name);
    fs::create_dir(&dir).unwrap();

    let mut victim = std::process::Command::new("sleep")
        .arg("1000")
        .spawn()
        .unwrap();
    let cgroup = cgroup_dir(&name);
    fs::create_dir(&cgroup).unwrap(); // someone else's, same name
    fs::write(
        dir.join("state"),
        format!(
            "status=running\ncommand=sleep 1000\nmonitor_pid=1\ninit_pid={}\ncgroup_id=1\ncgroup_removed=false\ncreated=0\n",
            victim.id()
        ),
    )
    .unwrap();
    let lock = dir.join("monitor.lock");
    fs::write(&lock, "").unwrap();
    let mut holder = std::process::Command::new("flock")
        .args([
            "--exclusive",
            "--no-fork",
            lock.to_str().unwrap(),
            "sleep",
            "1000",
        ])
        .spawn()
        .unwrap();
    eventually("the stand-in to hold the lock", || {
        root.state(&name)["status"] == "running"
    });

    let term = root.lb(&["kill", &name, "TERM"]);
    let kill = root.lb(&["kill", &name, "KILL"]);
    let victim_alive = alive(victim.id());
    holder.kill().unwrap();
    holder.wait().unwrap();
    victim.kill().unwrap();
    victim.wait().unwrap();
    assert!(
        victim_alive,
        "kill signalled a process that is not the container's"
    );
    assert_ne!(code(&term), 0);
    assert!(stderr(&term).contains("no longer"), "{}", stderr(&term));
    assert_ne!(code(&kill), 0);

    // The monitor is "gone" now; delete must leave the other cgroup alone.
    assert_ok(&root.lb(&["delete", &name]));
    let survived = cgroup.is_dir();
    fs::remove_dir(&cgroup).unwrap();
    assert!(
        survived,
        "delete removed a cgroup that was not the container's"
    );
}
