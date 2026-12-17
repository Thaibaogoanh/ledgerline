//! A4: images built from a Boxfile, content-addressed, run on overlayfs.
//! Needs root; skipped otherwise (CI runs them with sudo).

mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::Ordering;

/// A throwaway image store and build context.
struct Store {
    dir: PathBuf,
    context: PathBuf,
}

impl Store {
    fn new() -> Store {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("loopbox-images-{}-{n}", std::process::id()));
        let context = base.join("context");
        fs::create_dir_all(context.join("bin")).unwrap();
        fs::create_dir_all(context.join("tmp")).unwrap();
        fs::copy(busybox(), context.join("bin/busybox")).unwrap();
        for applet in APPLETS {
            std::os::unix::fs::symlink("busybox", context.join("bin").join(applet)).unwrap();
        }
        Store {
            dir: base.join("store"),
            context,
        }
    }

    fn lb(&self, args: &[&str]) -> Output {
        let mut all = vec!["--store", self.dir.to_str().unwrap()];
        all.extend_from_slice(args);
        run(&all)
    }

    fn build(&self, tag: &str, boxfile: &str) -> String {
        fs::write(self.context.join("Boxfile"), boxfile).unwrap();
        let out = self.lb(&["build", "-t", tag, self.context.to_str().unwrap()]);
        assert_ok(&out);
        let digest = stdout(&out).trim().to_string();
        assert!(
            digest.starts_with("sha256:") && digest.len() == 71,
            "{digest}"
        );
        digest
    }

    fn manifest(&self, digest: &str) -> String {
        fs::read_to_string(self.blob(digest)).unwrap()
    }

    fn blob(&self, digest: &str) -> PathBuf {
        self.dir.join("blobs/sha256").join(&digest[7..])
    }

    fn layers(&self, digest: &str) -> Vec<String> {
        self.manifest(digest)
            .lines()
            .filter_map(|l| l.strip_prefix("layer "))
            .map(String::from)
            .collect()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let base = self.dir.parent().unwrap();
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let prefix = base.to_str().unwrap();
        if mounts
            .lines()
            .any(|l| l.split(' ').nth(4).is_some_and(|m| m.starts_with(prefix)))
        {
            panic!("{prefix} still has mounts; not deleting it");
        }
        let _ = fs::remove_dir_all(base);
    }
}

const APP: &str = "FROM scratch
COPY bin /bin/
COPY tmp /tmp/
ENV GREETING=hello
ENV WHO=world
WORKDIR /srv/app
ENTRYPOINT [\"sh\", \"-c\", \"echo $GREETING $WHO from $(pwd) as $(id -u)\"]
";

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

#[test]
fn builds_are_reproducible() {
    if !can_run() {
        return;
    }
    let one = Store::new();
    let first = one.build("app", APP);
    assert_eq!(one.build("app", APP), first, "same store, same input");

    // Another store, a different clock and other permission bits that
    // canonical modes erase: still the same digest.
    let two = Store::new();
    let busybox = two.context.join("bin/busybox");
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    fs::File::options()
        .write(true)
        .open(&busybox)
        .unwrap()
        .set_modified(old)
        .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&busybox, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        two.build("app", APP),
        first,
        "mtime and owner-only bits must not matter"
    );

    // One byte of content does matter, and only its own layer changes.
    fs::write(two.context.join("tmp/note"), "x").unwrap();
    let changed = two.build("app", APP);
    assert_ne!(changed, first);
    let (a, b) = (one.layers(&first), two.layers(&changed));
    assert_eq!(a.len(), 3, "bin, tmp and the WORKDIR layer");
    assert_eq!(a[0], b[0], "the bin layer is shared");
    assert_ne!(a[1], b[1]);
}

