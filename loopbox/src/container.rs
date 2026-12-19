//! `loopbox run`: three processes.
//!
//! ```text
//! loopbox (host)            create the cgroup, unshare(PID only), fork,
//!  │                        then supervise; stays in the host's namespaces
//!  └─ init  (PID 1 inside)  join the cgroup, unshare(mount, UTS, IPC, net,
//!                           cgroup), mounts, pivot_root, hostname, lo; fork, then
//!                           reap every child and forward signals
//!      └─ workload (PID 2)  reset signals, chdir, execve(COMMAND)
//! ```
//!
//! Why an init at all: inside a PID namespace, PID 1 inherits every orphan
//! and must reap it, or zombies pile up; and the kernel drops signals sent to
//! PID 1 unless it handles them, so a plain program as PID 1 often ignores
//! SIGTERM. Both are classic container bugs (tini and `docker --init` exist
//! for them).
//!
//! Signals: the supervisor and init block the forwarded signals and take them
//! with sigwaitinfo, so there is no async handler to get wrong. A signal is
//! forwarded only if a process sent it (`si_code != SI_KERNEL`): Ctrl-C at a
//! terminal already reaches every process in the foreground group, the
//! workload included, and forwarding it as well would deliver it twice.

use crate::cgroup::Cgroup;
use crate::cli::{Net, RunSpec, Security};
use crate::image::{Images, Overlay};
use crate::network::Attachment;
use crate::seccomp;
use crate::sys::{self, Fd, Fork, Pid};
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Setup failed before COMMAND could start (Docker uses 125 the same way).
pub const EXIT_SETUP: i32 = 125;
pub const EXIT_CANNOT_EXEC: i32 = 126;
pub const EXIT_NOT_FOUND: i32 = 127;

/// Sent on the error pipe by a detached workload that is set up and now
/// waits for `loopbox start`. An error message never starts with it.
pub const READY: u8 = 0x06; // ASCII ACK

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const FORWARDED: [i32; 7] = [
    sys::SIGHUP,
    sys::SIGINT,
    sys::SIGQUIT,
    sys::SIGUSR1,
    sys::SIGUSR2,
    sys::SIGTERM,
    sys::SIGWINCH,
];

const CAP_KILL: u32 = 5;

/// Hidden behind /dev/null (files) or an empty read-only tmpfs (directories):
/// kernel memory, other users' keys, timers and hardware details. The list
/// follows runc's default masked paths.
const PROC_MASKED: [&str; 9] = [
    "/proc/kcore",
    "/proc/keys",
    "/proc/timer_list",
    "/proc/sched_debug",
    "/proc/latency_stats",
    "/proc/timer_stats",
    "/proc/acpi",
    "/proc/scsi",
    "/proc/asound",
];

/// Made read-only. These are the host kernel's knobs, not the container's:
/// a write to /proc/sysrq-trigger can reboot the host, and it needs no
/// capability, only write permission on the file, which uid 0 has.
const PROC_READ_ONLY: [&str; 5] = [
    "/proc/sys",
    "/proc/sysrq-trigger",
    "/proc/irq",
    "/proc/bus",
    "/proc/fs",
];

/// Device nodes bind-mounted from the host into the container's /dev.
const DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

/// Runs the container and returns the exit status for loopbox itself.
pub fn run(spec: &RunSpec) -> i32 {
    match start(spec) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("loopbox: {err}");
            EXIT_SETUP
        }
    }
}

fn start(spec: &RunSpec) -> io::Result<i32> {
    require_root()?;
    let name = spec
        .name
        .clone()
        .unwrap_or_else(|| format!("box-{}", std::process::id()));
    // An image gets a private writable layer; for `run` it lives in the
    // store and goes when the container does.
    let scratch = match &spec.image {
        None => None,
        Some(_) => {
            let dir = Images::open(&spec.store)?.run_dir().join(&name);
            std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700)
                .create(&dir)
                .map_err(|e| annotate(e, &dir.display().to_string()))?;
            Some(dir)
        }
    };
    let result = start_prepared(spec, &name, scratch.as_deref());
    if let Some(dir) = &scratch {
        // The overlay was mounted in the container's mount namespace only,
        // which died with it: the host sees plain directories here.
        if let Err(err) = crate::lifecycle::remove_tree_safely(dir) {
            eprintln!(
                "loopbox: warning: could not remove {}: {err}",
                dir.display()
            );
        }
    }
    result
}

