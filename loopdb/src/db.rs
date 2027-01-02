//! Database: files, snapshots, the single writer, commit and checkpoint.
//!
//! Concurrency model (see docs/loopdb/04-transactions-and-snapshots.md):
//!
//! * Any number of read transactions run concurrently. Each one captures a
//!   snapshot `(mx, db_size)`: it sees exactly the transactions whose commit
//!   frame number is `<= mx`.
//! * At most one write transaction runs at a time. It reads through its own
//!   snapshot and modifies private copies of pages. Readers never see those
//!   copies, so readers never wait for the writer and vice versa.
//! * Commit appends the private pages to the WAL, hands the writer slot to the
//!   next transaction, then waits until an fsync covers its frames. One fsync
//!   serves every transaction appended before it started (group commit, see
//!   docs/loopdb/11-group-commit.md).
//! * Hence two horizons. Writers build on the last *appended* transaction
//!   (`State::mx`); readers only see the last *durable* one (`State::durable`),
//!   so nobody is shown data that a power cut could take back.
//! * Checkpoint copies durable page images from the WAL into the main file,
//!   fsyncs it, and resets the WAL once no reader needs the old frames.
//!
//! Lock order (always acquired in this order): writer slot → wal_gen → state
//! → wal → cache.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use crate::cache::{CacheStats, PageCache};
use crate::error::{Error, Result, BROKEN};
use crate::fileio::{read_exact_at, sync_parent_dir, sync_traced, write_all_at_traced};
use crate::page::{Page, PageId, PAGE_SIZE, PAGE_TYPE_META};
use crate::store::{PageRead, PageRef, PageWrite};
use crate::wal::Wal;

const META_MAGIC: &[u8; 8] = b"LOOPDB\0\x01";
const FORMAT_VERSION: u32 = 1;

/// Page 0 holds the meta page; page 1 is the root of the catalog B+tree.
pub const META_PAGE: PageId = 0;
pub const CATALOG_ROOT: PageId = 1;

#[derive(Debug, Clone)]
pub struct Options {
    /// Number of 8 KiB pages kept in the shared cache.
    pub cache_pages: usize,
    /// Run a checkpoint after a commit once the WAL holds this many frames.
    pub checkpoint_after_frames: u64,
    /// How long `begin_write` waits for the single writer slot.
    pub writer_wait: Duration,
    /// How long the leader of a group commit waits before its fsync, so that
    /// transactions about to commit join the group (PostgreSQL's
    /// `commit_delay`). Zero: never wait (docs/kernel/03 §11).
    pub commit_delay: Duration,
    /// Wait only if at least this many other write transactions are open
    /// (PostgreSQL's `commit_siblings`): a lone client never waits.
    pub commit_siblings: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            cache_pages: 4096, // 32 MiB
            checkpoint_after_frames: 1000,
            writer_wait: Duration::from_secs(5),
            commit_delay: Duration::ZERO,
            commit_siblings: 5, // PostgreSQL's default
        }
    }
}

/// Path of the WAL file that belongs to a database file.
pub fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push("-wal");
    PathBuf::from(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// Global number of the last frame this snapshot can see (0 = none).
    pub mx: u64,
    /// Database size in pages as of that frame.
    pub db_size: u32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub db_size_pages: u32,
    pub wal_frames: u64,
    pub last_frame: u64,
    pub backfilled_frame: u64,
    pub active_readers: usize,
    /// Last global frame covered by a successful fsync (`<= last_frame`).
    pub durable_frame: u64,
    pub commits: u64,
    /// Commit fsyncs of the WAL; fewer than `commits` when commits were grouped.
    pub commit_fsyncs: u64,
    /// Fsyncs whose leader waited `commit_delay` first.
    pub commit_delays: u64,
    pub checkpoints: u64,
    pub wal_resets: u64,
    pub cache: CacheStats,
    /// Bytes cut from the end of the WAL by recovery at open (torn or
    /// uncommitted tail). Non-zero means the last run did not shut down cleanly.
    pub wal_bytes_discarded_at_open: u64,
}

