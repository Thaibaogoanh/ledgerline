//! `loopbox create | start | kill | wait | delete | ps | logs | state`.
//!
//! No daemon, like runc and podman: every command is a short-lived process
//! that reads and writes one directory per container under the state root.
//!
//! ```text
//! <root>/<name>/
//!   state         key=value, replaced atomically (see state.rs)
//!   lock          flock'd around every read-modify-write of `state`
//!   monitor.lock  flock'd by the monitor for as long as it lives
//!   exec.fifo     COMMAND blocks opening it until `start` (then removed)
//!   log, log.1    COMMAND's stdout and stderr, rotated at --log-max
//! ```
//!
//! `create` forks a monitor (the role conmon plays for podman, or the
//! shim for containerd): a new session, stdio on the log pipe, and the
//! supervisor of `run` from then on. It is the parent of init, so it is
//! the one that sees the exit status and writes it down.
//!
//! Liveness is the monitor's lock, never a pid: the kernel drops a flock
//! when the last descriptor to it closes, however the process died, even
//! SIGKILL. A pid in a file can be stale or reused; a lock cannot lie.
//! `wait` is then just "take the lock shared", and `ps` is "try to".

use crate::cgroup::Cgroup;
use crate::cli::{RunSpec, SIGNALS};
use crate::container::{self, annotate};
use crate::state::{self, State, Status};
use crate::sys::{self, Fd, Fork};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long `start` waits for COMMAND to take the FIFO.
const START_TIMEOUT_MS: i32 = 10_000;

/// The state root and the containers in it.
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Opens (creating if needed) the state root: a real directory, not a
    /// symlink, owned by root and closed to everyone else, since its
    /// contents decide what loopbox kills and deletes.
    pub fn open(root: &Path) -> io::Result<Store> {
        if !sys::is_root() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "must run as root: the state root belongs to root",
            ));
        }
        match fs::DirBuilder::new().mode(0o700).create(root) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(annotate(e, &format!("state root {}", root.display())))
            }
            _ => {}
        }
        let meta = fs::symlink_metadata(root)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "state root {} must be a directory owned by root, not writable by others",
                    root.display()
                ),
            ));
        }
        Ok(Store {
            root: fs::canonicalize(root)?,
        })
    }

    fn dir(&self, name: &str) -> PathBuf {
        // `name` passed check_name: one component, no `..`, no `/`.
        self.root.join(name)
    }

    /// The directory of an existing container.
    fn existing(&self, name: &str) -> io::Result<PathBuf> {
        let dir = self.dir(name);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => Ok(dir),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a directory", dir.display()),
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
                e.kind(),
                format!("no container named {name:?}"),
            )),
            Err(e) => Err(e),
        }
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_state(dir: &Path) -> io::Result<State> {
    let text = fs::read_to_string(dir.join("state")).map_err(|e| annotate(e, "read state"))?;
    State::from_text(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_state(dir: &Path, state: &State) -> io::Result<()> {
    let tmp = dir.join("state.tmp");
    fs::write(&tmp, state.to_text())?;
    fs::rename(&tmp, dir.join("state"))
}

/// Read-modify-write of `state` under the `lock` file.
pub fn update_state(dir: &Path, change: impl FnOnce(&mut State)) -> io::Result<State> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("lock"))?;
    sys::lock(lock.as_raw_fd(), sys::LOCK_EX)?;
    let mut state = read_state(dir)?;
    change(&mut state);
    write_state(dir, &state)?;
    Ok(state)
}

/// Is the monitor of the container in `dir` alive? Asks the kernel, via
/// the monitor's lock, instead of trusting a pid.
fn monitor_alive(dir: &Path) -> io::Result<bool> {
    let file = match File::open(dir.join("monitor.lock")) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match sys::lock(file.as_raw_fd(), sys::LOCK_SH | sys::LOCK_NB) {
        Ok(()) => Ok(false), // we got it, so nobody holds it; closing drops it
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e),
    }
}

