//! loopdb server: speaks the PostgreSQL wire protocol.
//!
//! ```text
//! loopdb-passwd ./users.auth alice          # reads the password from stdin
//! loopdb-server --data ./ledger.db --auth-file ./users.auth [--listen 127.0.0.1:5433]
//! psql -h 127.0.0.1 -p 5433 -U alice
//! ```
//!
//! Without --auth-file, anyone who can connect is accepted ("trust"), and the
//! server refuses to listen on anything but loopback. With it, clients log in
//! with SCRAM-SHA-256. There is no TLS here (put loopdb-tls in front, see
//! docs/loopdb/15-tls.md): passwords are safe from eavesdroppers,
//! queries and results are not. The auth file is read once, at startup.
//! Accounts marked `superuser` in it may do everything; the others only what
//! was granted (docs/loopdb/13-privileges.md).
//!
//! There is no shutdown procedure: killing the process at any time is safe,
//! because every acknowledged commit is already in the fsynced WAL. For the
//! same reason the server exits (non-zero) if a thread panics while changing
//! shared state: run it under a supervisor that restarts it, and recovery
//! rebuilds memory from the files (docs/loopdb/14-panic-safety.md).

use std::net::TcpListener;
use std::process::ExitCode;

use loopdb::auth::{self, Users};
use loopdb::pgwire::Server;
use loopdb::{Database, Options};

fn main() -> ExitCode {
    let mut data = None;
    let mut auth_file: Option<String> = None;
    let mut listen = "127.0.0.1:5433".to_string();
    let mut max_connections = 64usize;
    let mut idle_secs = loopdb::pgwire::DEFAULT_IDLE_IN_TRANSACTION.as_secs();
    let mut opts = Options::default();
    let mut optimistic = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| usage(&format!("{name} needs a value")))
        };
        match a.as_str() {
            "--data" => data = Some(value("--data")),
            "--optimistic-txn" => optimistic = true,
            // Measurement only: replay every overtaken commit (loopdb 26 §5.1).
            "--optimistic-replay-only" => opts.optimistic_page_check = false,
            "--auth-file" => auth_file = Some(value("--auth-file")),
            "--listen" => listen = value("--listen"),
            "--max-connections" => {
                max_connections = value("--max-connections")
                    .parse()
                    .unwrap_or_else(|_| usage("--max-connections must be a number"))
            }
            "--idle-in-transaction-timeout-secs" => {
                idle_secs = value("--idle-in-transaction-timeout-secs")
                    .parse()
                    .unwrap_or_else(|_| usage("timeout must be a number of seconds"))
            }
            // The page cache, like PostgreSQL's shared_buffers: a scan of a
            // table larger than it reads the file again (docs/loopdb/23).
            "--cache-mib" => {
                let mib: usize = value("--cache-mib")
                    .parse()
                    .unwrap_or_else(|_| usage("--cache-mib must be a number"));
                opts.cache_pages = (mib * 1024 * 1024 / loopdb::page::PAGE_SIZE).max(16);
            }
            // Group commit: the leader waits this long before its fsync when
            // enough other writers are open (docs/kernel/03 §11).
            "--commit-delay-us" => {
                let us: u64 = value("--commit-delay-us")
                    .parse()
                    .unwrap_or_else(|_| usage("--commit-delay-us must be a number"));
                opts.commit_delay = std::time::Duration::from_micros(us);
            }
            "--commit-siblings" => {
                opts.commit_siblings = value("--commit-siblings")
                    .parse()
                    .unwrap_or_else(|_| usage("--commit-siblings must be a number"));
            }
            "-h" | "--help" => usage(""),
            other => usage(&format!("unknown argument {other}")),
        }
    }
    let data = data.unwrap_or_else(|| usage("--data is required"));

    let users = match &auth_file {
        None => None,
        Some(path) => match Users::load(path.as_ref()) {
            Ok(u) => {
                if !u.any_superuser() {
                    eprintln!(
                        "warning: no superuser in {path}: nobody can create tables or grant \
                         privileges (loopdb-passwd {path} <user> --superuser)"
                    );
                }
                Some(u)
            }
            Err(e) => {
                eprintln!("cannot use auth file {path}: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let listener = match TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Judge the address actually bound, not the text: names resolve to anything.
    if !listener.local_addr().is_ok_and(|a| a.ip().is_loopback()) {
        if users.is_none() {
            eprintln!("refusing to listen on {listen} without --auth-file: anyone could log in");
            return ExitCode::FAILURE;
        }
        eprintln!(
            "warning: no TLS, so queries and results cross the network in clear text; \
             listen on loopback and put loopdb-tls in front (docs/loopdb/15-tls.md)"
        );
    }

    let db = match Database::open(&data, opts) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("cannot open {data}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let st = db.stats();
    println!(
        "loopdb listening on {} (data {data}, {} pages, {} WAL bytes discarded at open, auth {})",
        listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or(listen),
        st.db_size_pages,
        st.wal_bytes_discarded_at_open,
        if users.is_some() {
            auth::MECHANISM
        } else {
            "trust"
        }
    );
    let mut server = Server::new(db, max_connections)
        .idle_in_transaction_timeout(std::time::Duration::from_secs(idle_secs.max(1)))
        .optimistic_transactions(optimistic);
    if let Some(u) = users {
        server = server.users(u);
    }
    match server.serve(listener) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage(msg: &str) -> ! {
    if !msg.is_empty() {
        eprintln!("error: {msg}");
    }
    eprintln!(
        "usage: loopdb-server --data <file> [--auth-file <file>] [--listen 127.0.0.1:5433] [--max-connections 64] [--idle-in-transaction-timeout-secs 30] [--cache-mib 32] [--commit-delay-us 0] [--commit-siblings 5] [--optimistic-txn [--optimistic-replay-only]]"
    );
    std::process::exit(2)
}
