//! Write-ahead log of full page images (redo-only, SQLite-WAL style).
//!
//! File layout:
//!
//! ```text
//! header (32 bytes)
//!   0  8  magic "LOOPWAL1"
//!   8  4  format version
//!   12 4  page size
//!   16 4  salt-1   } random per WAL generation; frames carrying other
//!   20 4  salt-2   } salts are leftovers from an older generation
//!   24 4  reserved
//!   28 4  CRC-32 of bytes 0..28
//! frame i (24 + PAGE_SIZE bytes) at offset 32 + i * FRAME_SIZE
//!   0  4  page id
//!   4  4  commit marker: 0 for a normal frame; database size in pages for
//!         the last frame of a transaction (the commit frame)
//!   8  4  salt-1
//!   12 4  salt-2
//!   16 4  CRC-32 of frame header bytes 0..16 followed by the page image
//!   20 4  reserved
//!   24 .. page image (already sealed with its own checksum)
//! ```
//!
//! A transaction is durable once its commit frame has been written and the
//! file fsynced. One fsync may cover several transactions (group commit, see
//! docs/loopdb/11-group-commit.md). Recovery keeps every frame up to the last valid commit frame
//! and drops the rest (a torn tail or an uncommitted transaction).
//!
//! A reset (after a checkpoint) does not shrink the file: it writes a header
//! with new salts, fsyncs it, and the next generation overwrites the old
//! frames from the start, because writing over existing blocks is several
//! times cheaper than growing the file (docs/kernel/03 §15). This is safe
//! because of the order: the new header is durable before any new frame is
//! written. After a crash the header on disk is either the new one, and
//! every old frame fails the salt check, or still the old one, and no new
//! frame was written yet: recovery replays the whole old generation, which
//! the main file already holds. (SQLite does the same, `syncHeader`.)
//! Frames of the *current* generation past the valid end are never left
//! behind: open cuts them off and fsyncs before anything is appended,
//! since frame checksums are not chained and a new commit frame written
//! after an old uncommitted frame must not adopt it.

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::fileio::{
    read_exact_at, set_len_traced, sync_parent_dir, sync_traced, write_all_at_traced,
};
use crate::page::{Page, PageId, PAGE_SIZE};
use std::path::PathBuf;

const MAGIC: &[u8; 8] = b"LOOPWAL1";
const VERSION: u32 = 1;
pub const HEADER_SIZE: u64 = 32;
pub const FRAME_HEADER_SIZE: usize = 24;
pub const FRAME_SIZE: u64 = (FRAME_HEADER_SIZE + PAGE_SIZE) as u64;

pub struct Wal {
    file: File,
    path: PathBuf,
    salt: (u32, u32),
    /// Number of committed frames currently in the file.
    frames: u64,
    /// A reset cuts a longer file to this many bytes (`Options::wal_size_limit`).
    size_limit: u64,
}

/// Result of scanning the WAL at open time.
pub struct Recovered {
    /// Page id of each committed frame, in file order.
    pub pages: Vec<PageId>,
    /// Database size recorded by the last commit frame.
    pub db_size: Option<u32>,
    /// Bytes of the current generation dropped from the end of the file (a
    /// torn or uncommitted tail). Frames of older generations left after it
    /// by a reset are cut too, but not counted: they are expected.
    pub discarded_bytes: u64,
}

