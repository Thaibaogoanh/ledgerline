//! The server program itself: what it refuses to start with, and the password
//! tool that feeds it.

mod common;

use common::TempDir;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Output, Stdio};

fn passwd(args: &[&str], stdin: &str) -> Output {
    let mut p = Command::new(env!("CARGO_BIN_EXE_loopdb-passwd"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = p.stdin.take().unwrap().write_all(stdin.as_bytes());
    p.wait_with_output().unwrap()
}

/// Start the server; Ok is its first line (it is then killed), Err its stderr.
fn serve(args: &[&str]) -> Result<String, String> {
    let mut p = Command::new(env!("CARGO_BIN_EXE_loopdb-server"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(p.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = p.kill();
    let out = p.wait_with_output().unwrap();
    if line.is_empty() {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    } else {
        Ok(line)
    }
}

#[test]
fn the_server_refuses_unsafe_configurations() {
    let dir = TempDir::new("server-bin");
    let path = |n: &str| dir.path().join(n).to_str().unwrap().to_string();
    let (data, auth) = (path("s.db"), path("users.auth"));
    let local = ["--data", &data, "--listen", "127.0.0.1:0"];
    let with_auth = |listen: &str| {
        let args = ["--data", &data, "--listen", listen, "--auth-file", &auth];
        serve(&args)
    };

    assert!(serve(&local).unwrap().contains("auth trust"));
    let e = serve(&["--data", &data, "--listen", "0.0.0.0:0"]).unwrap_err();
    assert!(e.contains("refusing to listen"), "{e}");
    // A configured but unusable auth file must never fall back to trust.
    assert!(with_auth("127.0.0.1:0").is_err(), "missing file");
    std::fs::write(&auth, "").unwrap();
    assert!(with_auth("127.0.0.1:0").is_err(), "empty file");
    std::fs::write(&auth, "alice:plaintext-pw\n").unwrap();
    let e = with_auth("127.0.0.1:0").unwrap_err();
    assert!(e.contains("line 1") && !e.contains("plaintext-pw"), "{e}");

    std::fs::remove_file(&auth).unwrap();
    assert!(passwd(&[&auth, "alice"], "pw-one\r\n").status.success());
    assert!(with_auth("127.0.0.1:0").unwrap().contains("SCRAM-SHA-256"));
}

#[test]
fn the_password_tool_keeps_other_accounts_and_no_plain_text() {
    let dir = TempDir::new("passwd-bin");
    let file = dir.path().join("users.auth");
    let f = file.to_str().unwrap();
    std::fs::write(&file, "# production accounts\n").unwrap();
    assert!(passwd(&[f, "alice"], "pw-one\n").status.success());
    assert!(passwd(&[f, "bob"], "pw-two\n").status.success());
    let before = std::fs::read_to_string(&file).unwrap();
    let out = passwd(&[f, "alice", "--iterations", "8192"], "pw-three");
    assert!(out.status.success());
    let after = std::fs::read_to_string(&file).unwrap();

    let line = |s: &str, u: &str| s.lines().find(|l| l.starts_with(u)).unwrap().to_string();
    assert!(after.starts_with("# production accounts\n"));
    assert_eq!(after.lines().count(), 3);
    assert_eq!(line(&before, "bob:"), line(&after, "bob:"));
    assert!(line(&after, "alice:").starts_with("alice:SCRAM-SHA-256$8192:"));
    assert!(!after.contains("pw-"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("pw-three"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    for (user, pw) in [
        ("al:ice", "x"),
        ("", "x"),
        ("carol", ""),
        ("carol", "kh\u{f3}a"),
    ] {
        assert!(!passwd(&[f, user], pw).status.success(), "{user:?} {pw:?}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after);
}
