//! Positioned file I/O (`pread`/`pwrite`) that works on Linux and Windows.
//!
//! Positioned I/O lets many threads read different pages of the same file
//! through one handle without sharing a file cursor. See
//! `docs/loopdb/02-storage-and-os.md` for what happens below these calls.

use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(unix)]
pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            Ok(n) => {
                let rest = buf;
                buf = &mut rest[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Make a newly created file's directory entry durable.
///
/// On Linux a file created and fsynced can still vanish after power loss if
/// the directory that names it was not fsynced. NTFS journals metadata, so
/// there is nothing equivalent to do on Windows.
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// `write_all_at`, recorded in the I/O trace when tracing is on.
pub fn write_all_at_traced(file: &File, path: &Path, buf: &[u8], offset: u64) -> io::Result<()> {
    write_all_at(file, buf, offset)?;
    trace::record(path, || trace::Op::Write {
        path: path.to_path_buf(),
        offset,
        data: buf.to_vec(),
    });
    Ok(())
}

/// `set_len`, recorded in the I/O trace when tracing is on.
pub fn set_len_traced(file: &File, path: &Path, len: u64) -> io::Result<()> {
    file.set_len(len)?;
    trace::record(path, || trace::Op::SetLen {
        path: path.to_path_buf(),
        len,
    });
    Ok(())
}

/// fsync (`sync_all`) or fdatasync (`sync_data`), recorded in the I/O trace.
/// The trace treats both as a barrier for the file's data and size.
///
/// Other threads may write to the file while the fsync runs. The trace only
/// counts operations recorded before the fsync *started* as covered by it.
pub fn sync_traced(file: &File, path: &Path, data_only: bool) -> io::Result<()> {
    let covers = trace::before_sync(path)?;
    if data_only {
        file.sync_data()?;
    } else {
        file.sync_all()?;
    }
    trace::record(path, || trace::Op::Sync {
        path: path.to_path_buf(),
        covers,
    });
    Ok(())
}

/// I/O trace for power-loss simulation (see `tests/power_loss.rs` and
/// `docs/loopdb/09-power-loss.md`).
///
/// A killed process keeps everything it handed to the kernel (page cache), so
/// kill-based crash tests cannot tell whether fsync is called in the right
/// places. With the trace, a test records every write, truncate and fsync of
/// a workload, then builds the disk states a power cut could leave behind:
/// everything up to a file's last fsync is kept, anything after it may be
/// kept, dropped or torn. Recording is off unless a test turns it on; the
/// cost when off is one relaxed atomic load per write.
pub mod trace {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// Runs right before the real fsync of a file; may block (to hold an fsync
    /// "in progress") or return an error (to simulate a failing disk).
    pub type SyncHook = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

    #[derive(Debug, Clone)]
    pub enum Op {
        Write {
            path: PathBuf,
            offset: u64,
            data: Vec<u8>,
        },
        SetLen {
            path: PathBuf,
            len: u64,
        },
        /// A completed fsync. Only operations with a trace index below
        /// `covers` are guaranteed on disk: later ones raced with it.
        Sync {
            path: PathBuf,
            covers: usize,
        },
        /// Test marker, e.g. "transaction n was acknowledged".
        Mark(u64),
    }

    static ENABLED: AtomicBool = AtomicBool::new(false);
    static STATE: Mutex<Option<(PathBuf, Vec<Op>)>> = Mutex::new(None);

    static HOOKED: AtomicBool = AtomicBool::new(false);
    static HOOKS: Mutex<Vec<(PathBuf, SyncHook)>> = Mutex::new(Vec::new());

    /// Install a hook for every fsync of files under `dir` (tests only).
    pub fn set_sync_hook(dir: &Path, hook: SyncHook) {
        let mut hooks = HOOKS.lock().unwrap();
        hooks.retain(|(d, _)| d != dir);
        hooks.push((dir.to_path_buf(), hook));
        HOOKED.store(true, Ordering::SeqCst);
    }

    pub fn clear_sync_hook(dir: &Path) {
        HOOKS.lock().unwrap().retain(|(d, _)| d != dir);
    }

    /// Runs the hook, if any, and returns how many operations precede the fsync.
    pub(crate) fn before_sync(path: &Path) -> std::io::Result<usize> {
        let covers = if ENABLED.load(Ordering::Relaxed) {
            STATE.lock().unwrap().as_ref().map_or(0, |(_, o)| o.len())
        } else {
            0
        };
        if HOOKED.load(Ordering::Relaxed) {
            // Clone out of the lock: a blocking hook must not block other files.
            let hook = HOOKS
                .lock()
                .unwrap()
                .iter()
                .find(|(d, _)| path.starts_with(d))
                .map(|(_, h)| h.clone());
            if let Some(hook) = hook {
                hook(path)?;
            }
        }
        Ok(covers)
    }

    /// Start recording operations on files under `dir` (other tests running in
    /// the same process are ignored).
    pub fn start(dir: &Path) {
        *STATE.lock().unwrap() = Some((dir.to_path_buf(), Vec::new()));
        ENABLED.store(true, Ordering::SeqCst);
    }

    /// Stop recording and return the trace.
    pub fn stop() -> Vec<Op> {
        ENABLED.store(false, Ordering::SeqCst);
        STATE
            .lock()
            .unwrap()
            .take()
            .map(|(_, ops)| ops)
            .unwrap_or_default()
    }

    pub fn mark(n: u64) {
        if let Some((_, ops)) = STATE.lock().unwrap().as_mut() {
            ops.push(Op::Mark(n));
        }
    }

    pub(crate) fn record(path: &Path, op: impl FnOnce() -> Op) {
        if !ENABLED.load(Ordering::Relaxed) {
            return;
        }
        if let Some((dir, ops)) = STATE.lock().unwrap().as_mut() {
            if path.starts_with(dir.as_path()) {
                ops.push(op());
            }
        }
    }
}
