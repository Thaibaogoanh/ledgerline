//! cgroup v2: one directory per container under /sys/fs/cgroup/loopbox/.
//!
//! A cgroup is a directory in the cgroup2 filesystem. Its limits are files
//! (`memory.max`, `cpu.max`, `pids.max`), and a process is moved into it by
//! writing its pid to `cgroup.procs`. There is no syscall API beyond
//! open/read/write/mkdir/rmdir.
//!
//! Two kernel rules shape the layout:
//! - a controller can be used in a child only if the parent lists it in
//!   `cgroup.subtree_control`, so loopbox enables cpu, memory and pids in
//!   the root and in /loopbox;
//! - "no internal processes": a non-root cgroup that hands controllers to
//!   children may not hold processes itself, so processes live only in the
//!   leaf /loopbox/<name>.

use crate::cli::Limits;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ROOT: &str = "/sys/fs/cgroup";
const PARENT: &str = "loopbox";
const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];
/// cpu.max period: the quota is CPU time allowed per 100 ms.
const PERIOD_US: u64 = 100_000;

pub struct Cgroup {
    path: PathBuf,
}

impl Cgroup {
    /// Creates /sys/fs/cgroup/loopbox/<name> and writes the limits.
    pub fn create(name: &str, limits: &Limits) -> io::Result<Cgroup> {
        create_in(Path::new(ROOT), name, limits)
    }

    /// The existing cgroup of container `name`, if its directory still has
    /// inode number `id`: a cgroup made later under the same name belongs
    /// to someone else and has a different number.
    pub fn existing(name: &str, id: u64) -> Option<Cgroup> {
        let path = Path::new(ROOT).join(PARENT).join(name);
        let cgroup = Cgroup { path };
        (cgroup.id().ok() == Some(id)).then_some(cgroup)
    }

    /// The cgroup's inode number (also the kernel's cgroup id).
    pub fn id(&self) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(&self.path)
            .map(|m| m.ino())
            .map_err(|e| annotate(e, &self.path))
    }

    /// SIGKILLs every process in the cgroup at once, without waiting.
    pub fn kill_all(&self) -> io::Result<()> {
        let kill = self.path.join("cgroup.kill");
        if kill.exists() {
            // Linux ≥ 5.14: the kernel kills them all, including processes
            // forked while it runs, so nothing escapes by forking.
            write(&kill, "1")
        } else {
            for pid in fs::read_to_string(self.path.join("cgroup.procs"))?.lines() {
                if let Ok(pid) = pid.trim().parse::<i32>() {
                    let _ = crate::sys::send_signal(pid, crate::sys::SIGKILL);
                }
            }
            Ok(())
        }
    }

    /// Moves the calling process into this cgroup. Called by init itself
    /// before it forks anything, so no process of the container can ever
    /// run outside its limits (writing "0" means "the writer").
    pub fn join(&self) -> io::Result<()> {
        write(&self.path.join("cgroup.procs"), "0")
    }

    /// How many times the kernel's OOM killer fired in this cgroup.
    pub fn oom_kills(&self) -> u64 {
        fs::read_to_string(self.path.join("memory.events"))
            .ok()
            .and_then(|events| {
                events.lines().find_map(|l| {
                    l.strip_prefix("oom_kill ")
                        .and_then(|n| n.trim().parse().ok())
                })
            })
            .unwrap_or(0)
    }

    /// Kills whatever is left in the cgroup, waits until it is empty, and
    /// removes it. rmdir, never a recursive delete: a cgroup directory holds
    /// only kernel files, and rmdir fails (EBUSY) rather than touch a cgroup
    /// that still has processes.
    pub fn destroy(&self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !self.populated()? {
                break;
            }
            self.kill_all()?;
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} still has processes after 5 s", self.path.display()),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::remove_dir(&self.path).map_err(|e| annotate(e, &self.path))
    }

    fn populated(&self) -> io::Result<bool> {
        let events = fs::read_to_string(self.path.join("cgroup.events"))
            .map_err(|e| annotate(e, &self.path))?;
        Ok(events.lines().any(|l| l == "populated 1"))
    }
}