impl Wal {
    pub fn open(path: &Path, size_limit: u64) -> Result<(Wal, Recovered)> {
        let existed = path.exists();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if !existed {
            sync_parent_dir(path)?;
        }
        let len = file.metadata()?.len();

        let mut hdr = [0u8; HEADER_SIZE as usize];
        let salt = if len >= HEADER_SIZE {
            read_exact_at(&file, &mut hdr, 0)?;
            parse_header(&hdr)
        } else {
            None
        };

        let Some(salt) = salt else {
            // Missing or damaged header: nothing in this file can be trusted
            // as committed (a header is always fsynced before any frame).
            let mut wal = Wal {
                file,
                path: path.to_path_buf(),
                salt: (0, 0),
                frames: 0,
                size_limit,
            };
            // The old salts are unknown: keep none of the old frames.
            wal.restart(true)?;
            return Ok((
                wal,
                Recovered {
                    pages: Vec::new(),
                    db_size: None,
                    discarded_bytes: len,
                },
            ));
        };

        let mut pages = Vec::new();
        let mut pending = Vec::new();
        let mut db_size = None;
        let mut frame = vec![0u8; FRAME_SIZE as usize];
        let mut idx = 0u64;
        // Whether the scan ended on bytes of this generation (a torn or
        // corrupt frame), not on what an older one left behind.
        let mut ours = false;
        let salt_of = |h: &[u8]| {
            let w = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
            (w(8), w(12))
        };
        loop {
            let off = HEADER_SIZE + idx * FRAME_SIZE;
            if off + FRAME_SIZE > len {
                // Partial frame at the end: a torn write.
                if len >= off + 16 {
                    read_exact_at(&file, &mut frame[..16], off)?;
                    ours = salt_of(&frame) == salt;
                }
                break;
            }
            read_exact_at(&file, &mut frame, off)?;
            let Some((page_id, commit)) = check_frame(&frame, salt) else {
                // Checksum or salt mismatch: end of valid log.
                ours = salt_of(&frame) == salt;
                break;
            };
            pending.push(page_id);
            if commit != 0 {
                pages.append(&mut pending);
                db_size = Some(commit);
            }
            idx += 1;
        }

        let frames = pages.len() as u64;
        let committed_len = HEADER_SIZE + frames * FRAME_SIZE;
        let end_of_scan = HEADER_SIZE + idx * FRAME_SIZE;
        let discarded_bytes = if ours {
            len - committed_len
        } else {
            end_of_scan.min(len) - committed_len
        };
        if len > committed_len {
            // Cut the tail so new frames never sit next to stale bytes.
            set_len_traced(&file, path, committed_len)?;
        }
        if len > committed_len || frames > 0 {
            // The frames just accepted may exist only in the OS page cache: a
            // process killed between write and fsync leaves exactly that. They
            // must be on disk before the checkpoint that follows recovery
            // overwrites main-file pages with them.
            sync_traced(&file, path, false)?;
        }

        Ok((
            Wal {
                file,
                path: path.to_path_buf(),
                salt,
                frames,
                size_limit,
            },
            Recovered {
                pages,
                db_size,
                discarded_bytes,
            },
        ))
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Start a new, empty WAL generation with fresh salts.
    ///
    /// Only call this after every committed frame has been copied into the
    /// main database file and that file has been fsynced.
    pub fn reset(&mut self) -> Result<()> {
        self.restart(false)
    }

    /// `reset`; `empty`: also cut the file to nothing, whatever its size.
    fn restart(&mut self, empty: bool) -> Result<()> {
        // salt-1 counts generations, so it never repeats within this file
        // while old frames may still be in it; salt-2 is random (SQLite).
        let salt = (self.salt.0.wrapping_add(1), new_salt().1);
        let mut hdr = [0u8; HEADER_SIZE as usize];
        hdr[0..8].copy_from_slice(MAGIC);
        hdr[8..12].copy_from_slice(&VERSION.to_le_bytes());
        hdr[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        hdr[16..20].copy_from_slice(&salt.0.to_le_bytes());
        hdr[20..24].copy_from_slice(&salt.1.to_le_bytes());
        let crc = crate::crc32::hash(&hdr[0..28]);
        hdr[28..32].copy_from_slice(&crc.to_le_bytes());

        let len = self.file.metadata()?.len();
        if empty || len > self.size_limit {
            let keep = if empty { 0 } else { self.size_limit };
            set_len_traced(&self.file, &self.path, keep)?;
        }
        write_all_at_traced(&self.file, &self.path, &hdr, 0)?;
        // Before any frame of the new generation: see the module comment.
        sync_traced(&self.file, &self.path, false)?;
        self.salt = salt;
        self.frames = 0;
        Ok(())
    }

    /// Append one transaction (its dirty pages, in order) WITHOUT fsync: it is
    /// not durable until a later fsync of this file succeeds.
    /// Returns the file index of the first frame written.
    ///
    /// Each page comes with `crc32::hash` of its bytes (`Page::seal_with_crc`),
    /// which the caller may compute before it takes the WAL: here only the
    /// 16 header bytes are hashed, and joined to it (`frame_crc_from`).
    pub fn append_txn(&mut self, pages: &[(PageId, &Page, u32)], db_size: u32) -> Result<u64> {
        assert!(!pages.is_empty(), "empty commit");
        let mut buf = Vec::with_capacity(pages.len() * FRAME_SIZE as usize);
        for (i, (page_id, page, page_crc)) in pages.iter().enumerate() {
            debug_assert_eq!(*page_crc, crate::crc32::hash(page.as_bytes()));
            let commit = if i + 1 == pages.len() { db_size } else { 0 };
            let mut h = [0u8; FRAME_HEADER_SIZE];
            h[0..4].copy_from_slice(&page_id.to_le_bytes());
            h[4..8].copy_from_slice(&commit.to_le_bytes());
            h[8..12].copy_from_slice(&self.salt.0.to_le_bytes());
            h[12..16].copy_from_slice(&self.salt.1.to_le_bytes());
            let crc = frame_crc_from(&h[0..16], *page_crc);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&h);
            buf.extend_from_slice(page.as_bytes());
        }

        let offset = HEADER_SIZE + self.frames * FRAME_SIZE;
        // One write() for the whole transaction. The fsync, where commit latency
        // comes from, is shared: see `Inner::wait_durable` in db.rs.
        write_all_at_traced(&self.file, &self.path, &buf, offset)?;

        let first = self.frames;
        self.frames += pages.len() as u64;
        Ok(first)
    }

    /// Read the page image stored in frame `idx`.
    pub fn read_page(file: &File, idx: u64) -> Result<Page> {
        let mut page = Page::new();
        let off = HEADER_SIZE + idx * FRAME_SIZE + FRAME_HEADER_SIZE as u64;
        read_exact_at(file, page.as_bytes_mut(), off)?;
        Ok(page)
    }
}

fn parse_header(h: &[u8]) -> Option<(u32, u32)> {
    if &h[0..8] != MAGIC {
        return None;
    }
    let crc = u32::from_le_bytes(h[28..32].try_into().ok()?);
    if crc != crate::crc32::hash(&h[0..28]) {
        return None;
    }
    let version = u32::from_le_bytes(h[8..12].try_into().ok()?);
    let page_size = u32::from_le_bytes(h[12..16].try_into().ok()?);
    if version != VERSION || page_size as usize != PAGE_SIZE {
        return None;
    }
    Some((
        u32::from_le_bytes(h[16..20].try_into().ok()?),
        u32::from_le_bytes(h[20..24].try_into().ok()?),
    ))
}

fn frame_crc(header16: &[u8], page: &[u8]) -> u32 {
    let mut h = crate::crc32::Hasher::new();
    h.update(header16);
    h.update(page);
    h.finalize()
}

/// `frame_crc` when the page's own CRC is already known.
fn frame_crc_from(header16: &[u8], page_crc: u32) -> u32 {
    static PAGE: std::sync::OnceLock<crate::crc32::Combiner> = std::sync::OnceLock::new();
    PAGE.get_or_init(|| crate::crc32::Combiner::new(PAGE_SIZE as u64))
        .combine(crate::crc32::hash(header16), page_crc)
}

fn check_frame(frame: &[u8], salt: (u32, u32)) -> Option<(PageId, u32)> {
    let word = |o: usize| u32::from_le_bytes(frame[o..o + 4].try_into().unwrap());
    if (word(8), word(12)) != salt {
        return None;
    }
    if word(16) != frame_crc(&frame[0..16], &frame[FRAME_HEADER_SIZE..]) {
        return None;
    }
    Some((word(0), word(4)))
}

fn new_salt() -> (u32, u32) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mix = nanos ^ ((std::process::id() as u128) << 64);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    (
        (mix as u32) ^ c.rotate_left(16),
        ((mix >> 32) as u32).wrapping_add(c),
    )
}

