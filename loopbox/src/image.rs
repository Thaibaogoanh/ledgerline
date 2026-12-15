//! Images: content-addressed layers, a manifest, tags, and overlayfs.
//!
//! ```text
//! <store>/                      default /var/lib/loopbox, 0700, root's
//!   blobs/sha256/<hex>          layer tars and manifests, named by their digest
//!   layers/<hex>/               a layer unpacked, shared read-only by containers
//!   tags/<name>                 "sha256:<manifest digest>"
//!   empty/                      the lower layer of an image with no layers
//!   run/<name>/                 upper, work and merged dirs of `loopbox run`
//! ```
//!
//! A digest is checked every time it is used, not only when it is stored:
//! a tag leads to a manifest whose bytes must hash to the digest in the
//! tag, and every layer blob must hash to the digest in the manifest,
//! before anything is unpacked or run. A flipped bit anywhere is refused.

use crate::boxfile::{self, Manifest, Step};
use crate::container::annotate;
use crate::sha256;
use crate::tar::{self, Entry, Kind};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct Images {
    root: PathBuf,
}

/// The overlayfs a container gets: read-only layers below, a private
/// writable layer on top, merged at `merged`.
#[derive(Debug, Clone)]
pub struct Overlay {
    /// Top layer first, as overlayfs's `lowerdir` wants them.
    pub lower: Vec<PathBuf>,
    pub upper: PathBuf,
    pub work: PathBuf,
    pub merged: PathBuf,
}

impl Overlay {
    /// The mount options. overlayfs separates them with ',' and the lower
    /// layers with ':', with no escaping worth relying on, so paths that
    /// contain either are refused.
    pub fn options(&self) -> io::Result<String> {
        let all = self.lower.iter().chain([&self.upper, &self.work]);
        for path in all.clone() {
            let text = path.to_string_lossy();
            if text.contains([',', ':', '\\']) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("overlayfs cannot use {text:?}: it contains ',', ':' or '\\'"),
                ));
            }
        }
        let lower: Vec<String> = self
            .lower
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        Ok(format!(
            "lowerdir={},upperdir={},workdir={}",
            lower.join(":"),
            self.upper.display(),
            self.work.display()
        ))
    }

    /// Creates the private dirs under `scratch`.
    pub fn create(lower: Vec<PathBuf>, scratch: &Path) -> io::Result<Overlay> {
        let overlay = Overlay {
            lower,
            upper: scratch.join("upper"),
            work: scratch.join("work"),
            merged: scratch.join("merged"),
        };
        for dir in [&overlay.upper, &overlay.work, &overlay.merged] {
            fs::DirBuilder::new()
                .mode(0o755)
                .create(dir)
                .map_err(|e| annotate(e, &dir.display().to_string()))?;
        }
        overlay.options()?;
        Ok(overlay)
    }
}