fn start_prepared(spec: &RunSpec, name: &str, scratch: Option<&Path>) -> io::Result<i32> {
    let prepared = prepare(spec, scratch.unwrap_or(Path::new("/nonexistent")))?;
    let spec = &prepared.spec;
    let cgroup = Cgroup::create(name, &spec.limits).map_err(|e| annotate(e, "cgroup"))?;
    let result = match spec.net {
        Net::Bridge => match crate::network::attach(name, &spec.publish) {
            Ok(mut attachment) => {
                let result = launch(
                    spec,
                    &prepared.rootfs,
                    prepared.overlay.as_ref(),
                    Some(&attachment),
                    &cgroup,
                );
                attachment.release();
                result
            }
            Err(err) => Err(annotate(err, "network")),
        },
        _ => launch(
            spec,
            &prepared.rootfs,
            prepared.overlay.as_ref(),
            None,
            &cgroup,
        ),
    };
    // Only the supervisor gets here: init and the workload never return.
    let oom_kills = cgroup.oom_kills();
    if oom_kills > 0 {
        eprintln!("loopbox: {}", oom_message(name, spec));
    }
    if let Err(err) = cgroup.destroy() {
        eprintln!("loopbox: warning: could not remove cgroup: {err}");
    }
    result
}

pub fn oom_message(name: &str, spec: &RunSpec) -> String {
    format!(
        "container {name} was killed: out of memory (memory.max = {} bytes)",
        spec.limits.memory_bytes.unwrap_or(0)
    )
}

pub fn require_root() -> io::Result<()> {
    if sys::is_root() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "must run as root: creating namespaces and mounts needs CAP_SYS_ADMIN",
        ))
    }
}

/// What a container will actually run: the spec with the image's
/// settings filled in, and where its root comes from.
pub struct Prepared {
    pub spec: RunSpec,
    pub rootfs: PathBuf,
    pub overlay: Option<Overlay>,
}

/// Resolves the rootfs, or the image (verifying every digest, unpacking
/// layers on first use, and creating the overlay dirs in `scratch`).
/// The image's ENV comes first, so --env overrides it; its USER, WORKDIR
/// and ENTRYPOINT apply unless --user, --cwd or COMMAND were given.
pub fn prepare(spec: &RunSpec, scratch: &Path) -> io::Result<Prepared> {
    require_root()?;
    let mut effective = spec.clone();
    for volume in &mut effective.volumes {
        volume.host = check_volume_source(&volume.host)?;
    }
    let Some(image) = &spec.image else {
        let rootfs = check_rootfs(spec.rootfs.as_deref().expect("parse_run: rootfs or image"))?;
        return Ok(Prepared {
            spec: effective,
            rootfs,
            overlay: None,
        });
    };
    let bad = |msg: String| io::Error::new(io::ErrorKind::InvalidData, msg);
    let images = Images::open(&spec.store)?;
    let (_, manifest) = images.resolve(image)?;
    if effective.argv.is_empty() {
        effective.argv = manifest.entrypoint.clone();
        if effective.argv.is_empty() {
            return Err(bad(format!(
                "image {image} has no ENTRYPOINT; give a COMMAND"
            )));
        }
    }
    effective.env = manifest.env.iter().chain(&spec.env).cloned().collect();
    if !spec.user_given && !manifest.user.is_empty() {
        (effective.security.uid, effective.security.gid) =
            crate::cli::parse_user(&manifest.user).map_err(bad)?;
    }
    if !spec.cwd_given && !manifest.workdir.is_empty() {
        effective.cwd = manifest.workdir.clone();
    }
    // The manifest was hash-checked, but checked bytes can still be odd:
    // nothing may reach execve with a NUL in it.
    let has_nul = effective
        .argv
        .iter()
        .chain(&effective.env)
        .chain([&effective.cwd])
        .any(|s| s.contains('\0'));
    if has_nul {
        return Err(bad(format!("image {image} has a NUL byte in its settings")));
    }
    let overlay = images.overlay(&manifest, scratch)?;
    Ok(Prepared {
        spec: effective,
        rootfs: overlay.merged.clone(),
        overlay: Some(overlay),
    })
}

/// A volume's host side: an existing directory other than the host's /,
/// or a regular file (loopkube's /etc/hosts). Never a device, socket or
/// FIFO: those would bring host objects in under another name.
fn check_volume_source(path: &Path) -> io::Result<PathBuf> {
    let what = format!("volume source {}", path.display());
    let source = fs::canonicalize(path).map_err(|e| annotate(e, &what))?;
    let meta = fs::metadata(&source).map_err(|e| annotate(e, &what))?;
    if !(meta.is_dir() || meta.is_file()) || source == Path::new("/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} must be a directory other than / or a regular file"),
        ));
    }
    Ok(source)
}

