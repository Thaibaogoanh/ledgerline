//! loopdb server: speaks the PostgreSQL wire protocol.
//!
//! ```text
//! loopdb-server --data ./ledger.db [--listen 127.0.0.1:5433] [--max-connections 64]
//! psql -h 127.0.0.1 -p 5433 -U any
//! ```
//!
//! Authentication is "trust" (anyone who can connect is accepted), so the
//! default listen address is loopback only. Do not expose it on a network
//! until password authentication and TLS exist (see ROADMAP.md).
//!
//! There is no shutdown procedure: killing the process at any time is safe,
//! because every acknowledged commit is already in the fsynced WAL.

use std::net::TcpListener;
use std::process::ExitCode;

use loopdb::pgwire::Server;
use loopdb::{Database, Options};

fn main() -> ExitCode {
    let mut data = None;
    let mut listen = "127.0.0.1:5433".to_string();
    let mut max_connections = 64usize;
    let mut idle_secs = loopdb::pgwire::DEFAULT_IDLE_IN_TRANSACTION.as_secs();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| usage(&format!("{name} needs a value")))
        };
        match a.as_str() {
            "--data" => data = Some(value("--data")),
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
            "-h" | "--help" => usage(""),
            other => usage(&format!("unknown argument {other}")),
        }
    }
    let data = data.unwrap_or_else(|| usage("--data is required"));

    let db = match Database::open(&data, Options::default()) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("cannot open {data}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let st = db.stats();
    let listener = match TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "loopdb listening on {} (data {data}, {} pages, {} WAL bytes discarded at open)",
        listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or(listen),
        st.db_size_pages,
        st.wal_bytes_discarded_at_open
    );
    let server = Server::new(db, max_connections)
        .idle_in_transaction_timeout(std::time::Duration::from_secs(idle_secs.max(1)));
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
        "usage: loopdb-server --data <file> [--listen 127.0.0.1:5433] [--max-connections 64] [--idle-in-transaction-timeout-secs 30]"
    );
    std::process::exit(2)
}
