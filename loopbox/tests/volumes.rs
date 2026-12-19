//! `--volume HOST:DIR[:ro]`: a host directory inside the container, for
//! data that must outlive the container (loopkube's StatefulSets).
#![cfg(target_os = "linux")]

mod common;

use common::*;
use std::fs;
use std::path::PathBuf;

/// A host directory for a volume; refuses to delete itself while anything
/// is mounted on it.
struct HostDir {
    dir: PathBuf,
}

impl HostDir {
    fn new() -> HostDir {
        let dir = std::env::temp_dir().join(format!(
            "loopbox-hostdata-{}-vol{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        HostDir { dir }
    }

    fn path(&self) -> &str {
        self.dir.to_str().unwrap()
    }
}

impl Drop for HostDir {
    fn drop(&mut self) {
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        if mounts
            .lines()
            .any(|l| l.split(' ').nth(4) == Some(self.path()))
        {
            panic!("{} is still mounted on the host", self.path());
        }
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// The mount options of `target` as the container sees them.
fn options_inside(root: &Rootfs, extra: &[&str], target: &str) -> String {
    let out = in_box(root, extra, &["cat", "/proc/self/mountinfo"]);
    assert_ok(&out);
    let text = stdout(&out);
    let line = text
        .lines()
        .find(|l| l.split(' ').nth(4) == Some(target))
        .unwrap_or_else(|| panic!("no mount at {target}:\n{text}"));
    line.split(' ').nth(5).unwrap().to_string()
}

#[test]
fn data_goes_both_ways_and_outlives_the_container() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    fs::write(host.dir.join("from-host"), "hello\n").unwrap();
    let vol = format!("{}:/data", host.path());

    let out = in_box(
        &root,
        &["--volume", &vol],
        &[
            "sh",
            "-c",
            "cat /data/from-host && echo written > /data/from-box",
        ],
    );
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello\n");
    assert_eq!(
        fs::read_to_string(host.dir.join("from-box")).unwrap(),
        "written\n"
    );

    // A second container sees what the first left: the volume is the data's
    // home, not the container's.
    let out = in_box(&root, &["--volume", &vol], &["cat", "/data/from-box"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "written\n");

    // The mount point was created inside the rootfs; nothing is mounted on
    // the host side (HostDir's drop checks that too).
    assert!(root.dir.join("data").is_dir());
}

#[test]
fn volumes_are_nosuid_nodev_and_read_only_on_request() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let rw = HostDir::new();
    let ro = HostDir::new();
    fs::write(ro.dir.join("config"), "x=1\n").unwrap();
    let extra = [
        "--volume",
        &format!("{}:/rw", rw.path()),
        "--volume",
        &format!("{}:/etc/app:ro", ro.path()),
    ];
    let rw_opts = options_inside(&root, &extra, "/rw");
    let ro_opts = options_inside(&root, &extra, "/etc/app");
    for (target, opts) in [("/rw", &rw_opts), ("/etc/app", &ro_opts)] {
        let set: Vec<&str> = opts.split(',').collect();
        assert!(
            set.contains(&"nosuid") && set.contains(&"nodev"),
            "{target}: {opts}"
        );
    }
    assert!(rw_opts.split(',').any(|o| o == "rw"), "/rw: {rw_opts}");
    assert!(ro_opts.split(',').any(|o| o == "ro"), "/etc/app: {ro_opts}");

    let out = in_box(
        &root,
        &extra,
        &["sh", "-c", "cat /etc/app/config; echo y > /etc/app/config"],
    );
    assert!(!out.status.success(), "wrote to a read-only volume");
    assert_eq!(stdout(&out), "x=1\n");
    assert_eq!(fs::read_to_string(ro.dir.join("config")).unwrap(), "x=1\n");
}

#[test]
fn a_volume_stays_writable_on_a_read_only_root() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    let out = in_box(
        &root,
        &["--read-only", "--volume", &format!("{}:/data", host.path())],
        &["sh", "-c", "echo ok > /data/f && ! echo no > /bin/f"],
    );
    assert_ok(&out);
    assert_eq!(fs::read_to_string(host.dir.join("f")).unwrap(), "ok\n");
    assert!(!root.dir.join("bin/f").exists());
}

/// A symlink in the image must not decide where a volume lands. Resolved
/// on the host before pivot_root, `/escape -> /etc` would mean the host's
/// /etc; loopbox resolves targets inside the container and refuses any
/// symlink on the way.
#[test]
fn symlinks_in_the_image_cannot_redirect_a_volume() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    let outside = HostDir::new(); // stands for a host directory
    std::os::unix::fs::symlink(outside.path(), root.dir.join("escape")).unwrap();
    std::os::unix::fs::symlink("/tmp", root.dir.join("inside")).unwrap();
    for target in ["/escape", "/escape/sub", "/inside", "/inside/sub"] {
        let out = in_box(
            &root,
            &["--volume", &format!("{}:{target}", host.path())],
            &["true"],
        );
        assert!(
            !out.status.success(),
            "volume at {target} through a symlink"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("symlink"),
            "{target}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        fs::read_dir(&outside.dir).unwrap().next().is_none(),
        "something was created in the directory the symlink points to"
    );
}

#[test]
fn bad_sources_are_refused_before_anything_runs() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    // Spelled differently, but the host's / all the same.
    let slash = host.dir.join("slash");
    std::os::unix::fs::symlink("/", &slash).unwrap();
    for source in [
        host.dir.join("missing").to_str().unwrap().to_string(),
        slash.to_str().unwrap().to_string(),
        "/dev/null".to_string(), // a device, not a regular file
    ] {
        let out = in_box(&root, &["--volume", &format!("{source}:/data")], &["true"]);
        assert!(!out.status.success(), "volume from {source} accepted");
        assert!(String::from_utf8_lossy(&out.stderr).contains("volume source"));
    }
    assert!(
        !root.dir.join("data").exists(),
        "the container started anyway"
    );
}

/// create/start/delete keep the data and leave nothing mounted.
#[test]
fn a_volume_survives_delete() {
    if !can_run() {
        return;
    }
    let rootfs = Rootfs::new();
    let host = HostDir::new();
    let root = StateRoot::new();
    let name = unique_name("vol");
    root.create(
        &name,
        &rootfs,
        &["--volume", &format!("{}:/data", host.path())],
        &["sh", "-c", "echo kept > /data/f"],
    );
    assert_ok(&root.lb(&["start", &name]));
    assert_eq!(root.lb(&["wait", &name]).status.code(), Some(0));
    assert_ok(&root.lb(&["delete", &name]));
    assert_eq!(fs::read_to_string(host.dir.join("f")).unwrap(), "kept\n");
}

/// A regular file as HOST: bound over one file (loopkube's /etc/hosts).
/// The host can rewrite it in place and the container sees the change
/// (same inode); the container cannot write it when it is :ro.
#[test]
fn a_file_volume_binds_one_file() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    let hosts = host.dir.join("hosts");
    fs::write(&hosts, "10.88.0.1 db\n").unwrap();
    let vol = format!("{}:/etc/hosts:ro", hosts.to_str().unwrap());
    let out = in_box(
        &root,
        &["--volume", &vol],
        &["sh", "-c", "cat /etc/hosts; ! echo x > /etc/hosts"],
    );
    assert_ok(&out);
    assert_eq!(stdout(&out), "10.88.0.1 db\n");
    assert_eq!(fs::read_to_string(&hosts).unwrap(), "10.88.0.1 db\n");
    // Created as an empty regular file in the rootfs, nothing more.
    let made = root.dir.join("etc/hosts");
    assert!(made.is_file() && fs::read(&made).unwrap().is_empty());