/// Resolves a plain rootfs directory.
fn check_rootfs(path: &Path) -> io::Result<PathBuf> {
    let rootfs =
        fs::canonicalize(path).map_err(|e| annotate(e, &format!("rootfs {}", path.display())))?;
    if !rootfs.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("rootfs {} is not a directory", rootfs.display()),
        ));
    }
    if rootfs == Path::new("/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "rootfs cannot be the host's /",
        ));
    }
    Ok(rootfs)
}

/// Foreground `loopbox run`: stdio stays the caller's, setup errors are
/// printed, and loopbox exits with the container.
fn launch(
    spec: &RunSpec,
    rootfs: &Path,
    overlay: Option<&Overlay>,
    network: Option<&Attachment>,
    cgroup: &Cgroup,
) -> io::Result<i32> {
    let set = block_forwarded()?;
    let (errors_read, errors_write) = sys::pipe()?;
    let init_pid = spawn_init(spec, rootfs, overlay, network, cgroup, errors_write, None)?;
    // EOF arrives once COMMAND has been exec'd (the pipe is close-on-exec)
    // or setup failed and wrote why.
    let message = sys::read_to_end(&errors_read);
    if !message.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&message));
    }
    supervise(init_pid, &set)
}

/// Blocks the signals a supervisor forwards (and SIGCHLD) and returns the
/// set to wait on. Blocked before fork, so no signal can slip through
/// before init is ready to take it; init inherits the mask, the workload
/// clears it.
pub fn block_forwarded() -> io::Result<sys::SigSet> {
    let mut signals: Vec<i32> = FORWARDED.to_vec();
    signals.push(sys::SIGCHLD);
    let set = sys::signal_set(&signals);
    sys::block_signals(&set)?;
    Ok(set)
}

/// Forks init, PID 1 of a new PID namespace, and returns its pid (as the
/// host sees it). Setup errors arrive on `errors`. With `exec_fifo`, the
/// workload stops right before execve until `loopbox start` opens the FIFO.
pub fn spawn_init(
    spec: &RunSpec,
    rootfs: &Path,
    overlay: Option<&Overlay>,
    network: Option<&Attachment>,
    cgroup: &Cgroup,
    errors_write: Fd,
    exec_fifo: Option<&Fd>,
) -> io::Result<Pid> {
    // Only the PID namespace is unshared here: it applies to the next child
    // (which becomes its PID 1), never to the caller. Every other namespace
    // would apply to the supervisor itself, and init's pivot_root would
    // then swap the supervisor's root too, leaving it unable to reach the
    // host's /sys/fs/cgroup. init creates those in itself instead.
    sys::unshare_namespaces(sys::CLONE_NEWPID).map_err(|e| annotate(e, "unshare"))?;

    match sys::fork_process().map_err(|e| annotate(e, "fork"))? {
        Fork::Child => init(
            spec,
            rootfs,
            overlay,
            network,
            cgroup,
            errors_write,
            exec_fifo,
        ),
        Fork::Parent(init_pid) => Ok(init_pid),
    }
}

/// The host-side process: forward signals to init, return its exit status.
pub fn supervise(init_pid: Pid, set: &sys::SigSet) -> io::Result<i32> {
    loop {
        let (sig, code) = sys::wait_signal(set)?;
        if sig == sys::SIGCHLD {
            if let Some((_, status)) = sys::try_wait(init_pid)? {
                return Ok(sys::exit_code(status));
            }
        } else if code != sys::SI_KERNEL {
            // init may already be gone; its SIGCHLD is then on the way.
            let _ = sys::send_signal(init_pid, sig);
        }
    }
}

