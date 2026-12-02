//! Error type shared by every layer of loopdb.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// An operating-system I/O call failed (read, write, fsync, ...).
    Io(io::Error),
    /// On-disk data failed validation (checksum, magic number, bounds).
    Corrupt(String),
    /// A key/value pair does not fit in a B+tree cell.
    TooLarge { size: usize, max: usize },
    /// Another write transaction held the single writer slot for too long.
    Busy,
    /// A previous fsync failed; the database refuses further writes.
    Poisoned,
    /// SQL parse, bind or execution error, with a PostgreSQL SQLSTATE code.
    Sql { code: &'static str, message: String },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn sql(code: &'static str, message: impl Into<String>) -> Self {
        Error::Sql {
            code,
            message: message.into(),
        }
    }

    /// PostgreSQL SQLSTATE for this error (used by the wire protocol).
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Error::Sql { code, .. } => code,
            Error::Busy => "55P03",                    // lock_not_available
            Error::TooLarge { .. } => "54000",         // program_limit_exceeded
            Error::Corrupt(_) => "XX001",              // data_corrupted
            Error::Poisoned | Error::Io(_) => "58030", // io_error
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Corrupt(m) => write!(f, "corruption detected: {m}"),
            Error::TooLarge { size, max } => {
                write!(f, "entry of {size} bytes exceeds the {max}-byte cell limit")
            }
            Error::Busy => write!(f, "timed out waiting for the write lock"),
            Error::Poisoned => write!(f, "database is read-only after a failed fsync"),
            Error::Sql { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