impl Images {
    pub fn open(root: &Path) -> io::Result<Images> {
        for dir in [
            root.to_path_buf(),
            root.join("blobs"),
            root.join("blobs/sha256"),
            root.join("layers"),
            root.join("tags"),
            root.join("empty"),
            root.join("run"),
        ] {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(annotate(e, &dir.display().to_string()))
                }
                _ => {}
            }
        }
        let meta = fs::symlink_metadata(root)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "image store {} must be a directory owned by root, not writable by others",
                    root.display()
                ),
            ));
        }
        Ok(Images {
            root: fs::canonicalize(root)?,
        })
    }

    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    fn blob_path(&self, digest: &str) -> PathBuf {
        debug_assert!(sha256::is_digest(digest));
        self.root
            .join("blobs/sha256")
            .join(&digest["sha256:".len()..])
    }

    /// Stores `bytes` under their digest: written to a temporary file,
    /// flushed, then renamed, so a blob is either whole or absent.
    pub fn put_blob(&self, bytes: &[u8]) -> io::Result<String> {
        let digest = sha256::of_bytes(bytes);
        let path = self.blob_path(&digest);
        if path.exists() {
            return Ok(digest);
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(digest)
    }

    /// The blob's bytes, after checking that they hash to `digest`.
    pub fn read_blob(&self, digest: &str) -> io::Result<Vec<u8>> {
        let bytes =
            fs::read(self.blob_path(digest)).map_err(|e| annotate(e, &format!("blob {digest}")))?;
        let actual = sha256::of_bytes(&bytes);
        if actual != digest {
            return Err(corrupt(digest, &actual));
        }
        Ok(bytes)
    }

    /// Checks a blob without loading it.
    fn verify_blob(&self, digest: &str) -> io::Result<()> {
        let file = File::open(self.blob_path(digest))
            .map_err(|e| annotate(e, &format!("blob {digest}")))?;
        let actual = sha256::of_reader(io::BufReader::new(file))?;
        if actual != digest {
            return Err(corrupt(digest, &actual));
        }
        Ok(())
    }

    /// A tag, or a manifest digest, to the digest and the manifest.
    pub fn resolve(&self, reference: &str) -> io::Result<(String, Manifest)> {
        let digest = if sha256::is_digest(reference) {
            reference.to_string()
        } else {
            crate::cli::check_name(reference)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let text = fs::read_to_string(self.root.join("tags").join(reference)).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    io::Error::new(e.kind(), format!("no image named {reference:?}"))
                } else {
                    e
                }
            })?;
            let digest = text.trim().to_string();
            if !sha256::is_digest(&digest) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("tag {reference} holds {digest:?}, not a digest"),
                ));
            }
            digest
        };
        let bytes = self.read_blob(&digest)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "manifest is not UTF-8"))?;
        let manifest = Manifest::from_text(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok((digest, manifest))
    }

    pub fn tag(&self, name: &str, digest: &str) -> io::Result<()> {
        crate::cli::check_name(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let path = self.root.join("tags").join(name);
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&tmp, format!("{digest}\n"))?;
        fs::rename(&tmp, &path)
    }

    pub fn list(&self) -> io::Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.root.join("tags"))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.contains(".tmp-") {
                continue;
            }
            let digest = fs::read_to_string(entry.path())?.trim().to_string();
            out.push((name, digest));
        }
        out.sort();
        Ok(out)
    }

    /// The unpacked directory of a layer, unpacking it on first use. The
    /// blob is verified every time; the unpacked copy is trusted, being
    /// root's alone and made only from a verified blob.
    pub fn unpacked(&self, digest: &str) -> io::Result<PathBuf> {
        let dir = self.root.join("layers").join(&digest["sha256:".len()..]);
        self.verify_blob(digest)?;
        if dir.is_dir() {
            return Ok(dir);
        }
        let entries = self.layer_entries(digest)?;
        let partial = dir.with_extension(format!("partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&partial);
        fs::DirBuilder::new().mode(0o755).create(&partial)?;
        if let Err(err) = unpack(&entries, &partial) {
            let _ = fs::remove_dir_all(&partial);
            return Err(err);
        }
        match fs::rename(&partial, &dir) {
            Ok(()) => Ok(dir),
            // Another loopbox unpacked the same layer meanwhile.
            Err(_) if dir.is_dir() => {
                let _ = fs::remove_dir_all(&partial);
                Ok(dir)
            }
            Err(e) => Err(e),
        }
    }

    fn layer_entries(&self, digest: &str) -> io::Result<Vec<Entry>> {
        let bytes = self.read_blob(digest)?;
        tar::read(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("layer {digest}: {e}")))
    }

    /// The overlay for running `manifest`, with private dirs in `scratch`.
    pub fn overlay(&self, manifest: &Manifest, scratch: &Path) -> io::Result<Overlay> {
        let mut lower = Vec::new();
        for layer in manifest.layers.iter().rev() {
            lower.push(self.unpacked(layer)?);
        }
        if lower.is_empty() {
            lower.push(self.root.join("empty"));
        }
        Overlay::create(lower, scratch)
    }
}

fn corrupt(digest: &str, actual: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("blob {digest} is corrupt: its content hashes to {actual}"),
    )
}

