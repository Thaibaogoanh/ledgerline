//! Command-line parsing. Platform independent, so it is unit-tested anywhere.

use std::path::PathBuf;

pub const USAGE: &str = "\
usage: loopbox run (--rootfs DIR | --image IMAGE) [options] [--] COMMAND [ARG]...
       loopbox [--root DIR] create --name NAME (--rootfs DIR | --image IMAGE) ...
       loopbox [--store DIR] build -t TAG [-f BOXFILE] [CONTEXT]
       loopbox [--store DIR] import -t TAG FILE.tar
       loopbox [--store DIR] images
       loopbox [--root DIR] start|wait|logs|state NAME
       loopbox [--root DIR] kill NAME [SIGNAL]
       loopbox [--root DIR] exec NAME [--] COMMAND [ARG]...
       loopbox [--root DIR] delete [--force] NAME
       loopbox [--root DIR] ps

Runs COMMAND in a new container: its own PID, mount, UTS and IPC
namespaces, a private network namespace unless --net host, and DIR as /.
Needs root.

options:
  --rootfs DIR        directory that becomes / inside the container
  --image IMAGE       run an image (a tag or sha256:...) from the store
                      instead: its layers under a private writable layer
                      (overlayfs); its ENV, USER, WORKDIR and ENTRYPOINT
                      apply unless --env, --user, --cwd or COMMAND say
                      otherwise
  --hostname NAME     hostname inside the container (default: loopbox)
  --net none|host|bridge
                      none: own network namespace with only lo (default)
                      host: share the host's network namespace
                      bridge: own namespace with eth0 on the bridge
                      loopbr0 (10.88.0.0/16), default route via 10.88.0.1
  --publish H:C       bridge only: host TCP port H forwards to port C of
                      the container (repeatable)
  --env KEY=VALUE     add or override an environment variable (repeatable)
  --cwd DIR           working directory inside the container (default: /)
  --name NAME         container name, also its cgroup (default: box-<pid>)
  --volume HOST:DIR[:ro]  bind the host directory HOST at DIR (nosuid,
                      nodev; read-only with :ro); HOST may also be a regular
                      file, bound over the file DIR; repeatable
  --memory SIZE       memory limit, e.g. 64m or 1g; no swap. Going over it
                      kills the whole container (OOM)
  --cpus N            CPU limit in cores, e.g. 0.5 or 2 (at least 0.01)
  --pids N            most processes and threads the container may have
  --user UID[:GID]    run COMMAND as this numeric user (GID defaults to
                      UID, never to root's group 0); default 0, root
  --cap-add CAP       keep one capability, e.g. NET_BIND_SERVICE
                      (repeatable); by default COMMAND has none at all
  --read-only         make / read-only; /tmp becomes a fresh tmpfs
  --seccomp MODE      default: refuse mount, unshare, setns, module and
                      clock syscalls and more (see docs/loopbox/03);
                      unconfined: no filter
  --log-max SIZE      create only: rotate the log at SIZE (default 1m);
                      one rotated file is kept, so at most 2 x SIZE on disk

lifecycle (no daemon: state lives in --root, default /run/loopbox):
  create              set the container up in the background; COMMAND
                      waits, not yet executed
  start NAME          let COMMAND run
  kill NAME [SIGNAL]  TERM (default), INT, HUP, QUIT, USR1, USR2, WINCH
                      go to COMMAND; KILL kills every process at once
  wait NAME           block until it stops; exit with its status
  exec NAME COMMAND   run COMMAND inside the running container: its
                      namespaces and cgroup, and the same user,
                      capabilities, no_new_privs and seccomp filter as
                      the container's own command; exit with its status
  logs NAME           print its stdout and stderr (merged)
  state NAME          print its state as key=value lines
  delete [--force] NAME
                      remove a stopped container (--force: kill it first);
                      refuses while anything is mounted below its directory
  ps                  list containers

images (in --store, default /var/lib/loopbox):
  build               build a Boxfile (FROM, COPY, ENV, USER, WORKDIR,
                      ENTRYPOINT; see docs/loopbox/05) into layers named by
                      their SHA-256; prints the image digest. The same
                      files always give the same digest
  import              make a one-layer image from a ustar archive
  images              list tags

  loopbox probe       print this process's privileges and try a few
                      syscalls (run it inside a container to inspect it)

exit status: the command's, 128 + N if it died from signal N,
125 if the container could not be set up, 126 if COMMAND could not be
executed, 127 if it was not found.";

/// Who COMMAND runs as and what it may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Security {
    pub uid: u32,
    pub gid: u32,
    /// Capability numbers kept, sorted, no duplicates.
    pub caps: Vec<u32>,
    pub read_only: bool,
    pub seccomp: bool,
}

impl Default for Security {
    fn default() -> Security {
        Security {
            uid: 0,
            gid: 0,
            caps: Vec::new(),
            read_only: false,
            seccomp: true,
        }
    }
}

/// Capability names, indexed by number (linux/capability.h, up to 40).
pub const CAP_NAMES: [&str; 41] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];