    // Rewritten in place while a container runs: seen inside.
    let rootfs = Rootfs::new();
    let state = StateRoot::new();
    let name = unique_name("hosts");
    state.create(
        &name,
        &rootfs,
        &["--volume", &vol],
        &[
            "sh",
            "-c",
            "while ! grep -q cache /etc/hosts; do sleep 0.1; done",
        ],
    );
    assert_ok(&state.lb(&["start", &name]));
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&hosts)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"10.88.0.1 db cache\n"))
        .unwrap();
    assert_eq!(state.lb(&["wait", &name]).status.code(), Some(0));
    assert_ok(&state.lb(&["delete", &name]));
}

/// A file volume needs a file to land on: a directory there is refused,
/// and so is a symlink, even to a file inside the image.
#[test]
fn a_file_volume_lands_only_on_a_file() {
    if !can_run() {
        return;
    }
    let root = Rootfs::new();
    let host = HostDir::new();
    let file = host.dir.join("f");
    fs::write(&file, "x").unwrap();
    fs::create_dir_all(root.dir.join("etc/dir")).unwrap();
    fs::write(root.dir.join("etc/real"), "").unwrap();
    std::os::unix::fs::symlink("/etc/real", root.dir.join("etc/link")).unwrap();
    for (target, why) in [
        ("/etc/dir", "not a regular file"),
        ("/etc/link", "symlink"),
        ("/etc/real/x", "not a directory"),
    ] {
        let out = in_box(
            &root,
            &["--volume", &format!("{}:{target}", file.to_str().unwrap())],
            &["true"],
        );
        assert!(!out.status.success(), "file volume at {target}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(why), "{target}: {err}");
    }
    assert_eq!(fs::read_to_string(root.dir.join("etc/real")).unwrap(), "");
}