#[test]
fn runs_an_image_with_its_settings_on_a_private_layer() {
    if !can_run() {
        return;
    }
    let store = Store::new();
    store.build("app", APP);

    // No COMMAND: the ENTRYPOINT, ENV and WORKDIR of the image.
    let out = store.lb(&["run", "--image", "app"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello world from /srv/app as 0\n");

    // --env, --user, --cwd and COMMAND win over the image.
    let out = store.lb(&[
        "run",
        "--image",
        "app",
        "--env",
        "WHO=you",
        "--user",
        "1000",
        "--cwd",
        "/tmp",
        "--",
        "sh",
        "-c",
        "echo $GREETING $WHO $(pwd) $(id -u)",
    ]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello you /tmp 1000\n");

    // The image's USER applies, and --user still wins over it.
    store.build("app-user", &format!("{APP}USER 1000:1000\n"));
    let out = store.lb(&["run", "--image", "app-user"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello world from /srv/app as 1000\n");
    let out = store.lb(&["run", "--image", "app-user", "--user", "0"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "hello world from /srv/app as 0\n");

    // Writes land in the container's own upper layer: the shared layer
    // is untouched and the next container starts clean.
    let out = store.lb(&[
        "run",
        "--image",
        "app",
        "--",
        "sh",
        "-c",
        "echo scribble > /bin/note && cat /bin/note",
    ]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "scribble\n");
    for layer in fs::read_dir(store.dir.join("layers")).unwrap() {
        assert!(
            !layer.unwrap().path().join("bin/note").exists(),
            "a shared layer was written"
        );
    }
    let out = store.lb(&["run", "--image", "app", "--", "cat", "/bin/note"]);
    assert_ne!(code(&out), 0, "the previous container's write is visible");

    // The run directory with upper/work/merged is gone afterwards.
    let left: Vec<_> = fs::read_dir(store.dir.join("run")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");

    let images = stdout(&store.lb(&["images"]));
    assert!(images.starts_with("app "), "{images}");
}

#[test]
fn a_flipped_bit_is_refused() {
    if !can_run() {
        return;
    }
    let store = Store::new();
    let digest = store.build("app", APP);
    let layer = store.layers(&digest)[1].clone();
    // Run once first, so the layer is already unpacked: the blob must be
    // checked on every use, not only when it is first unpacked.
    assert_ok(&store.lb(&["run", "--image", "app"]));

    // A layer whose bytes no longer match its digest.
    let path = store.blob(&layer);
    let mut bytes = fs::read(&path).unwrap();
    let original = bytes.clone();
    bytes[600] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let out = store.lb(&["run", "--image", "app"]);
    assert_eq!(code(&out), 125);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains(&layer) && err.contains("corrupt"), "{err}");
    fs::write(&path, &original).unwrap();
    assert_ok(&store.lb(&["run", "--image", "app"]));

    // A manifest edited to point elsewhere (say, at another image's
    // layers) no longer hashes to the digest its tag names.
    let manifest = store.blob(&digest);
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace("GREETING=hello", "GREETING=HELLO")).unwrap();
    let edited = fs::read_to_string(&manifest).unwrap();
    assert_ne!(edited, text);
    let out = store.lb(&["run", "--image", "app"]);
    assert_eq!(code(&out), 125);
    fs::write(&manifest, text).unwrap();
}

/// A ustar archive written by hand, so the test can make the archives
/// loopbox itself would never write.
fn ustar(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(name, typeflag, link, data) in entries {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        let field = |h: &mut [u8; 512], at: usize, len: usize, v: u64| {
            let text = format!("{v:0w$o}", w = len - 1);
            h[at..at + len - 1].copy_from_slice(text.as_bytes());
        };
        field(&mut h, 100, 8, 0o755); // busybox must stay executable
        field(&mut h, 108, 8, 0);
        field(&mut h, 116, 8, 0);
        field(&mut h, 124, 12, data.len() as u64);
        field(&mut h, 136, 12, 0);
        h[156] = typeflag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

#[test]
fn hostile_archives_are_refused_at_import() {
    if !can_run() {
        return;
    }
    let store = Store::new();
    let host = std::env::temp_dir().join(format!("loopbox-hostdata-{}-img", std::process::id()));
    fs::create_dir_all(&host).unwrap();
    let host_str = host.to_str().unwrap().to_string();
    let tar = |name: &str, bytes: Vec<u8>| -> PathBuf {
        let path = store.context.join(name);
        fs::write(&path, bytes).unwrap();
        path
    };
    let cases: Vec<(&str, PathBuf, &str)> = vec![
        (
            "a symlink, then a file written through it",
            tar(
                "through.tar",
                ustar(&[
                    ("evil", b'2', &host_str, b""),
                    ("evil/pwned", b'0', "", b"owned"),
                ]),
            ),
            "not a directory",
        ),
        (
            "a path climbing out with ..",
            tar("dotdot.tar", ustar(&[("../../pwned", b'0', "", b"owned")])),
            "'..'",
        ),
        (
            "an absolute path",
            tar(
                "absolute.tar",
                ustar(&[(&format!("{host_str}/pwned"), b'0', "", b"owned")]),
            ),
            "absolute",
        ),
        (
            "a device node",
            tar("device.tar", ustar(&[("mem", b'3', "", b"")])),
            "only files, directories and symlinks",
        ),
        (
            "a hard link to a host file",
            tar(
                "hardlink.tar",
                ustar(&[("passwd", b'1', "/etc/passwd", b"")]),
            ),
            "only files, directories and symlinks",
        ),
    ];
    for (what, path, why) in &cases {
        let out = store.lb(&["import", "-t", "evil", path.to_str().unwrap()]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_ne!(code(&out), 0, "{what} was imported");
        assert!(err.contains(why), "{what}: {err}");
    }
    let wrote: Vec<_> = fs::read_dir(&host).unwrap().collect();
    assert!(
        wrote.is_empty(),
        "something was written on the host: {wrote:?}"
    );
    assert!(
        stdout(&store.lb(&["images"])).is_empty(),
        "no tag for a refused import"
    );
    fs::remove_dir_all(&host).unwrap();

    // A well-formed archive imports and runs.
    let busybox = fs::read(busybox()).unwrap();
    let good = tar(
        "good.tar",
        ustar(&[
            ("bin", b'5', "", b""),
            ("bin/busybox", b'0', "", &busybox),
            ("bin/sh", b'2', "busybox", b""),
            ("bin/echo", b'2', "busybox", b""),
        ]),
    );
    assert_ok(&store.lb(&["import", "-t", "base", good.to_str().unwrap()]));
    let out = store.lb(&["run", "--image", "base", "--", "echo", "imported"]);
    assert_ok(&out);
    assert_eq!(stdout(&out), "imported\n");
}

#[test]
fn create_runs_an_image_and_delete_removes_its_layer() {
    if !can_run() {
        return;
    }
    let store = Store::new();
    store.build("app", APP);
    let root = std::env::temp_dir().join(format!(
        "loopbox-state-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let name = unique_name("img");
    let lb = |args: &[&str]| {
        let mut all = vec!["--root", root.to_str().unwrap()];
        all.extend_from_slice(args);
        store.lb(&all)
    };
    assert_ok(&lb(&["create", "--name", &name, "--image", "app"]));
    assert_ok(&lb(&["start", &name]));
    assert_eq!(code(&lb(&["wait", &name])), 0);
    assert_eq!(
        stdout(&lb(&["logs", &name])),
        "hello world from /srv/app as 0\n"
    );
    let dir = root.join(&name);
    assert!(
        dir.join("upper").is_dir(),
        "the writable layer lives with the container"
    );
    assert_ok(&lb(&["delete", &name]));
    assert!(!dir.exists());

    // exec gets the image's ENV and WORKDIR, and the same defaults as
    // COMMAND (PATH, HOME, HOSTNAME), not just the --env flags.
    let long = unique_name("img-exec");
    assert_ok(&lb(&[
        "create", "--name", &long, "--image", "app", "--", "sleep", "1000",
    ]));
    assert_ok(&lb(&["start", &long]));
    let out = lb(&[
        "exec",
        &long,
        "--",
        "sh",
        "-c",
        "echo $GREETING $WHO from $(pwd) home=$HOME host=$HOSTNAME path=${PATH:+set}",
    ]);
    assert_ok(&lb(&["delete", "--force", &long]));
    assert_ok(&out);
    assert_eq!(
        stdout(&out),
        "hello world from /srv/app home=/root host=loopbox path=set\n"
    );
    let _ = fs::remove_dir(Path::new(&root));
}