/// `NET_BIND_SERVICE`, `cap_net_bind_service` or `CAP_NET_BIND_SERVICE`.
pub fn parse_cap(name: &str) -> Result<u32, String> {
    let upper = name.to_ascii_uppercase();
    let bare = upper.strip_prefix("CAP_").unwrap_or(&upper);
    CAP_NAMES
        .iter()
        .position(|n| *n == bare)
        .map(|i| i as u32)
        .ok_or_else(|| format!("unknown capability {name:?}"))
}

/// `1000` or `1000:1000`. Numbers only: there is no /etc/passwd lookup,
/// and u32::MAX is (uid_t)-1, which the kernel reads as "unchanged".
pub fn parse_user(value: &str) -> Result<(u32, u32), String> {
    let bad = || format!("--user needs UID or UID:GID as numbers, not {value:?}");
    let number = |s: &str| -> Result<u32, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        match s.parse::<u32>() {
            Ok(n) if n != u32::MAX => Ok(n),
            _ => Err(bad()),
        }
    };
    match value.split_once(':') {
        Some((u, g)) => Ok((number(u)?, number(g)?)),
        None => {
            let uid = number(value)?;
            Ok((uid, uid))
        }
    }
}

/// cgroup v2 limits. `None` means no limit.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub memory_bytes: Option<u64>,
    /// Thousandths of a CPU: 500 means half a core.
    pub milli_cpus: Option<u64>,
    pub pids: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Net {
    /// A new network namespace with only the loopback interface, up.
    None,
    /// The host's network namespace.
    Host,
    /// A new network namespace with `eth0` on the bridge `loopbr0`.
    Bridge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    /// Exactly one of `rootfs` and `image` is set.
    pub rootfs: Option<PathBuf>,
    pub image: Option<String>,
    /// The image store (global --store).
    pub store: PathBuf,
    pub hostname: String,
    pub net: Net,
    /// `--publish HOST:CONTAINER` TCP ports (bridge only).
    pub publish: Vec<(u16, u16)>,
    /// `KEY=VALUE` pairs given with --env, in order.
    pub env: Vec<String>,
    pub cwd: String,
    /// Whether --user and --cwd were given: if not, an image's USER and
    /// WORKDIR apply.
    pub user_given: bool,
    pub cwd_given: bool,
    /// `None`: loopbox picks `box-<its pid>`.
    pub name: Option<String>,
    pub limits: Limits,
    pub security: Security,
    /// `create` only: log size before rotation.
    pub log_max: u64,
    /// `--volume HOST:CONTAINER[:ro]`, in order.
    pub volumes: Vec<Volume>,
    pub argv: Vec<String>,
}

/// A host directory (or one regular file) bind-mounted into the container.
/// The mount is always nosuid and nodev: a volume never brings setuid
/// programs or devices in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Absolute; checked to be a directory or a regular file when the
    /// container is prepared.
    pub host: PathBuf,
    /// Absolute, normal components only, not / and not under /proc or /dev.
    pub target: String,
    pub read_only: bool,
}

/// Parses `HOST:CONTAINER` or `HOST:CONTAINER:ro`.
pub fn parse_volume(value: &str) -> Result<Volume, String> {
    let bad = |why: &str| format!("--volume {value:?}: {why}");
    let parts: Vec<&str> = value.split(':').collect();
    let (host, target, read_only) = match parts.as_slice() {
        [host, target] => (*host, *target, false),
        [host, target, "ro"] => (*host, *target, true),
        [host, target, "rw"] => (*host, *target, false),
        _ => return Err(bad("want HOST:CONTAINER or HOST:CONTAINER:ro")),
    };
    if value.contains('\0') {
        return Err(bad("contains a NUL byte"));
    }
    for (what, path) in [("HOST", host), ("CONTAINER", target)] {
        if !path.starts_with('/') {
            return Err(bad(&format!("{what} must be an absolute path")));
        }
        let normal = path[1..]
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..");
        if !normal {
            return Err(bad(&format!(
                "{what} must not contain empty, '.' or '..' components"
            )));
        }
    }
    let under = |dir: &str| target == dir || target.starts_with(&format!("{dir}/"));
    if under("/proc") || under("/dev") {
        return Err(bad("CONTAINER cannot be under /proc or /dev"));
    }
    Ok(Volume {
        host: PathBuf::from(host),
        target: target.to_string(),
        read_only,
    })
}

/// Where lifecycle state lives unless --root says otherwise. /run is a
/// tmpfs: after a reboot no container can still be running, and neither
/// does any state claim one is.
pub const DEFAULT_ROOT: &str = "/run/loopbox";
/// Images are kept across reboots, unlike container state.
pub const DEFAULT_STORE: &str = "/var/lib/loopbox";
pub const DEFAULT_LOG_MAX: u64 = 1 << 20;

/// Signals `loopbox kill` accepts. init forwards the first seven; SIGKILL
/// cannot be caught, so it goes to the whole cgroup instead. Anything else
/// sent to a PID 1 with the default action is dropped by the kernel.
pub const SIGNALS: [(&str, i32); 8] = [
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("KILL", 9),
    ("USR1", 10),
    ("USR2", 12),
    ("TERM", 15),
    ("WINCH", 28),
];

