//! What a container's `state` file says, and how to read it back.
//!
//! One `key=value` line per field, written whole to a temporary file and
//! renamed over the old one, so a reader sees either the old state or the
//! new one, never half of each. No JSON: loopbox has no dependencies, and a
//! format this small needs no parser beyond `split_once('=')`.
//!
//! The file alone cannot be trusted to say "running": the monitor that
//! would write "stopped" may have been killed with SIGKILL. Liveness comes
//! from a lock instead (see `lifecycle`), and [`effective`] combines both.
//! Platform independent, so it is unit-tested anywhere.

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    /// `create` is still setting the container up.
    #[default]
    Creating,
    /// Set up; COMMAND is waiting for `start`.
    Created,
    Running,
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Creating => "creating",
            Status::Created => "created",
            Status::Running => "running",
            Status::Stopped => "stopped",
        }
    }

    fn parse(value: &str) -> Option<Status> {
        [
            Status::Creating,
            Status::Created,
            Status::Running,
            Status::Stopped,
        ]
        .into_iter()
        .find(|s| s.as_str() == value)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub status: Status,
    /// COMMAND and its arguments, for display only.
    pub command: String,
    /// The host-side monitor process, the parent of init.
    pub monitor_pid: Option<i32>,
    /// init's pid as the host sees it.
    pub init_pid: Option<i32>,
    /// Inode number of the container's cgroup directory. Names can be
    /// reused once a cgroup is gone; this number tells our cgroup apart
    /// from a newer one with the same name.
    pub cgroup_id: Option<u64>,
    pub cgroup_removed: bool,
    /// Seconds since the Unix epoch.
    pub created: u64,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub exit_code: Option<i32>,
    pub oom_killed: bool,
    /// Address on the bridge (`--net bridge` only).
    pub ip: Option<std::net::Ipv4Addr>,
}

impl State {
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let mut line = |key: &str, value: String| {
            let _ = writeln!(out, "{key}={value}");
        };
        line("status", self.status.as_str().into());
        line("command", one_line(&self.command));
        let opt = |v: Option<String>| v.unwrap_or_default();
        line("monitor_pid", opt(self.monitor_pid.map(|v| v.to_string())));
        line("init_pid", opt(self.init_pid.map(|v| v.to_string())));
        line("cgroup_id", opt(self.cgroup_id.map(|v| v.to_string())));
        line("cgroup_removed", self.cgroup_removed.to_string());
        line("created", self.created.to_string());
        line("started", opt(self.started.map(|v| v.to_string())));
        line("finished", opt(self.finished.map(|v| v.to_string())));
        line("exit_code", opt(self.exit_code.map(|v| v.to_string())));
        line("oom_killed", self.oom_killed.to_string());
        line("ip", opt(self.ip.map(|v| v.to_string())));
        out
    }

    /// Unknown keys are skipped (a newer loopbox may add some); a bad value
    /// is an error rather than a silent default.
    pub fn from_text(text: &str) -> Result<State, String> {
        let mut state = State::default();
        let mut saw_status = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!("malformed state line {line:?}"));
            };
            let bad = || format!("bad value for {key}: {value:?}");
            fn num<T: std::str::FromStr>(v: &str) -> Option<Option<T>> {
                if v.is_empty() {
                    Some(None)
                } else {
                    v.parse().ok().map(Some)
                }
            }
            match key {
                "status" => {
                    state.status = Status::parse(value).ok_or_else(bad)?;
                    saw_status = true;
                }
                "command" => state.command = value.to_string(),
                "monitor_pid" => state.monitor_pid = num(value).ok_or_else(bad)?,
                "init_pid" => state.init_pid = num(value).ok_or_else(bad)?,
                "cgroup_id" => state.cgroup_id = num(value).ok_or_else(bad)?,
                "cgroup_removed" => state.cgroup_removed = value.parse().map_err(|_| bad())?,
                "created" => state.created = value.parse().map_err(|_| bad())?,
                "started" => state.started = num(value).ok_or_else(bad)?,
                "finished" => state.finished = num(value).ok_or_else(bad)?,
                "exit_code" => state.exit_code = num(value).ok_or_else(bad)?,
                "oom_killed" => state.oom_killed = value.parse().map_err(|_| bad())?,
                "ip" if value.is_empty() => state.ip = None,
                "ip" => state.ip = Some(value.parse().map_err(|_| bad())?),
                _ => {}
            }
        }
        if saw_status {
            Ok(state)
        } else {
            Err("state has no status line".into())
        }
    }
}

/// What a reader should believe, given the file and whether the monitor
/// still holds its lock. `lost` means the monitor died without recording
/// how the container ended (it was killed, or the machine lost power), so
/// the exit status is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effective {
    pub status: Status,
    pub lost: bool,
}

pub fn effective(state: &State, monitor_alive: bool) -> Effective {
    match (state.status, monitor_alive) {
        (Status::Stopped, _) => Effective {
            status: Status::Stopped,
            lost: false,
        },
        (status, true) => Effective {
            status,
            lost: false,
        },
        // Nobody holds the lock, yet the file never got to "stopped".
        (_, false) => Effective {
            status: Status::Stopped,
            lost: true,
        },
    }
}

/// Arguments joined with spaces; control characters (a newline would break
/// the file format) shown as '?'.
pub fn command_line(argv: &[String]) -> String {
    one_line(&argv.join(" "))
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> State {
        State {
            status: Status::Stopped,
            command: "sh -c exit 3".into(),
            monitor_pid: Some(41),
            init_pid: Some(42),
            cgroup_id: Some(1 << 40),
            cgroup_removed: true,
            created: 1_700_000_000,
            started: Some(1_700_000_001),
            finished: Some(1_700_000_002),
            exit_code: Some(137),
            oom_killed: true,
            ip: Some(std::net::Ipv4Addr::new(10, 88, 0, 7)),
        }
    }

    #[test]
    fn round_trips() {
        for state in [full(), State::default()] {
            assert_eq!(State::from_text(&state.to_text()), Ok(state));
        }
    }

    #[test]
    fn rejects_garbage_and_skips_unknown_keys() {
        assert!(State::from_text("").is_err());
        assert!(State::from_text("status=paused\n").is_err());
        assert!(State::from_text("status=running\ninit_pid=x\n").is_err());
        assert!(State::from_text("status=running\nno equals sign\n").is_err());
        let state = State::from_text("status=running\nfuture_key=1\n").unwrap();
        assert_eq!(state.status, Status::Running);
    }

    #[test]
    fn a_command_cannot_break_the_format() {
        let mut state = full();
        state.command = command_line(&["sh".into(), "-c".into(), "a\nstatus=running".into()]);
        let back = State::from_text(&state.to_text()).unwrap();
        assert_eq!(back.status, Status::Stopped);
        assert_eq!(back.command, "sh -c a?status=running");
    }

    #[test]
    fn a_dead_monitor_means_stopped_and_lost() {
        let mut state = full();
        for status in [Status::Creating, Status::Created, Status::Running] {
            state.status = status;
            let alive = effective(&state, true);
            assert_eq!((alive.status, alive.lost), (status, false));
            let dead = effective(&state, false);
            assert_eq!((dead.status, dead.lost), (Status::Stopped, true));
        }
        state.status = Status::Stopped;
        for alive in [true, false] {
            let e = effective(&state, alive);
            assert_eq!((e.status, e.lost), (Status::Stopped, false));
        }
    }
}