#[allow(dead_code)]
fn corrupt(msg: &str) -> Error {
    Error::Corrupt(msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "loopdb-wal-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }

        fn wal(&self) -> PathBuf {
            self.0.join("w-wal")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `n` one-page transactions, page ids `first..first + n`.
    fn commit(wal: &mut Wal, first: PageId, n: u32) {
        for id in first..first + n {
            let mut p = Page::new();
            p.as_bytes_mut()[100] = id as u8;
            let crc = p.seal_with_crc();
            wal.append_txn(&[(id, &p, crc)], id + 1).unwrap();
        }
    }

    fn len(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().len()
    }

    #[test]
    fn a_reset_keeps_the_file_and_the_next_generation_overwrites_it() {
        let d = Dir::new("keep");
        let (mut wal, _) = Wal::open(&d.wal(), 64 << 20).unwrap();
        commit(&mut wal, 2, 5);
        let full = len(&d.wal());
        assert_eq!(full, HEADER_SIZE + 5 * FRAME_SIZE);
        let salt = wal.salt;
        wal.reset().unwrap();
        // Same size: nothing cut, nothing to allocate again.
        assert_eq!(len(&d.wal()), full);
        assert_eq!(wal.frames(), 0);
        assert_eq!(
            wal.salt.0,
            salt.0.wrapping_add(1),
            "salt-1 counts generations"
        );
        // Two frames of the new generation over the first two old ones.
        commit(&mut wal, 10, 2);
        assert_eq!(len(&d.wal()), full);
        drop(wal);

        // Recovery takes the new frames only: the old ones after them carry
        // the old salt. They are cut off, but not counted as discarded.
        let (wal, rec) = Wal::open(&d.wal(), 64 << 20).unwrap();
        assert_eq!(rec.pages, vec![10, 11]);
        assert_eq!(rec.db_size, Some(12));
        assert_eq!(rec.discarded_bytes, 0);
        assert_eq!(wal.frames(), 2);
        assert_eq!(len(&d.wal()), HEADER_SIZE + 2 * FRAME_SIZE);
    }

    #[test]
    fn a_reset_right_after_another_recovers_nothing() {
        let d = Dir::new("empty");
        let (mut wal, _) = Wal::open(&d.wal(), 64 << 20).unwrap();
        commit(&mut wal, 2, 3);
        wal.reset().unwrap();
        drop(wal);
        let (_, rec) = Wal::open(&d.wal(), 64 << 20).unwrap();
        assert!(rec.pages.is_empty());
        assert_eq!(rec.db_size, None);
        assert_eq!(rec.discarded_bytes, 0);
    }

    #[test]
    fn a_reset_cuts_a_wal_longer_than_the_limit() {
        let d = Dir::new("limit");
        let limit = HEADER_SIZE + 2 * FRAME_SIZE;
        let (mut wal, _) = Wal::open(&d.wal(), limit).unwrap();
        commit(&mut wal, 2, 5);
        wal.reset().unwrap();
        assert_eq!(len(&d.wal()), limit);
        // Shorter than the limit: kept as it is.
        commit(&mut wal, 2, 1);
        wal.reset().unwrap();
        assert_eq!(len(&d.wal()), limit);
        drop(wal);

        // 0: cut to nothing, then the header.
        let (mut wal, _) = Wal::open(&d.wal(), 0).unwrap();
        commit(&mut wal, 2, 3);
        wal.reset().unwrap();
        assert_eq!(len(&d.wal()), HEADER_SIZE);
    }

    #[test]
    fn a_torn_frame_of_this_generation_is_counted_but_old_frames_are_not() {
        let d = Dir::new("torn");
        let (mut wal, _) = Wal::open(&d.wal(), 64 << 20).unwrap();
        commit(&mut wal, 2, 6);
        wal.reset().unwrap();
        commit(&mut wal, 20, 3);
        drop(wal);
        // Corrupt the third frame of the new generation: it is ours.
        let f = OpenOptions::new().write(true).open(d.wal()).unwrap();
        let off = HEADER_SIZE + 2 * FRAME_SIZE + FRAME_HEADER_SIZE as u64 + 500;
        crate::fileio::write_all_at(&f, &[0xAB; 4], off).unwrap();
        drop(f);
        let (_, rec) = Wal::open(&d.wal(), 64 << 20).unwrap();
        assert_eq!(rec.pages, vec![20, 21]);
        // From the torn frame to the end of the file, old frames included:
        // after a frame of ours went bad, nothing there is trusted.
        assert_eq!(rec.discarded_bytes, 4 * FRAME_SIZE);
    }

    #[test]
    fn a_damaged_header_empties_the_file() {
        let d = Dir::new("damaged");
        let (mut wal, _) = Wal::open(&d.wal(), 64 << 20).unwrap();
        commit(&mut wal, 2, 4);
        drop(wal);
        let f = OpenOptions::new().write(true).open(d.wal()).unwrap();
        crate::fileio::write_all_at(&f, b"XX", 2).unwrap();
        drop(f);
        // The old salts are unknown, so no old frame may stay behind.
        let (wal, rec) = Wal::open(&d.wal(), 64 << 20).unwrap();
        assert!(rec.pages.is_empty());
        assert_eq!(len(&d.wal()), HEADER_SIZE);
        assert_eq!(wal.frames(), 0);
    }
}
