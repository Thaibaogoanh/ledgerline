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

exit status: the command's, 128 + N if it died from signal N,
125 if the container could not be set up, 126 if COMMAND could not be
executed, 127 if it was not found.";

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
        argv,
    })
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
    fn help_and_version() {
        assert_eq!(parse(&[]).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["--version"])).unwrap(), Command::Version);
    }
}