/// PID 1 inside the container. Never returns.
fn init(
    spec: &RunSpec,
    rootfs: &Path,
    overlay: Option<&Overlay>,
    network: Option<&Attachment>,
    cgroup: &Cgroup,
    errors: Fd,
    exec_fifo: Option<&Fd>,
) -> ! {
    // If the supervisor dies (even by SIGKILL), take the container down
    // with it instead of leaving it running unsupervised. The kernel allows
    // this SIGKILL into PID 1 because it comes from an ancestor namespace.
    if let Err(err) = sys::die_with_parent(sys::SIGKILL) {
        fail(
            &errors,
            EXIT_SETUP,
            &format!("prctl(PR_SET_PDEATHSIG): {err}"),
        );
    }
    // Into the container's cgroup before forking anything, so every
    // process of the container is under its limits from the start. Then a
    // cgroup namespace: inside, /proc/self/cgroup shows "/" and the host's
    // cgroup layout stays hidden.
    if let Err(err) = cgroup.join() {
        fail(&errors, EXIT_SETUP, &format!("join cgroup: {err}"));
    }
    let mut flags = sys::CLONE_NEWCGROUP | sys::CLONE_NEWNS | sys::CLONE_NEWUTS | sys::CLONE_NEWIPC;
    if spec.net != Net::Host {
        flags |= sys::CLONE_NEWNET;
    }
    // A netlink socket opened now stays in the host's network namespace
    // after the unshare: init uses it to pull its veth end across.
    let host_side = match network.map(crate::network::before_unshare) {
        None => None,
        Some(Ok(side)) => Some(side),
        Some(Err(err)) => fail(&errors, EXIT_SETUP, &format!("network: {err}")),
    };
    if let Err(err) = sys::unshare_namespaces(flags) {
        fail(&errors, EXIT_SETUP, &format!("unshare: {err}"));
    }
    if let Some(side) = host_side {
        if let Err(err) = crate::network::after_unshare(side) {
            fail(&errors, EXIT_SETUP, &format!("network: {err}"));
        }
    }
    if let Err(err) = setup(spec, rootfs, overlay) {
        fail(&errors, EXIT_SETUP, &err.to_string());
    }
    let workload = match sys::fork_process() {
        Ok(Fork::Child) => workload(spec, errors, exec_fifo),
        Ok(Fork::Parent(pid)) => pid,
        Err(err) => fail(&errors, EXIT_SETUP, &format!("fork: {err}")),
    };
    // init only reaps and forwards signals from here on. It keeps CAP_KILL
    // (to signal a workload running as another user) and nothing else, and
    // can never regain more, so a compromised workload finds no privileged
    // process to take over inside the container.
    if let Err(err) = confine_init() {
        let _ = sys::send_signal(workload, sys::SIGKILL);
        fail(
            &errors,
            EXIT_SETUP,
            &format!("drop init's privileges: {err}"),
        );
    }
    drop(errors);

    let mut set_signals: Vec<i32> = FORWARDED.to_vec();
    set_signals.push(sys::SIGCHLD);
    let set = sys::signal_set(&set_signals);
    loop {
        let (sig, code) = match sys::wait_signal(&set) {
            Ok(got) => got,
            Err(_) => sys::exit_now(EXIT_SETUP),
        };
        if sig == sys::SIGCHLD {
            // SIGCHLD does not queue: one delivery may stand for many exits,
            // so reap until nothing is left.
            let mut workload_status = None;
            while let Ok(Some((pid, status))) = sys::try_wait(-1) {
                if pid == workload {
                    workload_status = Some(status);
                }
            }
            if let Some(status) = workload_status {
                // Leaving PID 1 makes the kernel SIGKILL whatever is left in
                // the namespace: the container stops when its command does.
                sys::exit_now(sys::exit_code(status));
            }
        } else if code != sys::SI_KERNEL {
            let _ = sys::send_signal(workload, sig);
        }
    }
}