struct State {
    /// page id → global frame numbers holding versions of it (ascending).
    index: HashMap<PageId, Vec<u64>>,
    /// Global number of the frame just before WAL file index 0.
    frame_base: u64,
    /// Last appended commit frame and the database size it recorded: what the
    /// next writer builds on. May be ahead of `durable`.
    mx: u64,
    db_size: u32,
    /// Last commit covered by a successful fsync: what new readers see.
    durable: Snapshot,
    /// A thread is running the shared fsync right now.
    syncing: bool,
    /// An fsync failed: frames after `durable` will never be acknowledged.
    sync_failed: bool,
    /// Every frame `<= backfilled` has been copied into the main file.
    backfilled: u64,
    /// Snapshot `mx` → number of live transactions holding it.
    readers: BTreeMap<u64, usize>,
}

struct Inner {
    path: PathBuf,
    main: File,
    wal: Mutex<Wal>,
    wal_reader: File,
    /// Separate handle for the shared fsync, so that it runs without the `wal`
    /// mutex, and (Windows serializes I/O per handle) while others append.
    wal_sync: File,
    wal_path: PathBuf,
    /// Held shared while a page is resolved and read; held exclusively while
    /// the WAL is reset, so no reader ever reads a frame being discarded.
    wal_gen: RwLock<()>,
    state: Mutex<State>,
    /// Signalled (with `state`) when a shared fsync finishes.
    durable_cv: Condvar,
    writer_busy: Mutex<bool>,
    writer_cv: Condvar,
    cache: PageCache,
    /// `Options::cache_pages`, readable without a lock (for the planner).
    cache_pages: usize,
    poisoned: AtomicBool,
    /// A thread panicked in the middle of changing shared state.
    broken: AtomicBool,
    commits: AtomicU64,
    commit_fsyncs: AtomicU64,
    commit_delays: AtomicU64,
    /// Write transactions begun and not yet finished, including those
    /// waiting for the writer slot or for their fsync.
    writers_active: AtomicUsize,
    checkpoints: AtomicU64,
    wal_resets: AtomicU64,
    opts: Options,
    wal_bytes_discarded_at_open: u64,
}