/// Writes `entries` under `dest`, which must be a new, empty directory.
/// Every directory on the way to an entry must be a real directory: an
/// entry is never written through a symlink, even one the same layer just
/// made. Otherwise `evil -> /etc` followed by `evil/passwd` would write the
/// host's /etc/passwd, the classic archive-extraction bug.
pub fn unpack(entries: &[Entry], dest: &Path) -> io::Result<()> {
    let refuse = |msg: String| io::Error::new(io::ErrorKind::InvalidData, msg);
    for entry in entries {
        tar::check_path(&entry.path).map_err(refuse)?;
        let parts: Vec<&str> = entry.path.split('/').collect();
        let (last, parents) = parts.split_last().expect("checked: not empty");
        let mut dir = dest.to_path_buf();
        for part in parents {
            dir.push(part);
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    return Err(refuse(format!(
                        "layer entry {:?} would be written through {}, which is not a directory",
                        entry.path,
                        dir.strip_prefix(dest).unwrap_or(&dir).display()
                    )))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::DirBuilder::new().mode(0o755).create(&dir)?;
                }
                Err(e) => return Err(e),
            }
        }
        let target = dir.join(last);
        let mode = fs::Permissions::from_mode(entry.mode & 0o7777);
        match &entry.kind {
            Kind::Dir => {
                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        return Err(refuse(format!(
                            "layer entry {:?} is a directory and something else",
                            entry.path
                        )))
                    }
                    Err(_) => fs::DirBuilder::new().mode(0o755).create(&target)?,
                }
                fs::set_permissions(&target, mode)?;
            }
            Kind::File(data) => {
                // create_new is O_CREAT|O_EXCL: it fails on an existing name,
                // a symlink included, instead of following it.
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&target)
                    .map_err(|e| annotate(e, &format!("layer entry {:?}", entry.path)))?;
                file.write_all(data)?;
                file.set_permissions(mode)?;
            }
            Kind::Symlink(link) => {
                std::os::unix::fs::symlink(link, &target)
                    .map_err(|e| annotate(e, &format!("layer entry {:?}", entry.path)))?;
            }
        }
    }
    Ok(())
}

/// `loopbox build`: runs the Boxfile and tags the result.
pub fn build(images: &Images, boxfile: &Path, context: &Path, tag: &str) -> io::Result<String> {
    let text =
        fs::read_to_string(boxfile).map_err(|e| annotate(e, &boxfile.display().to_string()))?;
    let parsed =
        boxfile::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let context = fs::canonicalize(context).map_err(|e| annotate(e, "context"))?;
    let mut manifest = match &parsed.from {
        None => Manifest::default(),
        Some(base) => images.resolve(base)?.1,
    };
    for step in &parsed.steps {
        if let Step::Copy { sources, dest } = step {
            let mut entries = Vec::new();
            let many = sources.len() > 1;
            for source in sources {
                copy_entries(&context, source, dest, many, &mut entries)?;
            }
            let layer =
                tar::write(&entries).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            manifest.layers.push(images.put_blob(&layer)?);
        } else {
            manifest.apply(step);
        }
    }
    if !manifest.workdir.is_empty() {
        // WORKDIR must exist when the container starts: one more small
        // layer with the directory (and its parents) in it.
        let mut entries = Vec::new();
        add_parents(&mut entries, manifest.workdir.trim_start_matches('/'), true);
        let layer =
            tar::write(&entries).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        manifest.layers.push(images.put_blob(&layer)?);
    }
    let text = manifest
        .to_text()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let digest = images.put_blob(text.as_bytes())?;
    images.tag(tag, &digest)?;
    Ok(digest)
}