pub fn parse_signal(value: &str) -> Result<i32, String> {
    let upper = value.to_ascii_uppercase();
    let bare = upper.strip_prefix("SIG").unwrap_or(&upper);
    SIGNALS
        .iter()
        .find(|(name, number)| *name == bare || number.to_string() == bare)
        .map(|&(_, number)| number)
        .ok_or_else(|| format!("unsupported signal {value:?}"))
}

/// Commands on the image store.
#[derive(Debug, PartialEq, Eq)]
pub enum ImageAction {
    Build {
        boxfile: PathBuf,
        context: PathBuf,
        tag: String,
    },
    Import {
        file: PathBuf,
        tag: String,
    },
    List,
}

/// Commands on containers kept in a state directory.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Create(Box<RunSpec>),
    Start(String),
    Kill { name: String, signal: i32 },
    Wait(String),
    Delete { name: String, force: bool },
    Ps,
    Logs(String),
    State(String),
    Exec { name: String, argv: Vec<String> },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run(Box<RunSpec>),
    Manage { root: PathBuf, action: Action },
    Images { store: PathBuf, action: ImageAction },
    Help,
    Version,
    Probe,
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    let mut args = args;
    let mut root = PathBuf::from(DEFAULT_ROOT);
    let mut store = PathBuf::from(DEFAULT_STORE);
    while let Some(flag @ ("--root" | "--store")) = args.first().map(String::as_str) {
        let dir = args.get(1).ok_or(format!("{flag} needs a value"))?;
        if !dir.starts_with('/') || dir.contains('\0') || dir == "/" {
            return Err(format!("{flag} must be an absolute directory, not {dir:?}"));
        }
        if flag == "--root" {
            root = PathBuf::from(dir);
        } else {
            store = PathBuf::from(dir);
        }
        args = &args[2..];
    }
    let rest = args.get(1..).unwrap_or(&[]);
    let action = match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => return Ok(Command::Help),
        Some("-V" | "--version") => return Ok(Command::Version),
        Some("run") => return parse_run(rest, &store).map(|spec| Command::Run(Box::new(spec))),
        Some("probe") => return Ok(Command::Probe),
        Some("build") => {
            let action = parse_build(rest)?;
            return Ok(Command::Images { store, action });
        }
        Some("import") => {
            let action = match rest {
                [flag, tag, file] if flag == "-t" => {
                    check_name(tag)?;
                    ImageAction::Import {
                        file: PathBuf::from(file),
                        tag: tag.clone(),
                    }
                }
                _ => return Err("usage: import -t TAG FILE.tar".into()),
            };
            return Ok(Command::Images { store, action });
        }
        Some("images") if rest.is_empty() => {
            return Ok(Command::Images {
                store,
                action: ImageAction::List,
            })
        }
        Some("images") => return Err("images takes no arguments".into()),
        Some("create") => {
            let spec = parse_run(rest, &store)?;
            if spec.name.is_none() {
                return Err("create needs --name".into());
            }
            Action::Create(Box::new(spec))
        }
        Some("start") => Action::Start(one_name("start", rest)?),
        Some("wait") => Action::Wait(one_name("wait", rest)?),
        Some("logs") => Action::Logs(one_name("logs", rest)?),
        Some("state") => Action::State(one_name("state", rest)?),
        Some("kill") => match rest {
            [name] => {
                check_name(name)?;
                Action::Kill {
                    name: name.clone(),
                    signal: 15,
                }
            }
            [name, signal] => {
                check_name(name)?;
                Action::Kill {
                    name: name.clone(),
                    signal: parse_signal(signal)?,
                }
            }
            _ => return Err("usage: kill NAME [SIGNAL]".into()),
        },
        Some("delete") => match rest {
            [flag, name] if flag == "--force" => Action::Delete {
                name: one_name("delete", std::slice::from_ref(name))?,
                force: true,
            },
            _ => Action::Delete {
                name: one_name("delete", rest)?,
                force: false,
            },
        },
        Some("exec") => {
            let usage = || "usage: exec NAME [--] COMMAND [ARG]...".to_string();
            let (name, command) = match rest {
                [name, sep, command @ ..] if sep == "--" => (name, command),
                [name, command @ ..] => (name, command),
                [] => return Err(usage()),
            };
            check_name(name)?;
            if command.is_empty() {
                return Err(usage());
            }
            if command.iter().any(|a| a.contains('\0')) {
                return Err("arguments cannot contain NUL bytes".into());
            }
            Action::Exec {
                name: name.clone(),
                argv: command.to_vec(),
            }
        }
        Some("ps") if rest.is_empty() => Action::Ps,
        Some("ps") => return Err("ps takes no arguments".into()),
        Some(other) => return Err(format!("unknown command {other:?}")),
    };
    Ok(Command::Manage { root, action })
}

fn one_name(command: &str, rest: &[String]) -> Result<String, String> {
    match rest {
        [name] => {
            check_name(name)?;
            Ok(name.clone())
        }
        _ => Err(format!("usage: {command} NAME")),
    }
}