fn current(dir: &Path) -> io::Result<(State, state::Effective)> {
    let alive = monitor_alive(dir)?;
    let state = read_state(dir)?;
    let effective = state::effective(&state, alive);
    Ok((state, effective))
}

pub fn run(root: &Path, action: crate::cli::Action) -> i32 {
    use crate::cli::Action;
    let store = match Store::open(root) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("loopbox: {err}");
            return container::EXIT_SETUP;
        }
    };
    let result = match action {
        Action::Create(spec) => create(&store, &spec),
        Action::Start(name) => start(&store, &name),
        Action::Kill { name, signal } => kill(&store, &name, signal).map(|()| 0),
        Action::Wait(name) => wait(&store, &name),
        Action::Delete { name, force } => delete(&store, &name, force).map(|()| 0),
        Action::Ps => ps(&store).map(|()| 0),
        Action::Logs(name) => logs(&store, &name).map(|()| 0),
        Action::State(name) => show_state(&store, &name).map(|()| 0),
        Action::Exec { name, argv } => exec(&store, &name, &argv),
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            eprintln!("loopbox: {err}");
            1
        }
    }
}

/// Sets the container up and returns once COMMAND waits for `start`, or
/// with COMMAND's setup error (and then nothing is left behind).
fn create(store: &Store, spec: &RunSpec) -> io::Result<i32> {
    let name = spec.name.as_deref().expect("parse_run checked --name");
    let dir = store.dir(name);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(
                    e.kind(),
                    format!("a container named {name:?} already exists"),
                )
            } else {
                annotate(e, &dir.display().to_string())
            }
        })?;
    // An image's overlay dirs (upper, work, merged) live in the
    // container's directory and go with it.
    let result = container::prepare(spec, &dir).and_then(|prepared| create_in(&dir, &prepared));
    if !matches!(result, Ok(0)) {
        // Either we failed before forking the monitor, or it has exited
        // (create_in waited for it): nothing runs and nothing is mounted on
        // the host side, so the directory can go.
        if let Err(err) = remove_tree_safely(&dir) {
            eprintln!(
                "loopbox: warning: could not clean up {}: {err}",
                dir.display()
            );
        }
    }
    result
}

fn create_in(dir: &Path, prepared: &container::Prepared) -> io::Result<i32> {
    let spec = &prepared.spec;
    write_state(
        dir,
        &State {
            command: state::command_line(&spec.argv),
            created: now(),
            ..State::default()
        },
    )?;
    // For `loopbox exec`: the settings COMMAND runs with, as resolved.
    write_private(
        &dir.join("exec.conf"),
        container::exec_conf(spec).to_text().as_bytes(),
    )?;
    let fifo = dir.join("exec.fifo");
    sys::make_fifo(&fifo, 0o600)?;
    // mkfifo's mode is filtered by the umask; set it exactly.
    fs::set_permissions(&fifo, fs::Permissions::from_mode(0o622))?;

    // Taken here and inherited by the monitor: from the moment the monitor
    // exists, its lock is held. Our own copy closes when we exit; the lock
    // stays with the monitor (and with init, which inherits it too, so it
    // is held until the last process of the container is gone).
    let monitor_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("monitor.lock"))?;
    sys::lock(monitor_lock.as_raw_fd(), sys::LOCK_EX)?;

    let (errors_read, errors_write) = sys::pipe()?;
    let monitor_pid = match sys::fork_process()? {
        Fork::Child => {
            drop(errors_read);
            let code = match monitor(dir, prepared, errors_write) {
                Ok(code) => code,
                Err(err) => {
                    eprintln!("loopbox: monitor: {err}");
                    container::EXIT_SETUP
                }
            };
            sys::exit_now(code)
        }
        Fork::Parent(pid) => pid,
    };
    drop(errors_write);
    drop(monitor_lock);

    // From here on the container exists: no early return may leave it
    // running with its directory deleted, so errors are only reported.
    let mut first = [0u8; 1];
    let got = sys::read_some(&errors_read, &mut first).unwrap_or(0);
    if got == 1 && first[0] == container::READY {
        let recorded = update_state(dir, |s| {
            s.monitor_pid = Some(monitor_pid);
            if s.status == Status::Creating {
                s.status = Status::Created;
            }
        });
        if let Err(err) = recorded {
            eprintln!("loopbox: warning: could not record the state: {err}");
        }
        return Ok(0);
    }
    // An error message (or nothing, if the monitor died). Everyone that
    // held the pipe has exited or will, so read to the end.
    let mut message = first[..got].to_vec();
    message.extend(sys::read_to_end(&errors_read));
    let status = sys::wait_for(monitor_pid).unwrap_or(0);
    if message.is_empty() {
        eprintln!("loopbox: the container exited during setup");
    } else {
        eprint!("{}", String::from_utf8_lossy(&message));
    }
    Ok(match sys::exit_code(status) {
        0 => container::EXIT_SETUP,
        code => code,
    })
}

