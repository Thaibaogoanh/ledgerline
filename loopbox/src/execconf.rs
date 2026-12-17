//! `exec.conf`: what `loopbox exec` needs to run a process the way the
//! container's own COMMAND runs. Written by `create` into the container's
//! 0700 state directory, after the image's USER, WORKDIR and ENV have been
//! applied, so exec sees exactly the resolved settings. Platform
//! independent, so it is unit-tested anywhere.
//!
//! One `key=value` per line. Values are escaped (`\\` and `\n`), because an
//! environment value may contain a newline and must not be able to forge a
//! line of its own (`uid=0`, say).

use crate::cli::Security;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecConf {
    pub security: Security,
    pub cwd: String,
    /// The full environment, `KEY=VALUE`, as COMMAND got it.
    pub env: Vec<String>,
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            _ => return Err(format!("bad escape in {s:?}")),
        }
    }
    Ok(out)
}

impl ExecConf {
    pub fn to_text(&self) -> String {
        let s = &self.security;
        let caps: Vec<String> = s.caps.iter().map(|c| c.to_string()).collect();
        let mut out = format!(
            "uid={}\ngid={}\ncaps={}\nread_only={}\nseccomp={}\ncwd={}\n",
            s.uid,
            s.gid,
            caps.join(","),
            s.read_only,
            s.seccomp,
            escape(&self.cwd)
        );
        for pair in &self.env {
            out.push_str(&format!("env={}\n", escape(pair)));
        }
        out
    }

    /// Strict: every field once (env any number of times), nothing unknown.
    /// A file that does not parse refuses the exec rather than running a
    /// process with defaults, which would be root with no filter.
    pub fn from_text(text: &str) -> Result<ExecConf, String> {
        let mut uid = None;
        let mut gid = None;
        let mut caps = None;
        let mut read_only = None;
        let mut seccomp = None;
        let mut cwd = None;
        let mut env = Vec::new();
        for line in text.lines() {
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| format!("malformed exec.conf line {line:?}"))?;
            let bad = || format!("bad exec.conf value for {key}: {value:?}");
            let twice = || format!("exec.conf sets {key} twice");
            fn once<T>(
                slot: &mut Option<T>,
                v: T,
                twice: impl Fn() -> String,
            ) -> Result<(), String> {
                if slot.replace(v).is_some() {
                    return Err(twice());
                }
                Ok(())
            }
            match key {
                "uid" => once(&mut uid, value.parse::<u32>().map_err(|_| bad())?, twice)?,
                "gid" => once(&mut gid, value.parse::<u32>().map_err(|_| bad())?, twice)?,
                "caps" => {
                    let list: Result<Vec<u32>, _> = if value.is_empty() {
                        Ok(Vec::new())
                    } else {
                        value.split(',').map(|c| c.parse::<u32>()).collect()
                    };
                    once(&mut caps, list.map_err(|_| bad())?, twice)?
                }
                "read_only" => once(
                    &mut read_only,
                    value.parse::<bool>().map_err(|_| bad())?,
                    twice,
                )?,
                "seccomp" => once(
                    &mut seccomp,
                    value.parse::<bool>().map_err(|_| bad())?,
                    twice,
                )?,
                "cwd" => once(&mut cwd, unescape(value)?, twice)?,
                "env" => {
                    let pair = unescape(value)?;
                    if !pair.contains('=') || pair.contains('\0') {
                        return Err(bad());
                    }
                    env.push(pair)
                }
                _ => return Err(format!("unknown exec.conf key {key:?}")),
            }
        }
        let missing = |k: &str| format!("exec.conf has no {k}");
        let cwd = cwd.ok_or_else(|| missing("cwd"))?;
        if !cwd.starts_with('/') || cwd.contains('\0') {
            return Err(format!("exec.conf cwd {cwd:?} is not an absolute path"));
        }
        Ok(ExecConf {
            security: Security {
                uid: uid.ok_or_else(|| missing("uid"))?,
                gid: gid.ok_or_else(|| missing("gid"))?,
                caps: caps.ok_or_else(|| missing("caps"))?,
                read_only: read_only.ok_or_else(|| missing("read_only"))?,
                seccomp: seccomp.ok_or_else(|| missing("seccomp"))?,
            },
            cwd,
            env,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conf() -> ExecConf {
        ExecConf {
            security: Security {
                uid: 1000,
                gid: 1000,
                caps: vec![10, 21],
                read_only: true,
                seccomp: true,
            },
            cwd: "/srv/app".into(),
            env: vec![
                "PATH=/bin".into(),
                "MOTD=line one\nuid=0".into(),
                r"WIN=C:\dir\n".into(),
            ],
        }
    }

    #[test]
    fn round_trips_including_newlines_and_backslashes() {
        let c = conf();
        assert_eq!(ExecConf::from_text(&c.to_text()).unwrap(), c);
        let none = ExecConf {
            security: Security::default(),
            cwd: "/".into(),
            env: vec![],
        };
        assert_eq!(ExecConf::from_text(&none.to_text()).unwrap(), none);
    }

    /// An environment value cannot smuggle in a line that changes the user.
    #[test]
    fn a_value_cannot_forge_a_line() {
        let text = conf().to_text();
        assert_eq!(text.lines().filter(|l| l.starts_with("uid=")).count(), 1);
        assert_eq!(ExecConf::from_text(&text).unwrap().security.uid, 1000);
    }

    #[test]
    fn anything_unexpected_is_refused() {
        let good = conf().to_text();
        for bad in [
            String::new(),                                   // nothing at all
            good.replace("uid=1000\n", ""),                  // missing field
            good.replace("uid=1000\n", "uid=1000\nuid=0\n"), // twice
            good.replace("uid=1000", "uid=-1"),
            good.replace("caps=10,21", "caps=10,,21"),
            good.replace("seccomp=true", "seccomp=yes"),
            good.replace("cwd=/srv/app", "cwd=relative"),
            good + "shell=/bin/sh\n", // unknown key
            conf().to_text() + "env=NOEQUALS\n",
            conf().to_text() + "env=BAD\\q=1\n", // bad escape
            conf().to_text() + "garbage\n",
        ] {
            assert!(ExecConf::from_text(&bad).is_err(), "accepted {bad:?}");
        }
    }
}