/// `build -t TAG [-f BOXFILE] [CONTEXT]`; BOXFILE defaults to
/// CONTEXT/Boxfile and CONTEXT to the current directory.
fn parse_build(args: &[String]) -> Result<ImageAction, String> {
    let mut tag = None;
    let mut boxfile = None;
    let mut context = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-t" | "-f" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{} needs a value", args[i]))?;
                if args[i] == "-t" {
                    check_name(value)?;
                    tag = Some(value.clone());
                } else {
                    boxfile = Some(PathBuf::from(value));
                }
                i += 2;
            }
            other if other.starts_with('-') => return Err(format!("unknown option {other:?}")),
            other => {
                if context.is_some() {
                    return Err("build takes one CONTEXT".into());
                }
                context = Some(PathBuf::from(other));
                i += 1;
            }
        }
    }
    let context = context.unwrap_or_else(|| PathBuf::from("."));
    Ok(ImageAction::Build {
        boxfile: boxfile.unwrap_or_else(|| context.join("Boxfile")),
        context,
        tag: tag.ok_or("build needs -t TAG")?,
    })
}

/// `HOST:CONTAINER`, two TCP ports from 1 to 65535.
fn parse_publish(value: &str) -> Result<(u16, u16), String> {
    let bad = || format!("--publish needs HOST:CONTAINER ports, not {value:?}");
    let (host, container) = value.split_once(':').ok_or_else(bad)?;
    let port = |s: &str| -> Result<u16, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        match s.parse::<u16>() {
            Ok(0) | Err(_) => Err(bad()),
            Ok(p) => Ok(p),
        }
    };
    Ok((port(host)?, port(container)?))
}

fn parse_run(args: &[String], store: &std::path::Path) -> Result<RunSpec, String> {
    let mut rootfs = None;
    let mut image = None;
    let mut user_given = false;
    let mut cwd_given = false;
    let mut hostname = "loopbox".to_string();
    let mut net = Net::None;
    let mut publish: Vec<(u16, u16)> = Vec::new();
    let mut env = Vec::new();
    let mut cwd = "/".to_string();
    let mut name = None;
    let mut limits = Limits::default();
    let mut security = Security::default();
    let mut log_max = DEFAULT_LOG_MAX;
    let mut volumes: Vec<Volume> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if flag == "--" {
            i += 1;
            break;
        }
        if !flag.starts_with("--") {
            break;
        }
        if flag == "--read-only" {
            security.read_only = true;
            i += 1;
            continue;
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--rootfs" => rootfs = Some(PathBuf::from(value)),
            "--image" => {
                let digest = value.strip_prefix("sha256:").is_some_and(|h| {
                    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
                if !digest {
                    check_name(value)?;
                }
                image = Some(value.clone());
            }
            "--hostname" => {
                check_hostname(value)?;
                hostname = value.clone();
            }
            "--net" => {
                net = match value.as_str() {
                    "none" => Net::None,
                    "host" => Net::Host,
                    "bridge" => Net::Bridge,
                    _ => return Err(format!("--net must be none, host or bridge, not {value:?}")),
                }
            }
            "--publish" => {
                let pair = parse_publish(value)?;
                if publish.iter().any(|&(host, _)| host == pair.0) {
                    return Err(format!("host port {} is published twice", pair.0));
                }
                publish.push(pair);
            }
            "--env" => {
                check_env(value)?;
                env.push(value.clone());
            }
            "--cwd" => {
                if !value.starts_with('/') || value.contains('\0') {
                    return Err(format!("--cwd must be an absolute path, not {value:?}"));
                }
                cwd = value.clone();
                cwd_given = true;
            }
            "--name" => {
                check_name(value)?;
                name = Some(value.clone());
            }
            "--volume" => {
                let volume = parse_volume(value)?;
                if volumes.iter().any(|v| v.target == volume.target) {
                    return Err(format!("two volumes at {}", volume.target));
                }
                volumes.push(volume);
            }
            "--memory" => limits.memory_bytes = Some(parse_size("--memory", value, 1 << 20)?),
            "--log-max" => log_max = parse_size("--log-max", value, 4 << 10)?,
            "--cpus" => limits.milli_cpus = Some(parse_cpus(value)?),
            "--user" => {
                (security.uid, security.gid) = parse_user(value)?;
                user_given = true;
            }
            "--cap-add" => {
                let cap = parse_cap(value)?;
                if !security.caps.contains(&cap) {
                    security.caps.push(cap);
                    security.caps.sort_unstable();
                }
            }
            "--seccomp" => {
                security.seccomp = match value.as_str() {
                    "default" => true,
                    "unconfined" => false,
                    _ => {
                        return Err(format!(
                            "--seccomp must be default or unconfined, not {value:?}"
                        ))
                    }
                }
            }
            "--pids" => {
                let n: u64 = value
                    .parse()
                    .map_err(|_| format!("--pids needs a whole number, not {value:?}"))?;
                if n == 0 {
                    return Err("--pids must be at least 1".into());
                }
                limits.pids = Some(n);
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
        i += 2;
    }

    let argv: Vec<String> = args[i..].to_vec();
    match (&rootfs, &image) {
        (Some(_), Some(_)) => return Err("give --rootfs or --image, not both".into()),
        (None, None) => return Err("--rootfs DIR or --image IMAGE is required".into()),
        _ => {}
    }
    // An image may bring its own ENTRYPOINT; a plain rootfs cannot.
    if argv.is_empty() && image.is_none() {
        return Err("missing COMMAND".into());
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return Err("COMMAND and its arguments cannot contain a NUL byte".into());
    }
    if !publish.is_empty() && net != Net::Bridge {
        return Err("--publish needs --net bridge".into());
    }
    Ok(RunSpec {
        rootfs,
        image,
        store: store.to_path_buf(),
        hostname,
        net,
        publish,
        env,
        cwd,
        user_given,
        cwd_given,
        name,
        limits,
        security,
        log_max,
        volumes,
        argv,
    })
}

/// A container name doubles as a cgroup directory name, so it must be a
/// single, harmless path component: no `/`, no `..`, no leading dot.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid --name {name:?}: use letters, digits, '-', '_', '.', starting with a letter or digit"
        ))
    }
}