fn create_in(root: &Path, name: &str, limits: &Limits) -> io::Result<Cgroup> {
    let available = fs::read_to_string(root.join("cgroup.controllers")).map_err(|_| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cgroup v2 is not mounted at {}", root.display()),
        )
    })?;
    let available: Vec<&str> = available.split_whitespace().collect();
    let needed = needed_controllers(limits);
    for controller in &needed {
        if !available.contains(controller) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("the kernel offers no {controller} controller"),
            ));
        }
    }

    let parent = root.join(PARENT);
    enable_controllers(root, &available, &needed)?;
    match fs::create_dir(&parent) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(annotate(e, &parent)),
        _ => {}
    }
    enable_controllers(&parent, &available, &needed)?;

    let path = parent.join(name);
    fs::create_dir(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            io::Error::new(
                e.kind(),
                format!(
                    "a container named {name:?} already exists ({})",
                    path.display()
                ),
            )
        } else {
            annotate(e, &path)
        }
    })?;
    let cgroup = Cgroup { path };
    if let Err(err) = apply(&cgroup.path, limits) {
        let _ = cgroup.destroy();
        return Err(err);
    }
    Ok(cgroup)
}

fn needed_controllers(limits: &Limits) -> Vec<&'static str> {
    let mut needed = Vec::new();
    if limits.milli_cpus.is_some() {
        needed.push("cpu");
    }
    if limits.memory_bytes.is_some() {
        needed.push("memory");
    }
    if limits.pids.is_some() {
        needed.push("pids");
    }
    needed
}

/// Turns on cpu, memory and pids for the children of `dir`, one at a time:
/// one that cannot be enabled (the cpu controller refuses while realtime
/// threads exist, for example) is fatal only if a limit needs it.
fn enable_controllers(dir: &Path, available: &[&str], needed: &[&str]) -> io::Result<()> {
    let file = dir.join("cgroup.subtree_control");
    let enabled = fs::read_to_string(&file).map_err(|e| annotate(e, &file))?;
    for controller in CONTROLLERS {
        if !available.contains(&controller) || enabled.split_whitespace().any(|c| c == controller) {
            continue;
        }
        if let Err(err) = write(&file, &format!("+{controller}")) {
            if needed.contains(&controller) {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn apply(dir: &Path, limits: &Limits) -> io::Result<()> {
    if let Some(bytes) = limits.memory_bytes {
        write(&dir.join("memory.max"), &bytes.to_string())?;
        // Without this, going over memory.max pushes pages to swap and the
        // container just slows down instead of hitting its limit.
        let swap = dir.join("memory.swap.max");
        if swap.exists() {
            write(&swap, "0")?;
        }
        // On OOM, kill every process of the container, not just the
        // biggest: half a container (init alive, worker dead) is worse
        // than a clean restart.
        write(&dir.join("memory.oom.group"), "1")?;
    }
    if let Some(milli) = limits.milli_cpus {
        write(&dir.join("cpu.max"), &cpu_max(milli)?)?;
    }
    if let Some(pids) = limits.pids {
        write(&dir.join("pids.max"), &pids.to_string())?;
    }
    Ok(())
}

/// `cpu.max` is "QUOTA PERIOD" in microseconds: 0.5 CPU = "50000 100000".
fn cpu_max(milli: u64) -> io::Result<String> {
    let quota = milli
        .checked_mul(PERIOD_US / 1000)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--cpus is too large"))?;
    Ok(format!("{quota} {PERIOD_US}"))
}

fn write(file: &Path, value: &str) -> io::Result<()> {
    fs::write(file, value).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("write {value:?} to {}: {e}", file.display()),
        )
    })
}

fn annotate(err: io::Error, path: &Path) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_max_is_quota_per_100ms() {
        assert_eq!(cpu_max(500).unwrap(), "50000 100000");
        assert_eq!(cpu_max(10).unwrap(), "1000 100000");
        assert_eq!(cpu_max(2000).unwrap(), "200000 100000");
        assert!(cpu_max(u64::MAX).is_err());
    }

    #[test]
    fn only_limited_controllers_are_required() {
        assert!(needed_controllers(&Limits::default()).is_empty());
        let all = Limits {
            memory_bytes: Some(1 << 20),
            milli_cpus: Some(500),
            pids: Some(5),
        };
        assert_eq!(needed_controllers(&all), ["cpu", "memory", "pids"]);
    }
}
