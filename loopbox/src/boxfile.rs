//! The Boxfile language and the image manifest. Platform independent, so
//! both are unit-tested anywhere.
//!
//! ```text
//! # comments and blank lines are ignored
//! FROM scratch                 # or a tag, or sha256:<digest>
//! COPY bin/server /bin/        # one layer per COPY; sources are in the context
//! ENV LOG_LEVEL=info
//! USER 1000:1000
//! WORKDIR /srv
//! ENTRYPOINT ["/bin/server", "--port", "8080"]
//! ```
//!
//! There is no RUN: a build never executes anything, so it needs no
//! container, no network and no root, and its output depends only on the
//! files in the context. That is most of what makes it reproducible.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Copy { sources: Vec<String>, dest: String },
    Env(String),
    User(String),
    Workdir(String),
    Entrypoint(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boxfile {
    /// `None` for scratch.
    pub from: Option<String>,
    pub steps: Vec<Step>,
}

pub fn parse(text: &str) -> Result<Boxfile, String> {
    let mut from = None;
    let mut steps = Vec::new();
    let mut seen_from = false;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |msg: String| format!("Boxfile line {}: {msg}", index + 1);
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        if !seen_from && word != "FROM" {
            return Err(at("the first instruction must be FROM".into()));
        }
        match word {
            "FROM" => {
                if seen_from {
                    return Err(at("only one FROM".into()));
                }
                seen_from = true;
                if rest.is_empty() || rest.contains(char::is_whitespace) {
                    return Err(at("FROM takes one image: scratch, a tag or a digest".into()));
                }
                if rest != "scratch" {
                    from = Some(rest.to_string());
                }
            }
            "COPY" => {
                let words: Vec<String> = rest.split_whitespace().map(String::from).collect();
                if words.len() < 2 {
                    return Err(at("COPY needs a source and a destination".into()));
                }
                let (dest, sources) = words.split_last().expect("two or more");
                if !dest.starts_with('/') {
                    return Err(at(format!("COPY destination {dest:?} must be absolute")));
                }
                for source in sources {
                    if source.starts_with('/') || source.split('/').any(|p| p == "..") {
                        return Err(at(format!(
                            "COPY source {source:?} must be a relative path inside the context"
                        )));
                    }
                }
                steps.push(Step::Copy {
                    sources: sources.to_vec(),
                    dest: dest.clone(),
                });
            }
            "ENV" => {
                let ok = rest
                    .split_once('=')
                    .is_some_and(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace));
                if !ok {
                    return Err(at("ENV needs KEY=VALUE".into()));
                }
                steps.push(Step::Env(rest.to_string()));
            }
            "USER" => {
                let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                let ok = match rest.split_once(':') {
                    Some((u, g)) => numeric(u) && numeric(g),
                    None => numeric(rest),
                };
                if !ok {
                    return Err(at("USER needs UID or UID:GID as numbers".into()));
                }
                steps.push(Step::User(rest.to_string()));
            }
            "WORKDIR" => {
                if !rest.starts_with('/') {
                    return Err(at("WORKDIR must be an absolute path".into()));
                }
                steps.push(Step::Workdir(rest.to_string()));
            }
            "ENTRYPOINT" => {
                let argv = parse_string_array(rest).map_err(at)?;
                if argv.is_empty() {
                    return Err(at("ENTRYPOINT needs at least the program".into()));
                }
                steps.push(Step::Entrypoint(argv));
            }
            other => return Err(at(format!("unknown instruction {other:?}"))),
        }
    }
    if !seen_from {
        return Err("Boxfile has no FROM".into());
    }
    Ok(Boxfile { from, steps })
}

/// `["a", "b c", "d\"e"]`: the JSON string-array form ("exec form"), so
/// arguments may hold spaces without any shell being involved. Escapes:
/// `\"`, `\\`, `\n`, `\t`.
fn parse_string_array(text: &str) -> Result<Vec<String>, String> {
    let bad = || format!("ENTRYPOINT must look like [\"prog\", \"arg\"], not {text}");
    let inner = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(bad)?;
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None if out.is_empty() => return Ok(out),
            Some('"') => {}
            _ => return Err(bad()),
        }
        let mut item = String::new();
        loop {
            match chars.next().ok_or_else(bad)? {
                '"' => break,
                '\\' => item.push(match chars.next().ok_or_else(bad)? {
                    '"' => '"',
                    '\\' => '\\',
                    'n' => '\n',
                    't' => '\t',
                    _ => return Err(bad()),
                }),
                c => item.push(c),
            }
        }
        if item.contains('\0') {
            return Err(bad());
        }
        out.push(item);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => return Ok(out),
            Some(',') => {}
            _ => return Err(bad()),
        }
    }
}

/// What an image is: its layers (bottom first) and how to run it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub layers: Vec<String>,
    pub env: Vec<String>,
    /// `UID` or `UID:GID`; empty means root.
    pub user: String,
    /// Empty means `/`.
    pub workdir: String,
    pub entrypoint: Vec<String>,
}

const MAGIC: &str = "loopbox-image 1";

