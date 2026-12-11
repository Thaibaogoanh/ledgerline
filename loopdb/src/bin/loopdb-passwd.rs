//! Add an account to a loopdb auth file, or change its password.
//!
//! ```text
//! loopdb-passwd <auth-file> <user> [--superuser | --no-superuser] [--iterations 4096] < password.txt
//! ```
//!
//! The password is read from standard input, never from the command line,
//! where other users could see it in the process list and the shell would
//! keep it in its history. Only a SCRAM verifier is stored. Without
//! `--superuser`/`--no-superuser` an existing account keeps its attribute and
//! a new one is not a superuser. Restart the server to apply the change.

use std::io::{BufRead, IsTerminal};
use std::process::ExitCode;

use loopdb::auth;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut superuser = None;
    args.retain(|a| {
        let flag = match *a {
            "--superuser" => Some(true),
            "--no-superuser" => Some(false),
            _ => None,
        };
        if flag.is_some() {
            superuser = flag;
        }
        flag.is_none()
    });
    let (file, user, iterations) = match args[..] {
        [f, u] => (f, u, Ok(auth::DEFAULT_ITERATIONS)),
        [f, u, "--iterations", n] => (f, u, n.parse()),
        _ => {
            eprintln!(
                "usage: loopdb-passwd <auth-file> <user> [--superuser | --no-superuser] \
                 [--iterations 4096] < password"
            );
            return ExitCode::from(2);
        }
    };
    let Ok(iterations) = iterations else {
        eprintln!("error: --iterations must be a number");
        return ExitCode::from(2);
    };
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("Password for {user} (visible while typing): ");
    }
    let mut line = String::new();
    let result = stdin.lock().read_line(&mut line).and_then(|_| {
        let password = line.trim_end_matches(['\r', '\n']);
        auth::set_password(file.as_ref(), user, password, iterations, superuser)
    });
    match result {
        Ok(()) => {
            println!("updated {user} in {file}; restart the server to apply");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