/// `loopbox import`: one tar becomes a one-layer image. The tar is checked
/// and unpacked right away, so a hostile one is refused at import, before
/// anyone can try to run it.
pub fn import(images: &Images, tar_file: &Path, tag: &str) -> io::Result<String> {
    let bytes = fs::read(tar_file).map_err(|e| annotate(e, &tar_file.display().to_string()))?;
    tar::read(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let layer = images.put_blob(&bytes)?;
    images.unpacked(&layer)?;
    let manifest = Manifest {
        layers: vec![layer],
        ..Manifest::default()
    };
    let text = manifest
        .to_text()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let digest = images.put_blob(text.as_bytes())?;
    images.tag(tag, &digest)?;
    Ok(digest)
}

/// Directory entries for every ancestor of `path` (and `path` itself if
/// `include_self`), so a layer unpacks on its own.
fn add_parents(entries: &mut Vec<Entry>, path: &str, include_self: bool) {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let upto = if include_self {
        parts.len()
    } else {
        parts.len().saturating_sub(1)
    };
    for i in 1..=upto {
        let dir = parts[..i].join("/");
        if !entries.iter().any(|e| e.path == dir) {
            entries.push(Entry {
                path: dir,
                mode: 0o755,
                kind: Kind::Dir,
            });
        }
    }
}

/// Docker's COPY rules: a directory's contents go under `dest`; a file
/// goes to `dest` itself, or into it when `dest` ends in '/' or there are
/// several sources.
fn copy_entries(
    context: &Path,
    source: &str,
    dest: &str,
    many: bool,
    entries: &mut Vec<Entry>,
) -> io::Result<()> {
    let path = context.join(source);
    // The source itself may be a symlink; resolved, it must stay inside
    // the context. Below it, symlinks are copied as symlinks, not followed.
    let resolved = fs::canonicalize(&path).map_err(|e| annotate(e, &format!("COPY {source}")))?;
    if !resolved.starts_with(context) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("COPY {source}: leads outside the build context"),
        ));
    }
    let dest = dest.trim_start_matches('/');
    let meta = fs::metadata(&resolved)?;
    let target = if meta.is_dir() || many || dest.is_empty() || dest.ends_with('/') {
        let base = if meta.is_dir() {
            String::new()
        } else {
            resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let dir = dest.trim_end_matches('/');
        match (dir.is_empty(), base.is_empty()) {
            (true, _) => base,
            (false, true) => dir.to_string(),
            (false, false) => format!("{dir}/{base}"),
        }
    } else {
        dest.to_string()
    };
    if meta.is_dir() {
        if !target.is_empty() {
            add_parents(entries, &target, true);
        }
        walk(&resolved, &target, entries)
    } else {
        add_parents(entries, &target, false);
        push_entry(&resolved, &target, entries)
    }
}

fn walk(dir: &Path, prefix: &str, entries: &mut Vec<Entry>) -> io::Result<()> {
    let mut children: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    children.sort_by_key(|c| c.file_name());
    for child in children {
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a file name is not UTF-8"))?;
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        push_entry(&child.path(), &path, entries)?;
        if child.file_type()?.is_dir() {
            walk(&child.path(), &path, entries)?;
        }
    }
    Ok(())
}

fn push_entry(source: &Path, path: &str, entries: &mut Vec<Entry>) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    let kind = if meta.file_type().is_symlink() {
        let link = fs::read_link(source)?;
        Kind::Symlink(link.to_string_lossy().into_owned())
    } else if meta.is_dir() {
        Kind::Dir
    } else if meta.is_file() {
        Kind::File(fs::read(source)?)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{}: only files, directories and symlinks can be copied",
                source.display()
            ),
        ));
    };
    if entries.iter().any(|e| e.path == path) {
        if matches!(kind, Kind::Dir) {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("two COPY sources both write /{path}"),
        ));
    }
    entries.push(Entry {
        path: path.to_string(),
        mode: meta.mode() & 0o7777,
        kind,
    });
    Ok(())
}

/// `loopbox build | import | images`.
pub fn run(store: &Path, action: crate::cli::ImageAction) -> i32 {
    use crate::cli::ImageAction;
    if !crate::sys::is_root() {
        eprintln!("loopbox: must run as root: the image store belongs to root");
        return crate::container::EXIT_SETUP;
    }
    let result = Images::open(store).and_then(|images| match action {
        ImageAction::Build {
            boxfile,
            context,
            tag,
        } => build(&images, &boxfile, &context, &tag).map(|d| println!("{d}")),
        ImageAction::Import { file, tag } => import(&images, &file, &tag).map(|d| println!("{d}")),
        ImageAction::List => images.list().map(|tags| {
            for (tag, digest) in tags {
                println!("{tag:<24} {digest}");
            }
        }),
    });
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("loopbox: {err}");
            1
        }
    }
}