impl Manifest {
    /// One `key value` per line. Values cannot hold a newline: ENV values
    /// and entrypoint arguments with one are refused when building.
    pub fn to_text(&self) -> Result<String, String> {
        let mut out = format!("{MAGIC}\n");
        let mut line = |key: &str, value: &str| -> Result<(), String> {
            if value.contains('\n') {
                return Err(format!("{key} value {value:?} contains a newline"));
            }
            out.push_str(key);
            out.push(' ');
            out.push_str(value);
            out.push('\n');
            Ok(())
        };
        for layer in &self.layers {
            line("layer", layer)?;
        }
        for env in &self.env {
            line("env", env)?;
        }
        if !self.user.is_empty() {
            line("user", &self.user)?;
        }
        if !self.workdir.is_empty() {
            line("workdir", &self.workdir)?;
        }
        for arg in &self.entrypoint {
            line("entrypoint", arg)?;
        }
        Ok(out)
    }

    pub fn from_text(text: &str) -> Result<Manifest, String> {
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err("not a loopbox image manifest".into());
        }
        let mut m = Manifest::default();
        for line in lines {
            let (key, value) = line.split_once(' ').ok_or("malformed manifest line")?;
            match key {
                "layer" => {
                    if !crate::sha256::is_digest(value) {
                        return Err(format!("bad layer digest {value:?}"));
                    }
                    m.layers.push(value.into());
                }
                "env" => m.env.push(value.into()),
                "user" => m.user = value.into(),
                "workdir" => m.workdir = value.into(),
                "entrypoint" => m.entrypoint.push(value.into()),
                _ => return Err(format!("unknown manifest key {key:?}")),
            }
        }
        Ok(m)
    }

    /// Applies a config step (anything but COPY).
    pub fn apply(&mut self, step: &Step) {
        match step {
            Step::Env(pair) => {
                let key = pair.split_once('=').map_or(pair.as_str(), |(k, _)| k);
                self.env
                    .retain(|e| e.split_once('=').is_none_or(|(k, _)| k != key));
                self.env.push(pair.clone());
            }
            Step::User(user) => self.user = user.clone(),
            Step::Workdir(dir) => self.workdir = dir.clone(),
            Step::Entrypoint(argv) => self.entrypoint = argv.clone(),
            Step::Copy { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_instruction() {
        let b = parse(
            "# a comment\n\nFROM base\nCOPY bin lib /opt/\nENV A=1\nUSER 1000:50\nWORKDIR /srv\nENTRYPOINT [\"/bin/sh\", \"-c\", \"echo \\\"hi\\\"\"]\n",
        )
        .unwrap();
        assert_eq!(b.from.as_deref(), Some("base"));
        assert_eq!(
            b.steps,
            [
                Step::Copy {
                    sources: vec!["bin".into(), "lib".into()],
                    dest: "/opt/".into()
                },
                Step::Env("A=1".into()),
                Step::User("1000:50".into()),
                Step::Workdir("/srv".into()),
                Step::Entrypoint(vec!["/bin/sh".into(), "-c".into(), "echo \"hi\"".into()]),
            ]
        );
        assert_eq!(parse("FROM scratch").unwrap().from, None);
    }

    #[test]
    fn rejects_bad_boxfiles() {
        for bad in [
            "",
            "COPY a /b",
            "FROM scratch\nFROM scratch",
            "FROM a b",
            "FROM scratch\nRUN make",
            "FROM scratch\nCOPY a",
            "FROM scratch\nCOPY a b",
            "FROM scratch\nCOPY ../secret /x",
            "FROM scratch\nCOPY /etc/passwd /x",
            "FROM scratch\nENV novalue",
            "FROM scratch\nENV =x",
            "FROM scratch\nUSER root",
            "FROM scratch\nWORKDIR srv",
            "FROM scratch\nENTRYPOINT /bin/sh -c x",
            "FROM scratch\nENTRYPOINT []",
            "FROM scratch\nENTRYPOINT [\"a\" \"b\"]",
            "FROM scratch\nENTRYPOINT [\"a\",]",
            "FROM scratch\nENTRYPOINT [\"a\\q\"]",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn manifest_round_trips_and_is_strict() {
        let m = Manifest {
            layers: vec![format!("sha256:{}", "a".repeat(64))],
            env: vec!["A=1".into(), "B=two words".into()],
            user: "1000:1000".into(),
            workdir: "/srv".into(),
            entrypoint: vec!["/bin/sh".into(), "-c".into(), "echo a b".into()],
        };
        assert_eq!(Manifest::from_text(&m.to_text().unwrap()), Ok(m.clone()));
        let mut newline = m.clone();
        newline.entrypoint.push("a\nlayer x".into());
        assert!(newline.to_text().is_err());
        assert!(Manifest::from_text("layer x\n").is_err());
        assert!(Manifest::from_text("loopbox-image 1\nlayer ../../etc\n").is_err());
        assert!(Manifest::from_text("loopbox-image 1\nsurprise 1\n").is_err());
    }

    #[test]
    fn env_overrides_by_key() {
        let mut m = Manifest::default();
        for pair in ["A=1", "B=2", "A=3"] {
            m.apply(&Step::Env(pair.into()));
        }
        assert_eq!(m.env, ["B=2", "A=3"]);
    }
}
