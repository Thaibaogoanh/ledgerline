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
use crate::cli::{Net, RunSpec};
use crate::sys::{self, Fd, Fork, Pid};
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Setup failed before COMMAND could start (Docker uses 125 the same way).
pub const EXIT_SETUP: i32 = 125;
pub const EXIT_CANNOT_EXEC: i32 = 126;
pub const EXIT_NOT_FOUND: i32 = 127;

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
    if !sys::is_root() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "must run as root: creating namespaces and mounts needs CAP_SYS_ADMIN",
        ));
    }
    let rootfs = fs::canonicalize(&spec.rootfs)
        .map_err(|e| annotate(e, &format!("rootfs {}", spec.rootfs.display())))?;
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

    let name = spec
        .name
        .clone()
        .unwrap_or_else(|| format!("box-{}", std::process::id()));
    let cgroup = Cgroup::create(&name, &spec.limits).map_err(|e| annotate(e, "cgroup"))?;
    let result = launch(spec, &rootfs, &cgroup);
    // Only the supervisor gets here: init and the workload never return.
    let oom_kills = cgroup.oom_kills();
    if oom_kills > 0 {
        eprintln!(
            "loopbox: container {name} was killed: out of memory (memory.max = {} bytes)",
            spec.limits.memory_bytes.unwrap_or(0)
        );
    }
    if let Err(err) = cgroup.destroy() {
        eprintln!("loopbox: warning: could not remove cgroup: {err}");
    }
    result
}

fn launch(spec: &RunSpec, rootfs: &Path, cgroup: &Cgroup) -> io::Result<i32> {
    let mut signals: Vec<i32> = FORWARDED.to_vec();
    signals.push(sys::SIGCHLD);
    let set = sys::signal_set(&signals);
    // Blocked before fork, so no signal can slip through before init is
    // ready to take it; init inherits the mask, the workload clears it.
    sys::block_signals(&set)?;

    let (errors_read, errors_write) = sys::pipe()?;
    // Only the PID namespace is unshared here: it applies to the next child
    // (which becomes its PID 1), never to the caller. Every other namespace
    // would apply to the supervisor itself, and init's pivot_root would
    // then swap the supervisor's root too, leaving it unable to reach the
    // host's /sys/fs/cgroup. init creates those in itself instead.
    sys::unshare_namespaces(sys::CLONE_NEWPID).map_err(|e| annotate(e, "unshare"))?;

    match sys::fork_process().map_err(|e| annotate(e, "fork"))? {
        Fork::Child => {
            drop(errors_read);
            init(spec, rootfs, cgroup, errors_write)
        }
        Fork::Parent(init_pid) => {
            drop(errors_write);
            // EOF arrives once COMMAND has been exec'd (the pipe is
            // close-on-exec) or setup failed and wrote why.
            let message = sys::read_to_end(&errors_read);
            if !message.is_empty() {
                eprintln!("loopbox: {}", String::from_utf8_lossy(&message).trim_end());
            }
            supervise(init_pid, &set)
        }
    }
}

/// The host-side process: forward signals to init, return its exit status.
fn supervise(init_pid: Pid, set: &sys::SigSet) -> io::Result<i32> {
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
fn init(spec: &RunSpec, rootfs: &Path, cgroup: &Cgroup, errors: Fd) -> ! {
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
    if spec.net == Net::None {
        flags |= sys::CLONE_NEWNET;
    }
    if let Err(err) = sys::unshare_namespaces(flags) {
        fail(&errors, EXIT_SETUP, &format!("unshare: {err}"));
    }
    if let Err(err) = setup(spec, rootfs) {
        fail(&errors, EXIT_SETUP, &err.to_string());
    }
    let workload = match sys::fork_process() {
        Ok(Fork::Child) => workload(spec, &errors),
        Ok(Fork::Parent(pid)) => pid,
        Err(err) => fail(&errors, EXIT_SETUP, &format!("fork: {err}")),
    };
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
fn setup(spec: &RunSpec, rootfs: &Path) -> io::Result<()> {
    // Nothing mounted from here on may propagate back to the host.
    sys::mount_fs(
        None,
        Path::new("/"),
        None,
        sys::MS_REC | sys::MS_PRIVATE,
        None,
    )
    .map_err(|e| annotate(e, "make / private"))?;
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
    enter_root(rootfs).map_err(|e| annotate(e, "pivot_root"))?;

    sys::set_hostname(&spec.hostname).map_err(|e| annotate(e, "sethostname"))?;
    if spec.net == Net::None {
        sys::interface_up("lo").map_err(|e| annotate(e, "bring lo up"))?;
    }
    Ok(())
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
fn workload(spec: &RunSpec, errors: &Fd) -> ! {
    if let Err(err) = sys::reset_signals() {
        fail(errors, EXIT_SETUP, &format!("reset signals: {err}"));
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
    let err = sys::exec(&path, &argv, &envp);
    let code = match err.raw_os_error() {
        Some(2) => EXIT_NOT_FOUND, // ENOENT, e.g. a missing ELF interpreter
        _ => EXIT_CANNOT_EXEC,
    };
    fail(errors, code, &format!("exec {program}: {err}"))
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

/// Reports a setup error to the supervisor and exits with `code`.
fn fail(errors: &Fd, code: i32, message: &str) -> ! {
    sys::write_all(errors, message.as_bytes());
    sys::exit_now(code)
}

fn annotate(err: io::Error, what: &str) -> io::Error {
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(env: &[&str]) -> RunSpec {
        RunSpec {
            rootfs: PathBuf::from("/r"),
            hostname: "h".into(),
            net: Net::None,
            env: env.iter().map(|s| s.to_string()).collect(),
            cwd: "/".into(),
            name: None,
            limits: Default::default(),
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
