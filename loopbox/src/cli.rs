//! Command-line parsing. Platform independent, so it is unit-tested anywhere.

use std::path::PathBuf;

pub const USAGE: &str = "\
usage: loopbox run --rootfs DIR [options] [--] COMMAND [ARG]...

Runs COMMAND in a new container: its own PID, mount, UTS and IPC
namespaces, a private network namespace unless --net host, and DIR as /.
Needs root.

options:
  --rootfs DIR        directory that becomes / inside the container (required)
  --hostname NAME     hostname inside the container (default: loopbox)
  --net none|host     none: own network namespace with only lo (default)
                      host: share the host's network namespace
  --env KEY=VALUE     add or override an environment variable (repeatable)
  --cwd DIR           working directory inside the container (default: /)
  --name NAME         container name, also its cgroup (default: box-<pid>)
  --memory SIZE       memory limit, e.g. 64m or 1g; no swap. Going over it
                      kills the whole container (OOM)
  --cpus N            CPU limit in cores, e.g. 0.5 or 2 (at least 0.01)
  --pids N            most processes and threads the container may have

exit status: the command's, 128 + N if it died from signal N,
125 if the container could not be set up, 126 if COMMAND could not be
executed, 127 if it was not found.";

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
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunSpec {
    pub rootfs: PathBuf,
    pub hostname: String,
    pub net: Net,
    /// `KEY=VALUE` pairs given with --env, in order.
    pub env: Vec<String>,
    pub cwd: String,
    /// `None`: loopbox picks `box-<its pid>`.
    pub name: Option<String>,
    pub limits: Limits,
    pub argv: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run(RunSpec),
    Help,
    Version,
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => Ok(Command::Help),
        Some("-V" | "--version") => Ok(Command::Version),
        Some("run") => parse_run(&args[1..]).map(Command::Run),
        Some(other) => Err(format!("unknown command {other:?}")),
    }
}

fn parse_run(args: &[String]) -> Result<RunSpec, String> {
    let mut rootfs = None;
    let mut hostname = "loopbox".to_string();
    let mut net = Net::None;
    let mut env = Vec::new();
    let mut cwd = "/".to_string();
    let mut name = None;
    let mut limits = Limits::default();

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
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--rootfs" => rootfs = Some(PathBuf::from(value)),
            "--hostname" => {
                check_hostname(value)?;
                hostname = value.clone();
            }
            "--net" => {
                net = match value.as_str() {
                    "none" => Net::None,
                    "host" => Net::Host,
                    _ => return Err(format!("--net must be none or host, not {value:?}")),
                }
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
            }
            "--name" => {
                check_name(value)?;
                name = Some(value.clone());
            }
            "--memory" => limits.memory_bytes = Some(parse_size(value)?),
            "--cpus" => limits.milli_cpus = Some(parse_cpus(value)?),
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
    if argv.is_empty() {
        return Err("missing COMMAND".into());
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return Err("COMMAND and its arguments cannot contain a NUL byte".into());
    }
    let rootfs = rootfs.ok_or("--rootfs is required")?;
    Ok(RunSpec {
        rootfs,
        hostname,
        net,
        env,
        cwd,
        name,
        limits,
        argv,
    })
}

/// A container name doubles as a cgroup directory name, so it must be a
/// single, harmless path component: no `/`, no `..`, no leading dot.
fn check_name(name: &str) -> Result<(), String> {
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
fn parse_size(value: &str) -> Result<u64, String> {
    let bad = || format!("--memory needs a size like 512k, 64m or 1g, not {value:?}");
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
    // Below a megabyte the container cannot even start its init.
    if bytes < 1 << 20 {
        return Err(format!("--memory must be at least 1m, not {value:?}"));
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
            Command::Run(spec) => Ok(spec),
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let spec = run(&["run", "--rootfs", "/r", "sh", "-c", "echo hi"]).unwrap();
        assert_eq!(spec.rootfs, PathBuf::from("/r"));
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
            &["run", "--rootfs", "/r", "--net", "bridge", "sh"],
            &["run", "--rootfs", "/r", "--env", "NOEQUALS", "sh"],
            &["run", "--rootfs", "/r", "--env", "=v", "sh"],
            &["run", "--rootfs", "/r", "--cwd", "relative", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "-bad", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "a..b", "sh"],
            &["run", "--rootfs", "/r", "--hostname", "has space", "sh"],
            &["run", "--rootfs", "/r", "--bogus", "1", "sh"],
            &["run", "--rootfs", "/r", "sh", "a\0b"],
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
        assert_eq!(parse_size("1m"), Ok(1 << 20));
        assert_eq!(parse_size("2G"), Ok(2 << 30));
        assert_eq!(parse_size("2048k"), Ok(2 << 20));
        assert_eq!(parse_size("1048576"), Ok(1 << 20));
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
            assert!(parse_size(bad).is_err(), "accepted {bad:?}");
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
    fn help_and_version() {
        assert_eq!(parse(&[]).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--version"])).unwrap(), Command::Version);
    }
}
