//! loopdb — a small relational database written from scratch.
//!
//! Layers, bottom to top (each has a document in `docs/loopdb/`):
//!
//! | Module   | Responsibility |
//! |----------|----------------|
//! | `fileio` | positioned reads/writes, directory fsync |
//! | `page`   | 8 KiB pages with checksums |
//! | `wal`    | write-ahead log of page images, crash recovery |
//! | `cache`  | shared page cache (CLOCK) |
//! | `db`     | snapshots, single writer, commit, checkpoint |
//! | `store`  | the page interface transactions offer to data structures |
//! | `btree`  | ordered key/value B+tree |
//! | `sql`    | SQL: parser, planner, executor, sessions |
//! | `pgwire` | PostgreSQL wire protocol server |

pub mod btree;
mod cache;
mod crc32;
pub mod db;
pub mod error;
pub mod fileio;
pub mod page;
pub mod pgwire;
pub mod sql;
pub mod store;
mod wal;

pub use btree::{BTree, MAX_CELL};
pub use cache::CacheStats;
pub use db::{wal_path_for, Database, Options, ReadTxn, Snapshot, Stats, WriteTxn, CATALOG_ROOT};
pub use error::{Error, Result};
pub use page::{PageId, PAGE_SIZE};
pub use store::{PageRead, PageWrite};