/// The monitor: owns the cgroup, is init's parent, pumps the log, and
/// records how the container ended.
fn monitor(dir: &Path, prepared: &container::Prepared, errors: Fd) -> io::Result<i32> {
    let spec = &prepared.spec;
    sys::new_session()?;
    sys::change_dir(Path::new("/"))?;
    // stdio: nothing to read; stdout and stderr into the log pipe, which
    // init and COMMAND inherit. Done first, so the caller of `create` (a
    // test, an agent) never waits on a pipe we hold.
    let null = sys::open_null()?;
    sys::duplicate_onto(&null, 0, false)?;
    sys::duplicate_onto(&null, 1, false)?;
    sys::duplicate_onto(&null, 2, false)?;

    let name = spec.name.as_deref().expect("create has a name");
    // Before the log pipe exists: the port proxy forked here must not hold
    // it, or the pump would never see end of file.
    let mut network = match spec.net {
        crate::cli::Net::Bridge => match crate::network::attach(name, &spec.publish) {
            Ok(attachment) => {
                let ip = attachment.addr;
                update_state(dir, |s| s.ip = Some(ip))?;
                Some(attachment)
            }
            Err(err) => {
                sys::write_all(&errors, format!("loopbox: network: {err}\n").as_bytes());
                return Ok(container::EXIT_SETUP);
            }
        },
        _ => None,
    };

    // The log pump is a process, not a thread: after unshare(CLONE_NEWPID)
    // (in spawn_init) the kernel refuses to create threads in the caller
    // (clone with CLONE_THREAD fails with EINVAL), and a thread started
    // before a fork could be holding the allocator's lock at the moment of
    // the fork. Forked first, it is outside the container's namespaces and
    // cgroup.
    let (log_read, log_write) = sys::pipe()?;
    let pump = match sys::fork_process()? {
        Fork::Child => {
            drop(log_write);
            drop(errors);
            pump_log(&log_read, &dir.join("log"), spec.log_max);
            sys::exit_now(0)
        }
        Fork::Parent(pid) => pid,
    };
    drop(log_read);
    sys::duplicate_onto(&log_write, 1, false)?;
    sys::duplicate_onto(&log_write, 2, false)?;
    let fifo = sys::open_path(&dir.join("exec.fifo"))?;

    let cgroup = match Cgroup::create(name, &spec.limits) {
        Ok(cgroup) => cgroup,
        Err(err) => {
            sys::write_all(&errors, format!("loopbox: cgroup: {err}\n").as_bytes());
            drop(log_write);
            let _ = sys::wait_for(pump);
            if let Some(network) = network.as_mut() {
                network.release();
            }
            return Ok(container::EXIT_SETUP);
        }
    };
    let cgroup_id = cgroup.id()?;
    let set = container::block_forwarded()?;
    let init_pid = match container::spawn_init(
        spec,
        &prepared.rootfs,
        prepared.overlay.as_ref(),
        network.as_ref(),
        &cgroup,
        errors,
        Some(&fifo),
    ) {
        Ok(pid) => pid,
        Err(err) => {
            let _ = cgroup.destroy();
            if let Some(network) = network.as_mut() {
                network.release();
            }
            return Err(err);
        }
    };
    update_state(dir, |s| {
        s.init_pid = Some(init_pid);
        s.cgroup_id = Some(cgroup_id);
    })?;
    // Only init and the container hold the log pipe now: when they are
    // all gone, the pump sees end of file.
    sys::duplicate_onto(&null, 1, false)?;
    sys::duplicate_onto(&null, 2, false)?;
    drop(log_write);

    let code = container::supervise(init_pid, &set)?;
    if let Some(network) = network.as_mut() {
        network.release();
    }
    let _ = sys::wait_for(pump);
    let oom = cgroup.oom_kills() > 0;
    if oom {
        append_log(dir, &container::oom_message(name, spec));
    }
    let removed = match cgroup.destroy() {
        Ok(()) => true,
        Err(err) => {
            append_log(dir, &format!("warning: could not remove cgroup: {err}"));
            false
        }
    };
    update_state(dir, |s| {
        s.status = Status::Stopped;
        s.finished = Some(now());
        s.exit_code = Some(code);
        s.oom_killed = oom;
        s.cgroup_removed = removed;
    })?;
    Ok(code)
}