/// Builds the container's view of the world, in init's new namespaces.
fn setup(spec: &RunSpec, rootfs: &Path, overlay: Option<&Overlay>) -> io::Result<()> {
    // Nothing mounted from here on may propagate back to the host.
    sys::mount_fs(
        None,
        Path::new("/"),
        None,
        sys::MS_REC | sys::MS_PRIVATE,
        None,
    )
    .map_err(|e| annotate(e, "make / private"))?;
    if let Some(overlay) = overlay {
        // Mounted here, in the container's own mount namespace: the host
        // never sees it, and it disappears when the container does.
        let options = overlay.options()?;
        sys::mount_fs(
            Some("overlay"),
            &overlay.merged,
            Some("overlay"),
            0,
            Some(&options),
        )
        .map_err(|e| annotate(e, "mount overlayfs"))?;
    }
    // pivot_root needs the new root to be a mount point.
    sys::bind_mount(rootfs, rootfs, sys::MS_REC).map_err(|e| annotate(e, "bind rootfs"))?;

    let proc_dir = rootfs.join("proc");
    fs::create_dir_all(&proc_dir).map_err(|e| annotate(e, "mkdir /proc"))?;
    // A fresh procfs: mounted from inside the new PID namespace, it shows
    // only the container's processes.
    sys::mount_fs(
        Some("proc"),
        &proc_dir,
        Some("proc"),
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        None,
    )
    .map_err(|e| annotate(e, "mount /proc"))?;

    setup_dev(&rootfs.join("dev")).map_err(|e| annotate(e, "set up /dev"))?;
    for volume in &spec.volumes {
        mount_volume(rootfs, volume)
            .map_err(|e| annotate(e, &format!("volume {}", volume.target)))?;
    }
    enter_root(rootfs).map_err(|e| annotate(e, "pivot_root"))?;
    protect_proc().map_err(|e| annotate(e, "protect /proc"))?;
    if spec.security.read_only {
        make_root_read_only().map_err(|e| annotate(e, "read-only root"))?;
    }

    sys::set_hostname(&spec.hostname).map_err(|e| annotate(e, "sethostname"))?;
    if spec.net == Net::None {
        sys::interface_up("lo").map_err(|e| annotate(e, "bring lo up"))?;
    }
    Ok(())
}

/// Mounts one volume under the new root, before pivot_root.
///
/// The target is resolved one component at a time below `rootfs`, and any
/// symlink on the way is refused: a symlink in the image such as
/// `/data -> /etc` would otherwise make `rootfs/data` mean the host's
/// /etc, and the mount (or the directories created for it) would land on
/// the host's tree (runc's CVE-2021-30465 is this class of bug). Nothing
/// in the container runs yet, so no component can be swapped between the
/// check and the mount.
///
/// A file volume is bound over a regular file: the last component must be
/// one, or is created empty. Every component before it is a directory.
fn mount_volume(rootfs: &Path, volume: &crate::cli::Volume) -> io::Result<()> {
    let symlink = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path is, or passes through, a symlink",
        )
    };
    let not = |target: &Path, what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a {what}", target.display()),
        )
    };
    let file = fs::metadata(&volume.host)?.is_file();
    let components: Vec<&str> = volume.target.split('/').filter(|c| !c.is_empty()).collect();
    let mut target = rootfs.to_path_buf();
    for (i, component) in components.iter().enumerate() {
        target.push(component);
        let last_file = file && i + 1 == components.len();
        match fs::symlink_metadata(&target) {
            Ok(m) if m.file_type().is_symlink() => return Err(symlink()),
            Ok(m) if last_file && !m.is_file() => return Err(not(&target, "regular file")),
            Ok(m) if !last_file && !m.is_dir() => return Err(not(&target, "directory")),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound && last_file => {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&target)?,
            Err(e) => return Err(e),
        }
    }
    sys::bind_mount(&volume.host, &target, 0)?;
    // A bind remount must keep the flags the kernel locked on the source
    // mount (nodev, noexec...), so they are read back first.
    let mut flags = sys::mount_flags(&target)? | sys::MS_NOSUID | sys::MS_NODEV;
    if volume.read_only {
        flags |= sys::MS_RDONLY;
    }
    sys::mount_fs(
        None,
        &target,
        None,
        sys::MS_BIND | sys::MS_REMOUNT | flags,
        None,
    )
}

/// A tmpfs /dev with only a few harmless devices, never the host's /dev.
fn setup_dev(dev: &Path) -> io::Result<()> {
    fs::create_dir_all(dev)?;
    sys::mount_fs(
        Some("tmpfs"),
        dev,
        Some("tmpfs"),
        sys::MS_NOSUID | sys::MS_STRICTATIME,
        Some("mode=755,size=65536k"),
    )?;
    for name in DEVICES {
        let target = dev.join(name);
        fs::File::create(&target)?;
        sys::bind_mount(&Path::new("/dev").join(name), &target, 0)
            .map_err(|e| annotate(e, &format!("bind /dev/{name}")))?;
    }
    for (link, to) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        std::os::unix::fs::symlink(to, dev.join(link))?;
    }
    let shm = dev.join("shm");
    fs::create_dir(&shm)?;
    sys::mount_fs(
        Some("shm"),
        &shm,
        Some("tmpfs"),
        sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
        Some("mode=1777,size=65536k"),
    )
}