/// A handle to an open database. Cheap to clone; all clones share state.
#[derive(Clone)]
pub struct Database {
    inner: Arc<Inner>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>, opts: Options) -> Result<Database> {
        let path = path.as_ref().to_path_buf();
        let existed = path.exists();
        let main = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if !existed {
            sync_parent_dir(&path)?;
        }

        let wal_path = wal_path_for(&path);
        let (wal, recovered) = Wal::open(&wal_path)?;
        let wal_reader = OpenOptions::new().read(true).open(&wal_path)?;
        // FlushFileBuffers needs a handle with write access.
        let wal_sync = OpenOptions::new().read(true).write(true).open(&wal_path)?;

        let main_pages = (main.metadata()?.len() / PAGE_SIZE as u64) as u32;
        let mut index: HashMap<PageId, Vec<u64>> = HashMap::new();
        for (i, page_id) in recovered.pages.iter().enumerate() {
            index.entry(*page_id).or_default().push(i as u64 + 1);
        }
        let mx = recovered.pages.len() as u64;
        let db_size = recovered.db_size.unwrap_or(main_pages);

        let inner = Arc::new(Inner {
            path,
            main,
            wal: Mutex::new(wal),
            wal_reader,
            wal_sync,
            wal_path,
            wal_gen: RwLock::new(()),
            state: Mutex::new(State {
                index,
                frame_base: 0,
                mx,
                db_size,
                // Wal::open fsynced every frame it accepted.
                durable: Snapshot { mx, db_size },
                syncing: false,
                sync_failed: false,
                backfilled: 0,
                readers: BTreeMap::new(),
            }),
            durable_cv: Condvar::new(),
            writer_busy: Mutex::new(false),
            writer_cv: Condvar::new(),
            cache: PageCache::new(opts.cache_pages),
            cache_pages: opts.cache_pages,
            poisoned: AtomicBool::new(false),
            broken: AtomicBool::new(false),
            commits: AtomicU64::new(0),
            commit_fsyncs: AtomicU64::new(0),
            commit_delays: AtomicU64::new(0),
            writers_active: AtomicUsize::new(0),
            checkpoints: AtomicU64::new(0),
            wal_resets: AtomicU64::new(0),
            opts,
            wal_bytes_discarded_at_open: recovered.discarded_bytes,
        });
        let db = Database { inner };

        if db_size == 0 {
            db.initialize()?;
        } else {
            db.check_meta()?;
            if mx > 0 {
                // Fold the recovered WAL into the main file right away.
                db.checkpoint()?;
            }
        }
        Ok(db)
    }

    fn initialize(&self) -> Result<()> {
        let mut tx = self.begin_write()?;
        let meta = tx.allocate()?;
        debug_assert_eq!(meta, META_PAGE);
        {
            let p = tx.page_mut(meta)?;
            p.set_page_type(PAGE_TYPE_META);
            p.as_bytes_mut()[16..24].copy_from_slice(META_MAGIC);
            p.put_u32(24, FORMAT_VERSION);
            p.put_u32(28, PAGE_SIZE as u32);
        }
        let catalog = crate::btree::BTree::create(&mut tx)?;
        debug_assert_eq!(catalog.root(), CATALOG_ROOT);
        tx.commit()
    }

    fn check_meta(&self) -> Result<()> {
        let r = self.begin_read();
        let p = r.page(META_PAGE)?;
        if p.page_type() != PAGE_TYPE_META || &p.as_bytes()[16..24] != META_MAGIC {
            return Err(Error::Corrupt(format!(
                "{} is not a loopdb database",
                self.inner.path.display()
            )));
        }
        let version = p.u32_at(24);
        if version != FORMAT_VERSION {
            return Err(Error::Corrupt(format!(
                "unsupported format version {version}"
            )));
        }
        Ok(())
    }

    /// True once a thread panicked while changing shared state (holding one
    /// of its mutexes, or between the steps of a commit or checkpoint). From
    /// then on writes fail with `Error::Broken` and anything that touches the
    /// poisoned state panics: memory no longer matches what the files say.
    /// Drop every handle and reopen; recovery rebuilds memory from the files.
    pub fn is_broken(&self) -> bool {
        let i = &self.inner;
        i.broken.load(Ordering::SeqCst)
            || i.state.is_poisoned()
            || i.wal.is_poisoned()
            || i.writer_busy.is_poisoned()
            || i.wal_gen.is_poisoned()
            || i.cache.is_poisoned()
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn begin_read(&self) -> ReadTxn {
        let snap = self.inner.register_snapshot(false);
        ReadTxn {
            inner: self.inner.clone(),
            snap,
        }
    }

    pub fn begin_write(&self) -> Result<WriteTxn> {
        if self.is_broken() {
            return Err(Error::Broken);
        }
        if self.inner.poisoned.load(Ordering::SeqCst) {
            return Err(Error::Poisoned);
        }
        let deadline = Instant::now() + self.inner.opts.writer_wait;
        // Counted while it waits for the slot: it is about to commit.
        let active = Active::new(&self.inner);
        let mut busy = lock(&self.inner.writer_busy);
        while *busy {
            if self.inner.broken.load(Ordering::SeqCst) {
                return Err(Error::Broken);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Busy);
            }
            busy = self
                .inner
                .writer_cv
                .wait_timeout(busy, (deadline - now).min(BROKEN_POLL))
                .unwrap_or_else(|_| panic!("{BROKEN}"))
                .0;
        }
        *busy = true;
        drop(busy);
        // From here the transaction's Drop undoes the count.
        std::mem::forget(active);

        let snap = self.inner.register_snapshot(true);
        Ok(WriteTxn {
            inner: self.inner.clone(),
            snap,
            db_size: snap.db_size,
            dirty: HashMap::new(),
            finished: false,
        })
    }

    /// Copy committed WAL frames into the main file; reset the WAL when no
    /// reader still needs them. Waits for the writer slot.
    pub fn checkpoint(&self) -> Result<()> {
        let mut tx = self.begin_write()?;
        let appended = tx.snap.mx;
        // The checkpoint itself must not count as a reader of old frames.
        tx.finish_snapshot();
        let result = tx
            .inner
            .wait_durable(appended)
            .and_then(|()| tx.inner.checkpoint_locked());
        drop(tx); // releases the writer slot
        result
    }

    /// Pages the shared cache holds. Takes no lock: safe on a broken
    /// database (a session is created there just to report the error).
    pub fn cache_pages(&self) -> usize {
        self.inner.cache_pages
    }

    pub fn stats(&self) -> Stats {
        let st = lock(&self.inner.state);
        let wal_frames = lock(&self.inner.wal).frames();
        Stats {
            db_size_pages: st.db_size,
            wal_frames,
            last_frame: st.mx,
            durable_frame: st.durable.mx,
            backfilled_frame: st.backfilled,
            active_readers: st.readers.values().sum(),
            commits: self.inner.commits.load(Ordering::Relaxed),
            commit_fsyncs: self.inner.commit_fsyncs.load(Ordering::Relaxed),
            commit_delays: self.inner.commit_delays.load(Ordering::Relaxed),
            checkpoints: self.inner.checkpoints.load(Ordering::Relaxed),
            wal_resets: self.inner.wal_resets.load(Ordering::Relaxed),
            cache: self.inner.cache.stats(),
            wal_bytes_discarded_at_open: self.inner.wal_bytes_discarded_at_open,
        }
    }
}

