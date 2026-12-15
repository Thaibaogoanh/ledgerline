//! loopbox: a container runtime written from the syscalls up.
//! See docs/loopbox/ for how each piece works and why.

#[cfg(target_os = "linux")]
mod cgroup;
mod cli;
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
mod lifecycle;
#[cfg(target_os = "linux")]
mod probe;
#[cfg(target_os = "linux")]
mod seccomp;
mod state;
#[cfg(target_os = "linux")]
mod sys;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match cli::parse(&args) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("loopbox: {err}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match command {
        cli::Command::Help => {
            println!("{}", cli::USAGE);
            ExitCode::SUCCESS
        }
        cli::Command::Version => {
            println!("loopbox {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        cli::Command::Run(spec) => ExitCode::from(run(&spec) as u8),
        cli::Command::Probe => ExitCode::from(probe() as u8),
        cli::Command::Manage { root, action } => ExitCode::from(manage(&root, action) as u8),
    }
}

#[cfg(target_os = "linux")]
fn manage(root: &std::path::Path, action: cli::Action) -> i32 {
    lifecycle::run(root, action)
}

#[cfg(not(target_os = "linux"))]
fn manage(_root: &std::path::Path, _action: cli::Action) -> i32 {
    eprintln!("loopbox: containers need Linux; this build only parses arguments");
    125
}

#[cfg(target_os = "linux")]
fn run(spec: &cli::RunSpec) -> i32 {
    container::run(spec)
}

#[cfg(target_os = "linux")]
fn probe() -> i32 {
    probe::run()
}

#[cfg(not(target_os = "linux"))]
fn probe() -> i32 {
    eprintln!("loopbox: probe inspects Linux privileges; nothing to do here");
    1
}

#[cfg(not(target_os = "linux"))]
fn run(_spec: &cli::RunSpec) -> i32 {
    eprintln!("loopbox: containers need Linux namespaces; this build only parses arguments");
    125
}