fn protect_proc() -> io::Result<()> {
    for path in PROC_MASKED.iter().map(Path::new) {
        let Ok(meta) = fs::metadata(path) else {
            continue; // not on this kernel
        };
        if meta.is_dir() {
            sys::mount_fs(
                Some("tmpfs"),
                path,
                Some("tmpfs"),
                sys::MS_RDONLY | sys::MS_NOSUID | sys::MS_NODEV | sys::MS_NOEXEC,
                None,
            )
        } else {
            sys::bind_mount(Path::new("/dev/null"), path, 0)
        }
        .map_err(|e| annotate(e, &format!("mask {}", path.display())))?;
    }
    for path in PROC_READ_ONLY.iter().map(Path::new) {
        if !path.exists() {
            continue;
        }
        // Bind the path onto itself to get a mount of its own, then make
        // that mount read-only.
        sys::bind_mount(path, path, sys::MS_REC)
            .and_then(|()| remount_read_only(path))
            .map_err(|e| annotate(e, &format!("read-only {}", path.display())))?;
    }
    Ok(())
}

fn remount_read_only(path: &Path) -> io::Result<()> {
    let keep = sys::mount_flags(path)?;
    sys::mount_fs(
        None,
        path,
        None,
        sys::MS_BIND | sys::MS_REMOUNT | sys::MS_RDONLY | keep,
        None,
    )
}

/// `--read-only`: / cannot be written; /tmp (if the image has one) is a
/// fresh tmpfs, gone when the container stops.
fn make_root_read_only() -> io::Result<()> {
    remount_read_only(Path::new("/"))?;
    let tmp = Path::new("/tmp");
    if tmp.is_dir() {
        sys::mount_fs(
            Some("tmpfs"),
            tmp,
            Some("tmpfs"),
            sys::MS_NOSUID | sys::MS_NODEV,
            Some("mode=1777,size=65536k"),
        )?;
    }
    Ok(())
}

/// The highest capability number this kernel knows.
fn last_cap() -> u32 {
    fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(40)
}

fn confine_init() -> io::Result<()> {
    sys::set_no_new_privs()?;
    for cap in (0..=last_cap()).filter(|&c| c != CAP_KILL) {
        sys::drop_bounding(cap)?;
    }
    sys::set_caps(1 << CAP_KILL, 1 << CAP_KILL, 0)
}

/// The workload's privileges, in the only order that works:
/// 1. no_new_privs: nothing exec'd later can gain privileges;
/// 2. the bounding set, which needs CAP_SETPCAP, so while we are still root;
/// 3. groups, gid, then uid (setgroups and setgid need CAP_SETGID, which a
///    non-root uid no longer has), with keep-caps so the permitted set
///    survives the uid change;
/// 4. exactly the kept capabilities in every set, and in the ambient set,
///    the one that survives execve for a non-root user.
fn drop_privileges(security: &Security) -> io::Result<()> {
    sys::set_no_new_privs().map_err(|e| annotate(e, "no_new_privs"))?;
    for cap in (0..=last_cap()).filter(|c| !security.caps.contains(c)) {
        sys::drop_bounding(cap).map_err(|e| annotate(e, "drop bounding set"))?;
    }
    sys::set_keep_caps(true).map_err(|e| annotate(e, "keep caps"))?;
    sys::become_user(security.uid, security.gid)
        .map_err(|e| annotate(e, &format!("become {}:{}", security.uid, security.gid)))?;
    sys::set_keep_caps(false).map_err(|e| annotate(e, "keep caps"))?;
    let mask = security.caps.iter().fold(0u64, |m, &c| m | 1 << c);
    sys::set_caps(mask, mask, mask).map_err(|e| annotate(e, "capset"))?;
    sys::set_ambient(&security.caps).map_err(|e| annotate(e, "ambient caps"))
}

/// Makes `rootfs` the root and detaches the old one entirely.
///
/// `pivot_root(".", ".")` stacks the old root on top of the new one at the
/// same place, so no `put_old` directory has to be created inside the image;
/// the old root is then reached through a descriptor and lazily unmounted.
/// This is the sequence runc uses. Unlike chroot, which only changes how
/// paths resolve and is escapable by a root process, the old root is no
/// longer mounted anywhere in this namespace afterwards.
fn enter_root(rootfs: &Path) -> io::Result<()> {
    let old_root = sys::open_dir(Path::new("/"))?;
    let new_root = sys::open_dir(rootfs)?;
    sys::change_dir_fd(&new_root)?;
    sys::pivot_root(Path::new("."), Path::new("."))?;
    sys::change_dir_fd(&old_root)?;
    // Already private; slave as well so the unmount cannot propagate.
    sys::mount_fs(
        None,
        Path::new("."),
        None,
        sys::MS_SLAVE | sys::MS_REC,
        None,
    )?;
    sys::unmount(Path::new("."), sys::MNT_DETACH)?;
    sys::change_dir(Path::new("/"))
}