impl Inner {
    fn register_snapshot(&self, for_writer: bool) -> Snapshot {
        let mut st = lock(&self.state);
        let snap = if for_writer {
            Snapshot {
                mx: st.mx,
                db_size: st.db_size,
            }
        } else {
            st.durable
        };
        *st.readers.entry(snap.mx).or_insert(0) += 1;
        snap
    }

    // Called from Drop, maybe while unwinding: panicking on a poisoned mutex
    // here would be a panic during a panic, which aborts the process.
    fn unregister_snapshot(&self, snap: Snapshot) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if let Some(n) = st.readers.get_mut(&snap.mx) {
            *n -= 1;
            if *n == 0 {
                st.readers.remove(&snap.mx);
            }
        }
    }

    fn release_writer(&self) {
        if let Ok(mut busy) = self.writer_busy.lock() {
            *busy = false;
        }
        self.writer_cv.notify_one();
    }

    /// Block until every frame `<= target` is on disk.
    ///
    /// Leader/follower group commit: the first waiter becomes the leader and
    /// runs one fsync for everything appended so far; waiters arriving during
    /// that fsync sleep, and one of them leads the next. There is no timer: a
    /// group is simply whatever was appended while the previous fsync ran.
    fn wait_durable(&self, target: u64) -> Result<()> {
        let mut st = lock(&self.state);
        loop {
            if st.durable.mx >= target {
                return Ok(());
            }
            if st.sync_failed {
                return Err(Error::Poisoned);
            }
            if self.broken.load(Ordering::SeqCst) {
                return Err(Error::Broken); // the leader died: no fsync is coming
            }
            if st.syncing {
                st = self
                    .durable_cv
                    .wait_timeout(st, BROKEN_POLL)
                    .unwrap_or_else(|_| panic!("{BROKEN}"))
                    .0;
                continue;
            }
            st.syncing = true;
            // commit_delay: give transactions about to commit time to append,
            // if enough are open. Followers arriving meanwhile see `syncing`
            // and wait; the goal below then covers what they appended.
            let delay = self.opts.commit_delay;
            if !delay.is_zero() {
                // The caller's own transaction is still open (or none is:
                // a checkpoint of a read-only database).
                let others = self.writers_active.load(Ordering::SeqCst).saturating_sub(1);
                if others >= self.opts.commit_siblings {
                    self.commit_delays.fetch_add(1, Ordering::Relaxed);
                    drop(st);
                    std::thread::sleep(delay);
                    st = lock(&self.state);
                }
            }
            // Fixed BEFORE the fsync starts: frames appended while it runs may
            // or may not be included, so they wait for the next one.
            let goal = Snapshot {
                mx: st.mx,
                db_size: st.db_size,
            };
            drop(st);
            // `syncing` stays true if this fsync panics: without the guard,
            // every later commit would wait for it forever.
            let critical = Critical(self);
            let synced = sync_traced(&self.wal_sync, &self.wal_path, true);
            st = lock(&self.state);
            st.syncing = false;
            drop(critical);
            self.durable_cv.notify_all();
            if let Err(e) = synced {
                // We cannot know what reached the disk, and retrying is unsafe
                // (the kernel may have dropped the dirty pages): fail the whole
                // group and refuse further writes.
                st.sync_failed = true;
                self.poisoned.store(true, Ordering::SeqCst);
                return Err(e.into());
            }
            st.durable = goal;
            self.commit_fsyncs.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Read the version of `id` visible to `snap`.
    fn read_page(&self, snap: &Snapshot, id: PageId) -> Result<Arc<Page>> {
        if id >= snap.db_size {
            return Err(Error::Corrupt(format!(
                "page {id} is beyond the database size {} of this snapshot",
                snap.db_size
            )));
        }
        let _gen = self.wal_gen.read().unwrap_or_else(|_| panic!("{BROKEN}"));
        let (key, wal_index) = {
            let st = lock(&self.state);
            match st
                .index
                .get(&id)
                .and_then(|v| latest_at_or_before(v, snap.mx))
            {
                Some(g) => ((id, g), Some(g - st.frame_base - 1)),
                None => ((id, 0), None),
            }
        };
        if let Some(p) = self.cache.get(key) {
            return Ok(p);
        }
        let page = match wal_index {
            Some(i) => Wal::read_page(&self.wal_reader, i)?,
            None => {
                let mut p = Page::new();
                read_exact_at(&self.main, p.as_bytes_mut(), id as u64 * PAGE_SIZE as u64)?;
                p
            }
        };
        page.verify(id)?;
        let page = Arc::new(page);
        self.cache.insert(key, page.clone());
        Ok(page)
    }

    /// Must be called while holding the writer slot.
    fn checkpoint_locked(&self) -> Result<()> {
        let (limit, todo) = {
            let st = lock(&self.state);
            let oldest_reader = st.readers.keys().next().copied();
            // Write-ahead rule: never copy a frame into the main file before
            // the WAL holding it is on disk. Callers wait for durability first;
            // the bound keeps the rule true here regardless.
            let newest = st.durable.mx;
            let limit = oldest_reader.map_or(newest, |r| r.min(newest));
            let mut todo: Vec<(PageId, u64)> = st
                .index
                .iter()
                .filter_map(|(pid, versions)| {
                    let g = latest_at_or_before(versions, limit)?;
                    (g > st.backfilled).then(|| (*pid, g - st.frame_base - 1))
                })
                .collect();
            todo.sort_unstable();
            (limit, todo)
        };

        // Copy page images into their home location in the main file.
        for (pid, wal_index) in &todo {
            let page = Wal::read_page(&self.wal_reader, *wal_index)?;
            write_all_at_traced(
                &self.main,
                &self.path,
                page.as_bytes(),
                *pid as u64 * PAGE_SIZE as u64,
            )?;
        }
        if !todo.is_empty() {
            if let Err(e) = sync_traced(&self.main, &self.path, false) {
                self.poisoned.store(true, Ordering::SeqCst);
                return Err(e.into());
            }
        }
        for (pid, _) in &todo {
            // The cached main-file image of this page is now stale.
            self.cache.invalidate((*pid, 0));
        }
        self.checkpoints.fetch_add(1, Ordering::Relaxed);

        // Reset the WAL if everything is backfilled and no reader can still
        // resolve a page to a WAL frame.
        let _gen = self.wal_gen.write().unwrap_or_else(|_| panic!("{BROKEN}"));
        let mut st = lock(&self.state);
        st.backfilled = st.backfilled.max(limit);
        let no_old_readers = st.readers.keys().next().map_or(true, |&r| r >= st.mx);
        if st.backfilled == st.mx && no_old_readers && st.mx > st.frame_base {
            lock(&self.wal).reset()?;
            st.index.clear();
            st.frame_base = st.mx;
            self.wal_resets.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// How often a waiter re-checks for a broken database, in case it started
/// waiting just after the wake-up.
const BROKEN_POLL: Duration = Duration::from_millis(100);

/// Lock one of the shared-state mutexes. Poisoned means a thread panicked
/// halfway through changing what it guards: acting on it could serve wrong
/// rows or write a wrong WAL, so this thread stops too.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|_| panic!("{BROKEN}"))
}

/// Marks the database broken if dropped while its thread unwinds from a
/// panic. Every other change to shared state happens under a mutex, and a
/// panic there poisons it; the one flag that stays set outside a mutex is
/// `syncing`, for the whole group-commit fsync.
struct Critical<'a>(&'a Inner);

impl Drop for Critical<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.broken.store(true, Ordering::SeqCst);
            self.0.durable_cv.notify_all();
            self.0.writer_cv.notify_all();
        }
    }
}