/// Copies the container's output into `log`, rotating to `log.1` so that
/// neither file ever exceeds `max` bytes. A chatty container cannot fill
/// the host's disk (or its /run tmpfs, which is RAM).
fn pump_log(source: &Fd, path: &Path, max: u64) {
    let rotated = path.with_extension("1");
    let open = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
    };
    let Ok(mut file) = open() else { return };
    let mut size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = [0u8; 4096];
    loop {
        let n = match sys::read_some(source, &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            let room = max.saturating_sub(size) as usize;
            let take = chunk.len().min(room);
            if file.write_all(&chunk[..take]).is_err() {
                return;
            }
            size += take as u64;
            chunk = &chunk[take..];
            if size >= max {
                if fs::rename(path, &rotated).is_err() {
                    return;
                }
                file = match open() {
                    Ok(file) => file,
                    Err(_) => return,
                };
                size = 0;
            }
        }
    }
}

fn append_log(dir: &Path, line: &str) {
    if let Ok(mut file) = OpenOptions::new().append(true).open(dir.join("log")) {
        let _ = writeln!(file, "loopbox: {line}");
    }
}

/// Lets COMMAND run: open the FIFO it is blocked on.
fn start(store: &Store, name: &str) -> io::Result<i32> {
    let dir = store.existing(name)?;
    let (_, effective) = current(&dir)?;
    if effective.status != Status::Created {
        return Err(io::Error::other(format!(
            "container {name} is {}, not created",
            effective.status.as_str()
        )));
    }
    let fifo = dir.join("exec.fifo");
    let reader = sys::open_fifo_reader(&fifo).map_err(|e| annotate(e, "open exec fifo"))?;
    if !sys::wait_readable(&reader, START_TIMEOUT_MS)? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("container {name} did not start within {START_TIMEOUT_MS} ms"),
        ));
    }
    let mut byte = [0u8; 1];
    if sys::read_some(&reader, &mut byte)? != 1 {
        return Err(io::Error::other(format!(
            "container {name} exited before it could start"
        )));
    }
    let _ = fs::remove_file(&fifo);
    update_state(&dir, |s| {
        // The monitor may already have recorded a quick exit.
        if s.status == Status::Created {
            s.status = Status::Running;
        }
        s.started = Some(now());
    })?;
    Ok(0)
}