/// The workload: becomes COMMAND. Never returns.
fn workload(spec: &RunSpec, errors: Fd, exec_fifo: Option<&Fd>) -> ! {
    let errors = &errors;
    if let Err(err) = sys::reset_signals() {
        fail(errors, EXIT_SETUP, &format!("reset signals: {err}"));
    }
    // Before chdir and the PATH lookup, so both see what the user sees.
    if let Err(err) = drop_privileges(&spec.security) {
        fail(errors, EXIT_SETUP, &err.to_string());
    }
    if let Err(err) = sys::change_dir(Path::new(&spec.cwd)) {
        fail(errors, EXIT_SETUP, &format!("cwd {}: {err}", spec.cwd));
    }
    let env = environment(spec);
    let path_var = env
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    let program = &spec.argv[0];
    let Some(path) = find_program(program, path_var) else {
        fail(
            errors,
            EXIT_NOT_FOUND,
            &format!("{program}: command not found in the container"),
        );
    };
    let to_c = |s: &String| CString::new(s.as_bytes()).expect("validated: no NUL");
    let argv: Vec<CString> = spec.argv.iter().map(to_c).collect();
    let envp: Vec<CString> = env.iter().map(to_c).collect();
    if let Some(fifo) = exec_fifo {
        wait_for_start(errors, fifo);
    }
    // Last, right before exec: the filter then guards COMMAND only, not
    // loopbox's own setup.
    if spec.security.seccomp {
        let installed = seccomp::default_filter()
            .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e))
            .and_then(|filter| sys::install_seccomp(&filter));
        if let Err(err) = installed {
            fail(errors, EXIT_SETUP, &format!("seccomp: {err}"));
        }
    }
    let err = sys::exec(&path, &argv, &envp);
    let code = match err.raw_os_error() {
        Some(2) => EXIT_NOT_FOUND, // ENOENT, e.g. a missing ELF interpreter
        _ => EXIT_CANNOT_EXEC,
    };
    fail(errors, code, &format!("exec {program}: {err}"))
}

/// `loopbox create`: everything that can fail has been checked (mounts,
/// user, cwd, COMMAND found), so tell `create` it worked, then block until
/// `loopbox start` opens the FIFO for reading. This is how runc splits
/// create from start. The FIFO was reached through an O_PATH descriptor
/// taken on the host before pivot_root; it is mode 0622, so a workload that
/// already runs as another user can still open it for writing, while the
/// 0700 state directory keeps everyone else from reaching it by name.
fn wait_for_start(errors: &Fd, fifo: &Fd) {
    sys::write_all(errors, &[READY]);
    match sys::reopen(fifo, sys::O_WRONLY) {
        Ok(writer) => sys::write_all(&writer, b"0"),
        Err(err) => fail(errors, EXIT_SETUP, &format!("open exec fifo: {err}")),
    }
    // `create` has returned and nobody reads the pipe any more: later
    // errors (seccomp, execve) go to stderr, which is the container's log.
    if let Err(err) = sys::duplicate_raw(2, errors.raw(), true) {
        fail(errors, EXIT_SETUP, &format!("redirect errors: {err}"));
    }
}

/// A clean environment, not the host's: defaults, then --env in order.
fn environment(spec: &RunSpec) -> Vec<String> {
    let mut env = vec![
        format!("PATH={DEFAULT_PATH}"),
        format!("HOSTNAME={}", spec.hostname),
        "HOME=/root".to_string(),
    ];
    for pair in &spec.env {
        let key = pair.split_once('=').map_or(pair.as_str(), |(k, _)| k);
        env.retain(|e| e.split_once('=').is_none_or(|(k, _)| k != key));
        env.push(pair.clone());
    }
    env
}

/// Looks COMMAND up in PATH inside the container, like execvp would.
fn find_program(program: &str, path_var: &str) -> Option<CString> {
    if program.contains('/') {
        return CString::new(program).ok();
    }
    path_var
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| PathBuf::from(dir).join(program))
        .filter_map(|p| sys::cpath(&p).ok())
        .find(|p| sys::is_executable(p))
}