fn latest_at_or_before(versions: &[u64], mx: u64) -> Option<u64> {
    let n = versions.partition_point(|&g| g <= mx);
    (n > 0).then(|| versions[n - 1])
}

/// A read-only transaction over a consistent snapshot.
pub struct ReadTxn {
    inner: Arc<Inner>,
    snap: Snapshot,
}

impl ReadTxn {
    pub fn snapshot(&self) -> Snapshot {
        self.snap
    }
}

impl PageRead for ReadTxn {
    fn page(&self, id: PageId) -> Result<PageRef<'_>> {
        Ok(PageRef::Shared(self.inner.read_page(&self.snap, id)?))
    }
}

impl Drop for ReadTxn {
    fn drop(&mut self) {
        self.inner.unregister_snapshot(self.snap);
    }
}

/// The single read-write transaction. Dropping it without `commit` rolls
/// it back (its private pages are simply discarded).
pub struct WriteTxn {
    inner: Arc<Inner>,
    snap: Snapshot,
    db_size: u32,
    dirty: HashMap<PageId, Page>,
    finished: bool,
}

impl WriteTxn {
    pub fn snapshot(&self) -> Snapshot {
        self.snap
    }

    pub fn dirty_pages(&self) -> usize {
        self.dirty.len()
    }

    /// Make every change durable, then visible to new readers.
    ///
    /// On an I/O error the outcome is unknown until the database is reopened:
    /// the transaction was not acknowledged, but recovery may still find it.
    pub fn commit(mut self) -> Result<()> {
        let inner = self.inner.clone();
        // Even a transaction that changed nothing may have read frames of a
        // predecessor that are not durable yet; it must not outrun them.
        let mut target = self.snap.mx;
        let wrote = !self.dirty.is_empty();
        if wrote {
            if inner.poisoned.load(Ordering::SeqCst) {
                return Err(Error::Poisoned); // failed while we were running
            }
            if inner.broken.load(Ordering::SeqCst) {
                return Err(Error::Broken);
            }
            let mut pages: Vec<(PageId, Page)> = self.dirty.drain().collect();
            pages.sort_unstable_by_key(|(id, _)| *id);
            for (_, p) in pages.iter_mut() {
                p.seal();
            }
            let refs: Vec<(PageId, &Page)> = pages.iter().map(|(id, p)| (*id, p)).collect();

            let first = {
                let mut wal = lock(&inner.wal);
                match wal.append_txn(&refs, self.db_size) {
                    Ok(first) => first,
                    Err(e) => {
                        // After a failed write we cannot know what reached
                        // the file; refuse further writes.
                        inner.poisoned.store(true, Ordering::SeqCst);
                        return Err(e);
                    }
                }
            };

            let mut frames = Vec::with_capacity(pages.len());
            {
                let mut st = lock(&inner.state);
                for (i, (pid, _)) in pages.iter().enumerate() {
                    let g = st.frame_base + first + i as u64 + 1;
                    st.index.entry(*pid).or_default().push(g);
                    frames.push(g);
                }
                // Visible to the next writer, not yet to readers.
                st.mx = *frames.last().unwrap();
                st.db_size = self.db_size;
                target = st.mx;
            }
            for ((pid, page), g) in pages.into_iter().zip(frames) {
                inner.cache.insert((pid, g), Arc::new(page));
            }
        }

        self.finish_snapshot();
        let wal_frames = lock(&inner.wal).frames();
        if wal_frames >= inner.opts.checkpoint_after_frames {
            // Checkpointing needs the writer slot AND a durable WAL, so this
            // one commit waits for its fsync before letting the next writer in.
            inner.wait_durable(target)?;
            // The commit is already durable; a failed checkpoint is retried
            // by the next one and does not change the commit's outcome.
            let _ = inner.checkpoint_locked();
            self.release_slot();
        } else {
            // Let the next writer append while we wait: that is what fills the
            // next group.
            self.release_slot();
            inner.wait_durable(target)?;
        }
        if wrote {
            inner.commits.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Discard the changes, release the writer slot, then wait until what this
    /// transaction *read* is durable. Use it whenever the caller will act on
    /// something learned inside the transaction (a duplicate-key error, say):
    /// the row it collided with may belong to a commit still being fsynced.
    /// Dropping the transaction also rolls back, without the wait.
    pub fn rollback(mut self) -> Result<()> {
        let target = self.snap.mx;
        self.finish_snapshot();
        self.release_slot();
        self.inner.wait_durable(target)
    }

    fn release_slot(&mut self) {
        self.finished = true;
        self.inner.release_writer();
    }

    fn finish_snapshot(&mut self) {
        if !self.finished && self.snap.mx != u64::MAX {
            self.inner.unregister_snapshot(self.snap);
            self.snap.mx = u64::MAX; // mark as unregistered
        }
    }
}

/// A write transaction counted in `writers_active` until dropped.
struct Active<'a>(&'a Inner);

impl<'a> Active<'a> {
    fn new(inner: &'a Inner) -> Self {
        inner.writers_active.fetch_add(1, Ordering::SeqCst);
        Active(inner)
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.writers_active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for WriteTxn {
    fn drop(&mut self) {
        // After commit or rollback (which consume the transaction and have
        // waited for their fsync), or on an abandoned one.
        self.inner.writers_active.fetch_sub(1, Ordering::SeqCst);
        if !self.finished {
            if self.snap.mx != u64::MAX {
                self.inner.unregister_snapshot(self.snap);
            }
            self.inner.release_writer();
        }
    }
}

impl PageRead for WriteTxn {
    fn page(&self, id: PageId) -> Result<PageRef<'_>> {
        if let Some(p) = self.dirty.get(&id) {
            return Ok(PageRef::Local(p));
        }
        Ok(PageRef::Shared(self.inner.read_page(&self.snap, id)?))
    }
}

impl PageWrite for WriteTxn {
    fn page_mut(&mut self, id: PageId) -> Result<&mut Page> {
        if !self.dirty.contains_key(&id) {
            let base = self.inner.read_page(&self.snap, id)?;
            self.dirty.insert(id, (*base).clone());
        }
        Ok(self.dirty.get_mut(&id).expect("just inserted"))
    }

    fn allocate(&mut self) -> Result<PageId> {
        let id = self.db_size;
        self.db_size = self
            .db_size
            .checked_add(1)
            .ok_or_else(|| Error::Corrupt("database exceeds 2^32 pages".into()))?;
        self.dirty.insert(id, Page::new());
        Ok(id)
    }
}