/// `64m` → 67108864. Suffixes k, m, g (powers of 1024), or plain bytes.
fn parse_size(flag: &str, value: &str, min: u64) -> Result<u64, String> {
    let bad = || format!("{flag} needs a size like 512k, 64m or 1g, not {value:?}");
    let lower = value.to_ascii_lowercase();
    let (digits, unit) = match lower.as_bytes().last() {
        Some(b'k') => (&lower[..lower.len() - 1], 1u64 << 10),
        Some(b'm') => (&lower[..lower.len() - 1], 1 << 20),
        Some(b'g') => (&lower[..lower.len() - 1], 1 << 30),
        _ => (lower.as_str(), 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let bytes = n.checked_mul(unit).ok_or_else(bad)?;
    // Below a megabyte of memory the container cannot even start its init.
    if bytes < min {
        return Err(format!(
            "{flag} must be at least {min} bytes, not {value:?}"
        ));
    }
    Ok(bytes)
}

/// `0.5` → 500 milli-CPUs. Up to three decimals; no floating point, so
/// `0.1` is exactly 100.
fn parse_cpus(value: &str) -> Result<u64, String> {
    let bad = || format!("--cpus needs a number of cores like 0.5 or 2, not {value:?}");
    let (whole, frac) = value.split_once('.').unwrap_or((value, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && frac.is_empty()) || !digits(whole) || !digits(frac) || frac.len() > 3 {
        return Err(bad());
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| bad())?
    };
    let frac: u64 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    let milli = whole
        .checked_mul(1000)
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(bad)?;
    // The kernel's smallest quota is 1 ms per 100 ms period: 0.01 CPU.
    if milli < 10 {
        return Err(format!("--cpus must be at least 0.01, not {value:?}"));
    }
    Ok(milli)
}

/// RFC 1123 labels separated by dots, at most 64 bytes (the kernel's limit).
fn check_hostname(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(format!("invalid hostname {name:?}"))
    }
}

fn check_env(pair: &str) -> Result<(), String> {
    match pair.split_once('=') {
        Some((key, _)) if !key.is_empty() && !pair.contains('\0') => Ok(()),
        _ => Err(format!("--env needs KEY=VALUE, not {pair:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn run(list: &[&str]) -> Result<RunSpec, String> {
        match parse(&args(list))? {
            Command::Run(spec) => Ok(*spec),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn volumes() {
        let spec = run(&[
            "run",
            "--rootfs",
            "/r",
            "--volume",
            "/srv/data:/data",
            "--volume",
            "/etc/app:/etc/app:ro",
            "--volume",
            "/x:/y:rw",
            "sh",
        ])
        .unwrap();
        let got: Vec<(&str, &str, bool)> = spec
            .volumes
            .iter()
            .map(|v| (v.host.to_str().unwrap(), v.target.as_str(), v.read_only))
            .collect();
        assert_eq!(
            got,
            [
                ("/srv/data", "/data", false),
                ("/etc/app", "/etc/app", true),
                ("/x", "/y", false)
            ]
        );
        assert!(run(&["run", "--rootfs", "/r", "sh"])
            .unwrap()
            .volumes
            .is_empty());
        for bad in [
            "/a",
            "/a:/b:/c",
            "/a:/b:rx",
            "a:/b",
            "/a:b",
            "/a:/",
            "/:/b",
            "/a:/b/../etc",
            "/a/./b:/c",
            "/a:/b//c",
            "/a:/b/",
            "/a:/proc",
            "/a:/proc/sys",
            "/a:/dev/shm",
            "/a:/b\0",
        ] {
            assert!(
                run(&["run", "--rootfs", "/r", "--volume", bad, "sh"]).is_err(),
                "--volume {bad} was accepted"
            );
        }
        // /process and /devices are not /proc and /dev.
        assert!(run(&["run", "--rootfs", "/r", "--volume", "/a:/process", "sh"]).is_ok());
        assert!(run(&["run", "--rootfs", "/r", "--volume", "/a:/devices", "sh"]).is_ok());
        assert!(
            run(&["run", "--rootfs", "/r", "--volume", "/a:/d", "--volume", "/b:/d", "sh"])
                .is_err()
        );
    }

    #[test]
    fn defaults() {
        let spec = run(&["run", "--rootfs", "/r", "sh", "-c", "echo hi"]).unwrap();
        assert_eq!(spec.rootfs, Some(PathBuf::from("/r")));
        assert_eq!(spec.image, None);
        assert_eq!(spec.store, PathBuf::from(DEFAULT_STORE));
        assert!(!spec.user_given && !spec.cwd_given);
        assert_eq!(spec.hostname, "loopbox");
        assert_eq!(spec.net, Net::None);
        assert_eq!(spec.cwd, "/");
        assert!(spec.env.is_empty());
        assert_eq!(spec.argv, ["sh", "-c", "echo hi"]);
    }

    #[test]
    fn every_option() {
        let spec = run(&[
            "run",
            "--rootfs",
            "/r",
            "--hostname",
            "db-0.ledger",
            "--net",
            "host",
            "--env",
            "A=1",
            "--env",
            "B==x",
            "--cwd",
            "/srv",
            "--",
            "--weird",
            "arg",
        ])
        .unwrap();
        assert_eq!(spec.hostname, "db-0.ledger");
        assert_eq!(spec.net, Net::Host);
        assert_eq!(spec.env, ["A=1", "B==x"]);
        assert_eq!(spec.cwd, "/srv");
        // After `--`, a leading dash belongs to the command.
        assert_eq!(spec.argv, ["--weird", "arg"]);
    }

    #[test]
    fn options_stop_at_the_first_non_option() {
        let spec = run(&["run", "--rootfs", "/r", "ls", "--hostname", "x"]).unwrap();
        assert_eq!(spec.hostname, "loopbox");
        assert_eq!(spec.argv, ["ls", "--hostname", "x"]);
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            &["run", "sh"][..],
            &["run", "--rootfs", "/r"],
            &["run", "--rootfs", "/r", "--"],
            &["run", "--rootfs"],
            &["run", "--rootfs", "/r", "--net", "wifi", "sh"],
            &["run", "--rootfs", "/r", "--publish", "8080:80", "sh"],
            &[
                "run",
                "--rootfs",
                "/r",
                "--net",
                "bridge",
                "--publish",
                "80",
                "sh",
            ],
            &[
                "run",
                "--rootfs",
                "/r",
                "--net",
                "bridge",
                "--publish",
                "0:80",
                "sh",
            ],
            &[
                "run",
                "--rootfs",
                "/r",
                "--net",
                "bridge",
                "--publish",
                "80:70000",
                "sh",
            ],
            &[
                "run",
                "--rootfs",
                "/r",
                "--net",
                "bridge",
                "--publish",
                "+80:80",
                "sh",
            ],
            &[
                "run",
                "--rootfs",
                "/r",
                "--net",
                "bridge",
                "--publish",
                "80:1",
                "--publish",
                "80:2",
                "sh",
            ],
            &["run", "--rootfs", "/r", "--env", "NOEQUALS", "sh"],
            &["run", "--rootfs", "/r", "--env", "=v", "sh"],
            &["run", "--rootfs", "/r", "--cwd", "relative", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "-bad", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "a..b", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "has space", "sh"],
            &["run", "--rootfs", "/r", "--bogus", "1", "sh"],
            &["run", "--rootfs", "/r", "sh", "a\0b"],
            &["run", "sh"],
            &["run", "--rootfs", "/r", "--image", "img", "sh"],
            &["run", "--image", "../img", "sh"],
            &["run", "--image", "sha256:abc", "sh"],
            &["frobnicate"],
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
        let long = "a".repeat(65);
        assert!(parse(&args(&["run", "--rootfs", "/r", "--hostname", &long, "sh"])).is_err());
        let max = "a".repeat(63);
        assert!(parse(&args(&["run", "--rootfs", "/r", "--hostname", &max, "sh"])).is_ok());
    }

    #[test]
    fn limits_and_name() {
        let spec = run(&["run", "--rootfs", "/r", "sh"]).unwrap();
        assert_eq!(spec.limits, Limits::default());
        assert_eq!(spec.name, None);

        let spec = run(&[
            "run",
            "--rootfs",
            "/r",
            "--name",
            "ledger-db_0.a",
            "--memory",
            "64m",
            "--cpus",
            "0.5",
            "--pids",
            "20",
            "sh",
        ])
        .unwrap();
        assert_eq!(spec.name.as_deref(), Some("ledger-db_0.a"));
        assert_eq!(
            spec.limits,
            Limits {
                memory_bytes: Some(64 << 20),
                milli_cpus: Some(500),
                pids: Some(20),
            }
        );
    }

    #[test]
    fn sizes_and_cpus() {
        assert_eq!(parse_size("--memory", "1m", 1 << 20), Ok(1 << 20));
        assert_eq!(parse_size("--memory", "2G", 1 << 20), Ok(2 << 30));
        assert_eq!(parse_size("--memory", "2048k", 1 << 20), Ok(2 << 20));
        assert_eq!(parse_size("--memory", "1048576", 1 << 20), Ok(1 << 20));
        for bad in [
            "",
            "m",
            "1.5m",
            "-1m",
            "64mb",
            "1048575",
            "1k",
            "99999999999999999999g",
        ] {
            assert!(
                parse_size("--memory", bad, 1 << 20).is_err(),
                "accepted {bad:?}"
            );
        }

        assert_eq!(parse_cpus("0.5"), Ok(500));
        assert_eq!(parse_cpus(".25"), Ok(250));
        assert_eq!(parse_cpus("2"), Ok(2000));
        assert_eq!(parse_cpus("1.125"), Ok(1125));
        assert_eq!(parse_cpus("0.01"), Ok(10));
        for bad in ["", ".", "0", "0.009", "1.2345", "-1", "1e3", "a", "1..2"] {
            assert!(parse_cpus(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn names_are_one_safe_path_component() {
        for good in ["a", "box-1", "ledger_db.0", &"x".repeat(63)] {
            assert!(check_name(good).is_ok(), "rejected {good:?}");
        }
        for bad in [
            "",
            "..",
            ".hidden",
            "a/b",
            "-a",
            "a b",
            "a\0",
            &"x".repeat(64),
            "é",
        ] {
            assert!(check_name(bad).is_err(), "accepted {bad:?}");
        }
        assert!(parse(&args(&["run", "--rootfs", "/r", "--pids", "0", "sh"])).is_err());
        assert!(parse(&args(&["run", "--rootfs", "/r", "--pids", "x", "sh"])).is_err());
    }

    #[test]
    fn security_options() {
        let spec = run(&["run", "--rootfs", "/r", "sh"]).unwrap();
        assert_eq!(spec.security, Security::default());
        assert!(spec.security.seccomp, "seccomp is on unless turned off");
        assert!(spec.security.caps.is_empty(), "no capabilities by default");

        let spec = run(&[
            "run",
            "--rootfs",
            "/r",
            "--user",
            "1000",
            "--cap-add",
            "net_bind_service",
            "--cap-add",
            "CAP_CHOWN",
            "--cap-add",
            "NET_BIND_SERVICE",
            "--read-only",
            "--seccomp",
            "unconfined",
            "--",
            "sh",
        ])
        .unwrap();
        assert_eq!(
            spec.security,
            Security {
                uid: 1000,
                gid: 1000,
                caps: vec![0, 10],
                read_only: true,
                seccomp: false,
            }
        );
        assert_eq!(spec.argv, ["sh"]);

        let spec = run(&["run", "--rootfs", "/r", "--user", "1000:50", "sh"]).unwrap();
        assert_eq!((spec.security.uid, spec.security.gid), (1000, 50));
    }

    #[test]
    fn rejects_bad_security_options() {
        for bad in [
            &["run", "--rootfs", "/r", "--user", "", "sh"][..],
            &["run", "--rootfs", "/r", "--user", "root", "sh"],
            &["run", "--rootfs", "/r", "--user", "-1", "sh"],
            &["run", "--rootfs", "/r", "--user", "4294967295", "sh"],
            &["run", "--rootfs", "/r", "--user", "1000:", "sh"],
            &["run", "--rootfs", "/r", "--user", "1:2:3", "sh"],
            &["run", "--rootfs", "/r", "--cap-add", "ALL", "sh"],
            &["run", "--rootfs", "/r", "--cap-add", "CAP_", "sh"],
            &["run", "--rootfs", "/r", "--seccomp", "off", "sh"],
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn capability_numbers_match_the_kernel() {
        assert_eq!(parse_cap("CHOWN"), Ok(0));
        assert_eq!(parse_cap("KILL"), Ok(5));
        assert_eq!(parse_cap("NET_BIND_SERVICE"), Ok(10));
        assert_eq!(parse_cap("SYS_ADMIN"), Ok(21));
        assert_eq!(parse_cap("CHECKPOINT_RESTORE"), Ok(40));
    }

    #[test]
    fn help_and_version() {
        assert_eq!(parse(&[]).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--version"])).unwrap(), Command::Version);
    }

    fn manage(list: &[&str]) -> Result<(PathBuf, Action), String> {
        match parse(&args(list))? {
            Command::Manage { root, action } => Ok((root, action)),
            other => panic!("expected a lifecycle command, got {other:?}"),
        }
    }

    #[test]
    fn lifecycle_commands() {
        let (root, action) = manage(&["ps"]).unwrap();
        assert_eq!(root, PathBuf::from(DEFAULT_ROOT));
        assert_eq!(action, Action::Ps);
        let (root, action) = manage(&["--root", "/tmp/r", "start", "web"]).unwrap();
        assert_eq!(root, PathBuf::from("/tmp/r"));
        assert_eq!(action, Action::Start("web".into()));
        assert_eq!(
            manage(&["kill", "web"]).unwrap().1,
            Action::Kill {
                name: "web".into(),
                signal: 15
            }
        );
        for (given, number) in [("KILL", 9), ("sigint", 2), ("10", 10), ("WINCH", 28)] {
            assert_eq!(
                manage(&["kill", "web", given]).unwrap().1,
                Action::Kill {
                    name: "web".into(),
                    signal: number
                }
            );
        }
        assert_eq!(
            manage(&["delete", "--force", "web"]).unwrap().1,
            Action::Delete {
                name: "web".into(),
                force: true
            }
        );
        assert_eq!(
            manage(&["delete", "web"]).unwrap().1,
            Action::Delete {
                name: "web".into(),
                force: false
            }
        );
        let (_, action) = manage(&[
            "create",
            "--name",
            "w",
            "--rootfs",
            "/r",
            "--log-max",
            "64k",
            "sh",
        ])
        .unwrap();
        let Action::Create(spec) = action else {
            panic!("expected create");
        };
        assert_eq!(spec.name.as_deref(), Some("w"));
        assert_eq!(spec.log_max, 64 << 10);
        assert_eq!(
            run(&["run", "--rootfs", "/r", "sh"]).unwrap().log_max,
            DEFAULT_LOG_MAX
        );
        // exec: with or without "--"; options after the name belong to
        // COMMAND, not to loopbox.
        for list in [
            &["exec", "web", "--", "sh", "-c", "id"][..],
            &["exec", "web", "sh", "-c", "id"],
        ] {
            assert_eq!(
                manage(list).unwrap().1,
                Action::Exec {
                    name: "web".into(),
                    argv: args(&["sh", "-c", "id"])
                }
            );
        }
        assert_eq!(
            manage(&["exec", "web", "--", "--user", "0"]).unwrap().1,
            Action::Exec {
                name: "web".into(),
                argv: args(&["--user", "0"])
            }
        );
    }

    #[test]
    fn rejects_bad_lifecycle_commands() {
        for bad in [
            &["create", "--rootfs", "/r", "sh"][..], // no --name
            &["start"],
            &["start", "a", "b"],
            &["start", "../etc"],
            &["wait", ".hidden"],
            &["kill", "web", "STOP"], // PID 1 would never see it
            &["kill", "web", "SEGV"],
            &["kill"],
            &["delete", "--force"],
            &["delete", "-f", "web"],
            &["ps", "extra"],
            &["exec"],
            &["exec", "web"],
            &["exec", "web", "--"],
            &["exec", "../etc", "sh"],
            &["exec", "web", "a\0b"],
            &["--root", "relative", "ps"],
            &["--root", "/", "ps"],
            &["--root"],
            &[
                "create",
                "--name",
                "w",
                "--rootfs",
                "/r",
                "--log-max",
                "1k",
                "sh",
            ],
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn images_and_global_options() {
        let spec = run(&["run", "--image", "web", "--user", "7", "--cwd", "/srv"]).unwrap();
        assert_eq!(spec.image.as_deref(), Some("web"));
        assert_eq!(spec.rootfs, None);
        assert!(spec.argv.is_empty(), "the image's ENTRYPOINT will be used");
        assert!(spec.user_given && spec.cwd_given);
        let digest = format!("sha256:{}", "0".repeat(64));
        assert!(run(&["run", "--image", &digest]).is_ok());

        match parse(&args(&[
            "--store", "/s", "--root", "/r", "run", "--image", "x",
        ]))
        .unwrap()
        {
            Command::Run(spec) => assert_eq!(spec.store, PathBuf::from("/s")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(&args(&["--store", "/s", "build", "-t", "web", "ctx"])).unwrap(),
            Command::Images {
                store: PathBuf::from("/s"),
                action: ImageAction::Build {
                    boxfile: PathBuf::from("ctx/Boxfile"),
                    context: PathBuf::from("ctx"),
                    tag: "web".into()
                }
            }
        );
        assert_eq!(
            parse(&args(&["build", "-f", "B", "-t", "web"])).unwrap(),
            Command::Images {
                store: PathBuf::from(DEFAULT_STORE),
                action: ImageAction::Build {
                    boxfile: PathBuf::from("B"),
                    context: PathBuf::from("."),
                    tag: "web".into()
                }
            }
        );
        assert_eq!(
            parse(&args(&["import", "-t", "base", "/x.tar"])).unwrap(),
            Command::Images {
                store: PathBuf::from(DEFAULT_STORE),
                action: ImageAction::Import {
                    file: PathBuf::from("/x.tar"),
                    tag: "base".into()
                }
            }
        );
        for bad in [
            &["build"][..],
            &["build", "-t", "../x"],
            &["build", "-t", "x", "a", "b"],
            &["build", "-t", "x", "--squash"],
            &["import", "base.tar"],
            &["images", "x"],
            &["--store", "rel", "images"],
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn bridge_networking_options() {
        let spec = run(&[
            "run",
            "--rootfs",
            "/r",
            "--net",
            "bridge",
            "--publish",
            "8080:80",
            "--publish",
            "9000:9000",
            "sh",
        ])
        .unwrap();
        assert_eq!(spec.net, Net::Bridge);
        assert_eq!(spec.publish, [(8080, 80), (9000, 9000)]);
        assert!(run(&["run", "--rootfs", "/r", "sh"])
            .unwrap()
            .publish
            .is_empty());
    }
}