/// What `loopbox exec` needs to run a process like COMMAND: the resolved
/// user, capabilities, filter, working directory and environment.
pub fn exec_conf(spec: &RunSpec) -> crate::execconf::ExecConf {
    crate::execconf::ExecConf {
        security: spec.security.clone(),
        cwd: spec.cwd.clone(),
        env: environment(spec),
    }
}

/// `loopbox exec`, in the child that is already in the container's cgroup
/// and namespaces: becomes `argv` under exactly COMMAND's restrictions, in
/// the same order `workload` applies them. Never returns; errors go to
/// stderr with the exit codes `run` uses.
pub fn exec_child(conf: &crate::execconf::ExecConf, argv: &[String]) -> ! {
    let die = |code: i32, message: String| -> ! {
        let _ = io::Write::write_all(
            &mut io::stderr(),
            format!("loopbox: {message}\n").as_bytes(),
        );
        sys::exit_now(code)
    };
    // If `loopbox exec` dies (a probe's timeout kills it), so does this.
    if let Err(err) = sys::die_with_parent(sys::SIGKILL) {
        die(EXIT_SETUP, format!("prctl(PR_SET_PDEATHSIG): {err}"));
    }
    if let Err(err) = sys::reset_signals() {
        die(EXIT_SETUP, format!("reset signals: {err}"));
    }
    if let Err(err) = drop_privileges(&conf.security) {
        die(EXIT_SETUP, err.to_string());
    }
    if let Err(err) = sys::change_dir(Path::new(&conf.cwd)) {
        die(EXIT_SETUP, format!("cwd {}: {err}", conf.cwd));
    }
    let path_var = conf
        .env
        .iter()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    let program = &argv[0];
    let Some(path) = find_program(program, path_var) else {
        die(
            EXIT_NOT_FOUND,
            format!("{program}: command not found in the container"),
        );
    };
    let to_c = |s: &String| CString::new(s.as_bytes()).expect("validated: no NUL");
    let args: Vec<CString> = argv.iter().map(to_c).collect();
    let envp: Vec<CString> = conf.env.iter().map(to_c).collect();
    if conf.security.seccomp {
        let installed = seccomp::default_filter()
            .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e))
            .and_then(|filter| sys::install_seccomp(&filter));
        if let Err(err) = installed {
            die(EXIT_SETUP, format!("seccomp: {err}"));
        }
    }
    let err = sys::exec(&path, &args, &envp);
    let code = match err.raw_os_error() {
        Some(2) => EXIT_NOT_FOUND,
        _ => EXIT_CANNOT_EXEC,
    };
    die(code, format!("exec {program}: {err}"))
}

/// `loopbox exec`'s own process, left in the container's namespaces after
/// forking the child: only waits and forwards signals, so it keeps CAP_KILL
/// and nothing else, like init.
pub fn confine_exec_parent() -> io::Result<()> {
    confine_init()
}

/// Reports a setup error to the supervisor and exits with `code`.
fn fail(errors: &Fd, code: i32, message: &str) -> ! {
    sys::write_all(errors, format!("loopbox: {message}\n").as_bytes());
    sys::exit_now(code)
}

pub fn annotate(err: io::Error, what: &str) -> io::Error {
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(env: &[&str]) -> RunSpec {
        RunSpec {
            rootfs: Some(PathBuf::from("/r")),
            image: None,
            store: PathBuf::from("/s"),
            user_given: false,
            cwd_given: false,
            hostname: "h".into(),
            net: Net::None,
            publish: Vec::new(),
            env: env.iter().map(|s| s.to_string()).collect(),
            cwd: "/".into(),
            name: None,
            limits: Default::default(),
            security: Default::default(),
            log_max: crate::cli::DEFAULT_LOG_MAX,
            volumes: Vec::new(),
            argv: vec!["sh".into()],
        }
    }

    #[test]
    fn environment_starts_clean_and_overrides_by_key() {
        let env = environment(&spec(&["HOME=/srv", "A=1", "A=2", "PATH=/bin"]));
        assert_eq!(env, ["HOSTNAME=h", "HOME=/srv", "A=2", "PATH=/bin"]);
        assert!(environment(&spec(&[]))
            .iter()
            .all(|e| !e.starts_with("USER=")));
    }

    #[test]
    fn exit_codes_follow_the_shell() {
        assert_eq!(sys::exit_code(7 << 8), 7);
        assert_eq!(sys::exit_code(0), 0);
        assert_eq!(sys::exit_code(9), 137);
        assert_eq!(sys::exit_code(15 | 0x80), 143); // core dumped
    }
}