/// SIGKILL goes to every process of the container through cgroup.kill;
/// the forwarded signals go to init through a pidfd, after checking that
/// the process behind the pid is really in this container's cgroup.
fn kill(store: &Store, name: &str, signal: i32) -> io::Result<()> {
    let dir = store.existing(name)?;
    let (state, effective) = current(&dir)?;
    if effective.status == Status::Stopped {
        return Err(io::Error::other(format!("container {name} is not running")));
    }
    if signal == sys::SIGKILL {
        let cgroup = state
            .cgroup_id
            .and_then(|id| Cgroup::existing(name, id))
            .ok_or_else(|| io::Error::other(format!("container {name} has no cgroup yet")))?;
        return cgroup.kill_all();
    }
    debug_assert!(SIGNALS.iter().any(|&(_, n)| n == signal));
    let pid = state
        .init_pid
        .ok_or_else(|| io::Error::other(format!("container {name} has no init yet")))?;
    // Open first, check second: if the check passes, the descriptor is
    // known to name the right process, and it keeps naming it.
    let pidfd = sys::pidfd_open(pid).map_err(|e| annotate(e, "pidfd_open"))?;
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    if cgroup.trim_end() != format!("0::/loopbox/{name}") {
        return Err(io::Error::other(format!(
            "pid {pid} is no longer container {name}'s init"
        )));
    }
    sys::pidfd_signal(&pidfd, signal)
}

/// Blocks until the monitor is gone, then exits with the container.
fn wait(store: &Store, name: &str) -> io::Result<i32> {
    let dir = store.existing(name)?;
    let lock = File::open(dir.join("monitor.lock"))?;
    sys::lock(lock.as_raw_fd(), sys::LOCK_SH)?;
    let (state, effective) = current(&dir)?;
    drop(lock);
    match state.exit_code {
        Some(code) if !effective.lost => Ok(code),
        _ => Err(io::Error::other(format!(
            "container {name}'s monitor died without recording an exit status"
        ))),
    }
}

/// Removes a stopped container. With `force`, kills it first.
fn delete(store: &Store, name: &str, force: bool) -> io::Result<()> {
    let dir = store.existing(name)?;
    // Checked before anything is killed: a refused delete changes nothing.
    refuse_mounts_below(&dir)?;
    let (state, effective) = current(&dir)?;
    if effective.status != Status::Stopped {
        if !force {
            return Err(io::Error::other(format!(
                "container {name} is {}; stop it first or use delete --force",
                effective.status.as_str()
            )));
        }
        if let Some(cgroup) = state.cgroup_id.and_then(|id| Cgroup::existing(name, id)) {
            cgroup.kill_all()?;
        } else if let Some(pid) = state.monitor_pid {
            // Still creating: no cgroup yet. The monitor's children die
            // with it (PDEATHSIG).
            if let Ok(pidfd) = sys::pidfd_open(pid) {
                let _ = sys::pidfd_signal(&pidfd, sys::SIGKILL);
            }
        }
        wait_for_monitor(&dir, Duration::from_secs(10))?;
    }
    // A monitor killed by SIGKILL never removed its cgroup. The cgroup id
    // tells it apart from a newer container that reused the name.
    let (state, _) = current(&dir)?;
    if !state.cgroup_removed {
        if let Some(cgroup) = state.cgroup_id.and_then(|id| Cgroup::existing(name, id)) {
            cgroup
                .destroy()
                .map_err(|e| annotate(e, "remove leaked cgroup"))?;
        }
    }
    remove_tree_safely(&dir)
}

fn wait_for_monitor(dir: &Path, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    while monitor_alive(dir)? {
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the container's monitor did not exit",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The mount points in this mount namespace (from /proc/self/mountinfo,
/// whose fifth field is the mount point with spaces and the like written
/// as octal escapes, e.g. `\040`).
fn mount_points() -> io::Result<Vec<PathBuf>> {
    let info = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(info
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(|field| PathBuf::from(unescape_mount(field)))
        .collect())
}

fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes
            .get(i + 1..i + 4)
            .filter(|d| bytes[i] == b'\\' && d.iter().all(|b| (b'0'..=b'7').contains(b)));
        if let Some(digits) = octal {
            out.push(
                digits
                    .iter()
                    .fold(0u8, |n, d| n.wrapping_mul(8) + (d - b'0')),
            );
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Refuses if anything is mounted at or below `dir`. Deleting recursively
/// through a mount deletes the mounted filesystem's files: a bind mount of
/// a host directory left behind in a container's directory would take the
/// host's data with it. Container runtimes have shipped exactly this bug.
fn refuse_mounts_below(dir: &Path) -> io::Result<()> {
    let below: Vec<PathBuf> = mount_points()?
        .into_iter()
        .filter(|m| m.starts_with(dir))
        .collect();
    if below.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "refusing to delete {}: still mounted below it: {}",
            dir.display(),
            below
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

/// Deletes `dir` and everything in it, with three guards:
/// - nothing may be mounted below it (checked first, from mountinfo);
/// - symlinks are removed, never followed;
/// - it never crosses into another filesystem (device number), in case
///   something was mounted after the check.
///
/// std's remove_dir_all does not follow symlinks either (CVE-2022-21658
/// fixed a race in it), but it crosses mount points, hence this walk.
pub fn remove_tree_safely(dir: &Path) -> io::Result<()> {
    refuse_mounts_below(dir)?;
    let device = fs::symlink_metadata(dir)?.dev();
    remove_tree(dir, device)
}

fn remove_tree(path: &Path, device: u64) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        // A file, FIFO or symlink: unlink removes the name, nothing else.
        return fs::remove_file(path).map_err(|e| annotate(e, &path.display().to_string()));
    }
    if meta.dev() != device {
        return Err(io::Error::other(format!(
            "refusing to delete {}: it is on another filesystem",
            path.display()
        )));
    }
    for entry in fs::read_dir(path)? {
        remove_tree(&entry?.path(), device)?;
    }
    fs::remove_dir(path).map_err(|e| annotate(e, &path.display().to_string()))
}

fn ps(store: &Store) -> io::Result<()> {
    let mut names: Vec<String> = fs::read_dir(&store.root)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut out = String::from("NAME                 STATUS    PID      EXIT     COMMAND\n");
    for name in names {
        let Ok((state, effective)) = current(&store.dir(&name)) else {
            continue; // a directory create is still filling in, or not ours
        };
        let running = effective.status != Status::Stopped;
        let pid = match state.init_pid {
            Some(pid) if running => pid.to_string(),
            _ => "-".into(),
        };
        let exit = match (effective.lost, state.exit_code) {
            (true, _) => "unknown".into(),
            (false, Some(code)) if !running => code.to_string(),
            _ => "-".into(),
        };
        out.push_str(&format!(
            "{name:<20} {:<9} {pid:<8} {exit:<8} {}\n",
            effective.status.as_str(),
            state.command
        ));
    }
    io::stdout().write_all(out.as_bytes())
}

fn logs(store: &Store, name: &str) -> io::Result<()> {
    let dir = store.existing(name)?;
    let mut stdout = io::stdout().lock();
    for file in ["log.1", "log"] {
        match fs::read(dir.join(file)) {
            Ok(bytes) => stdout.write_all(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    stdout.flush()
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

/// `loopbox exec NAME COMMAND`: a new process in a running container.
///
/// 1. The container's init is pinned with a pidfd, then checked to be in
///    the container's own cgroup. A pidfd keeps naming that one process:
///    if init has exited and its pid was reused, the check, or the final
///    liveness check through the pidfd, fails; nothing joins a stranger.
/// 2. Into the container's cgroup first, so the new process is under the
///    container's memory, CPU and pids limits from the start, and goes
///    when the container is killed (`cgroup.kill`).
/// 3. setns through the pidfd: mount, PID, network, UTS, IPC and cgroup
///    namespaces at once.
/// 4. fork (a new PID namespace only applies to children): the child
///    drops to the container's user, capabilities and seccomp filter, as
///    COMMAND did, and execs; this process confines itself to CAP_KILL,
///    forwards signals and returns the child's status.
fn exec(store: &Store, name: &str, argv: &[String]) -> io::Result<i32> {
    container::require_root()?;
    let dir = store.existing(name)?;
    let (state, effective) = current(&dir)?;
    if effective.status != Status::Running {
        return Err(io::Error::other(format!(
            "container {name} is {}, not running",
            effective.status.as_str()
        )));
    }
    let (Some(init_pid), Some(cgroup_id)) = (state.init_pid, state.cgroup_id) else {
        return Err(io::Error::other(format!(
            "container {name} has no init process recorded"
        )));
    };
    let conf_text = fs::read_to_string(dir.join("exec.conf")).map_err(|e| {
        annotate(
            e,
            "exec.conf (was the container created by an older loopbox?)",
        )
    })?;
    let conf = crate::execconf::ExecConf::from_text(&conf_text).map_err(io::Error::other)?;

    let pidfd =
        sys::pidfd_open(init_pid).map_err(|e| annotate(e, "pidfd_open of the container's init"))?;
    let cgroup = Cgroup::existing(name, cgroup_id)
        .ok_or_else(|| io::Error::other(format!("the cgroup of container {name} is gone")))?;
    let wanted = format!("0::/loopbox/{name}");
    let actual = fs::read_to_string(format!("/proc/{init_pid}/cgroup")).unwrap_or_default();
    if actual.trim_end() != wanted {
        return Err(io::Error::other(format!(
            "process {init_pid} is not the init of container {name}"
        )));
    }
    // Still the same process: the pidfd says it has not exited, so the
    // /proc read above was about it and not about a newcomer.
    sys::pidfd_signal(&pidfd, 0).map_err(|e| annotate(e, "the container's init"))?;

    let set = container::block_forwarded()?;
    cgroup
        .join()
        .map_err(|e| annotate(e, "join the container's cgroup"))?;
    // A `--net host` container's network namespace is the host's; joining
    // the namespace we are already in is a no-op, so no special case.
    let flags = sys::CLONE_NEWNS
        | sys::CLONE_NEWPID
        | sys::CLONE_NEWUTS
        | sys::CLONE_NEWIPC
        | sys::CLONE_NEWCGROUP
        | sys::CLONE_NEWNET;
    sys::join_namespaces(&pidfd, flags).map_err(|e| annotate(e, "setns"))?;
    drop(pidfd);
    match sys::fork_process().map_err(|e| annotate(e, "fork"))? {
        Fork::Child => container::exec_child(&conf, argv),
        Fork::Parent(child) => {
            if let Err(err) = container::confine_exec_parent() {
                let _ = sys::send_signal(child, sys::SIGKILL);
                return Err(annotate(err, "drop privileges"));
            }
            container::supervise(child, &set)
        }
    }
}

fn show_state(store: &Store, name: &str) -> io::Result<()> {
    let dir = store.existing(name)?;
    let (mut state, effective) = current(&dir)?;
    state.status = effective.status;
    let mut out = format!("name={name}\n{}", state.to_text());
    out.push_str(&format!("monitor_lost={}\n", effective.lost));
    io::stdout().write_all(out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic, unlike the integration test: the pump reads in 4 KiB
    /// chunks, so a cap of 5000 bytes is never reached on a chunk boundary
    /// and writing whole chunks would overshoot it every time.
    #[test]
    fn the_log_pump_rotates_at_exactly_the_cap() {
        let dir = std::env::temp_dir().join(format!("loopbox-pump-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let data: Vec<u8> = (0..12_345u32).map(|i| b'a' + (i % 26) as u8).collect();
        let (read, write) = sys::pipe().unwrap();
        sys::write_all(&write, &data); // fits the 64 KiB pipe buffer
        drop(write);
        pump_log(&read, &dir.join("log"), 5000);
        let rotated = fs::read(dir.join("log.1")).unwrap();
        let current = fs::read(dir.join("log")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(rotated.len(), 5000);
        assert_eq!(current.len(), 12_345 - 2 * 5000);
        assert_eq!([rotated, current].concat(), data[5000..]);
    }

    #[test]
    fn mountinfo_escapes() {
        assert_eq!(unescape_mount("/run/a\\040b"), "/run/a b");
        assert_eq!(unescape_mount("/x\\011y\\134z"), "/x\ty\\z");
        assert_eq!(unescape_mount("/plain"), "/plain");
        assert_eq!(unescape_mount("/bad\\09"), "/bad\\09");
        assert_eq!(unescape_mount("/end\\"), "/end\\");
    }
}
