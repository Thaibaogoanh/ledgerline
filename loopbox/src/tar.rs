//! The subset of POSIX ustar that loopbox layers use, read and written by
//! hand. Platform independent, so it is unit-tested anywhere.
//!
//! Writing is canonical, which is what makes builds reproducible: entries
//! sorted by path, owner 0:0, mtime 0, no user or group names, and the mode
//! reduced to 0755 or 0644 (0755 for directories and anything executable).
//! The same files in give the same bytes out, whatever the clock, the
//! umask or the order the directory listing happened to come in.
//!
//! Reading is strict, because a layer is untrusted input that will be
//! unpacked as root:
//! - only regular files, directories and symlinks (no devices, FIFOs or
//!   hard links, no GNU or pax extensions);
//! - paths are relative, have no `..` and no empty or `.` components;
//! - the header checksum and the `ustar` magic must be right;
//! - a path may appear once.
//!
//! Whether an entry would be written *through* a symlink can only be
//! decided while unpacking; `image::unpack` does that.

const BLOCK: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File(Vec<u8>),
    Dir,
    Symlink(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative, `/`-separated, validated by [`check_path`].
    pub path: String,
    /// Permission bits only (no file type): 0o755 or 0o644 when written.
    pub mode: u32,
    pub kind: Kind,
}

/// The only modes loopbox writes: executable or not.
pub fn canonical_mode(kind: &Kind, mode: u32) -> u32 {
    match kind {
        Kind::Dir => 0o755,
        Kind::Symlink(_) => 0o777,
        Kind::File(_) if mode & 0o111 != 0 => 0o755,
        Kind::File(_) => 0o644,
    }
}

/// Rejects anything but a plain relative path inside the archive.
pub fn check_path(path: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("unsafe path {path:?} in layer: {why}"));
    if path.is_empty() {
        return bad("empty");
    }
    if path.starts_with('/') {
        return bad("absolute");
    }
    if path.contains('\0') {
        return bad("contains NUL");
    }
    for part in path.split('/') {
        match part {
            "" => return bad("empty component"),
            "." => return bad("'.' component"),
            ".." => return bad("'..' component"),
            _ => {}
        }
    }
    Ok(())
}

/// Serializes `entries` canonically. Errors on a path that does not fit
/// ustar's 100 + 155 bytes, or on any path [`check_path`] rejects.
pub fn write(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = Vec::new();
    for pair in sorted.windows(2) {
        if pair[0].path == pair[1].path {
            return Err(format!("{:?} appears twice", pair[0].path));
        }
    }
    for entry in sorted {
        check_path(&entry.path)?;
        let (typeflag, size, link, data): (u8, usize, &str, &[u8]) = match &entry.kind {
            Kind::File(data) => (b'0', data.len(), "", data),
            Kind::Dir => (b'5', 0, "", &[]),
            Kind::Symlink(target) => (b'2', 0, target.as_str(), &[]),
        };
        let mut header = [0u8; BLOCK];
        let (prefix, name) = split_path(&entry.path)?;
        header[..name.len()].copy_from_slice(name.as_bytes());
        octal(
            &mut header[100..108],
            canonical_mode(&entry.kind, entry.mode) as u64,
        );
        octal(&mut header[108..116], 0); // uid
        octal(&mut header[116..124], 0); // gid
        octal(&mut header[124..136], size as u64);
        octal(&mut header[136..148], 0); // mtime
        header[156] = typeflag;
        if link.len() > 100 || link.contains('\0') {
            return Err(format!("symlink target of {:?} is too long", entry.path));
        }
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        let sum = checksum(&header);
        // Six octal digits, NUL, space: the traditional layout.
        let text = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(text.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
    }
    out.resize(out.len() + 2 * BLOCK, 0); // end-of-archive marker
    Ok(out)
}

/// Parses and validates a whole archive.
pub fn read(bytes: &[u8]) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut at = 0;
    loop {
        let header = bytes
            .get(at..at + BLOCK)
            .ok_or("layer ends without the end-of-archive marker")?;
        if header.iter().all(|&b| b == 0) {
            // Two zero blocks end the archive; nothing may follow but zeros.
            if bytes[at..].iter().any(|&b| b != 0) {
                return Err("data after the end-of-archive marker".into());
            }
            return Ok(entries);
        }
        if &header[257..263] != b"ustar\0" || &header[263..265] != b"00" {
            return Err(format!("entry at byte {at} is not ustar"));
        }
        let stored = parse_octal(&header[148..156]).ok_or("bad checksum field")?;
        if stored != checksum(header.try_into().expect("one block")) as u64 {
            return Err(format!("bad header checksum at byte {at}"));
        }
        let name = c_string(&header[..100])?;
        let prefix = c_string(&header[345..500])?;
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = path.strip_suffix('/').unwrap_or(&path).to_string();
        check_path(&path)?;
        if !seen.insert(path.clone()) {
            return Err(format!("{path:?} appears twice in the layer"));
        }
        let mode = parse_octal(&header[100..108]).ok_or("bad mode")? as u32 & 0o7777;
        let size = parse_octal(&header[124..136]).ok_or("bad size")? as usize;
        let data_at = at + BLOCK;
        let kind = match header[156] {
            b'0' | 0 => Kind::File(
                bytes
                    .get(data_at..data_at + size)
                    .ok_or_else(|| format!("{path:?} is cut short"))?
                    .to_vec(),
            ),
            b'5' => Kind::Dir,
            b'2' => {
                let target = c_string(&header[157..257])?;
                if target.is_empty() {
                    return Err(format!("symlink {path:?} has no target"));
                }
                Kind::Symlink(target)
            }
            other => {
                return Err(format!(
                "{path:?} has entry type {:?}: only files, directories and symlinks are allowed",
                other as char
            ))
            }
        };
        if !matches!(kind, Kind::File(_)) && size != 0 {
            return Err(format!("{path:?} is not a file but has data"));
        }
        entries.push(Entry { path, mode, kind });
        at = data_at + size.div_ceil(BLOCK) * BLOCK;
    }
}

fn split_path(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    // Split at a '/' so that the prefix fits 155 bytes and the name 100.
    path.char_indices()
        .filter(|&(i, c)| c == '/' && i <= 155 && path.len() - i - 1 <= 100)
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
        .next_back()
        .ok_or_else(|| format!("path {path:?} is too long for ustar"))
}

fn octal(field: &mut [u8], value: u64) {
    // Zero-padded digits, then a NUL terminator.
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    field[..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
}

fn parse_octal(field: &[u8]) -> Option<u64> {
    let text: Vec<u8> = field
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .filter(|&b| b != b' ')
        .collect();
    if text.is_empty() || !text.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(&text).ok()?, 8).ok()
}

/// The header's checksum: the sum of all bytes, with the checksum field
/// itself counted as eight spaces.
fn checksum(header: &[u8; BLOCK]) -> u32 {
    header
        .iter()
        .enumerate()
        .map(|(i, &b)| if (148..156).contains(&i) { b' ' } else { b } as u32)
        .sum()
}

fn c_string(field: &[u8]) -> Result<String, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| "a path is not UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, data: &str, mode: u32) -> Entry {
        Entry {
            path: path.into(),
            mode,
            kind: Kind::File(data.as_bytes().to_vec()),
        }
    }

    fn sample() -> Vec<Entry> {
        vec![
            file("bin/tool", "#!/bin/sh\n", 0o700),
            Entry {
                path: "bin".into(),
                mode: 0o700,
                kind: Kind::Dir,
            },
            Entry {
                path: "bin/sh".into(),
                mode: 0,
                kind: Kind::Symlink("busybox".into()),
            },
            file("etc/motd", "hello", 0o600),
            file(&format!("{}/deep", "d".repeat(150)), "x", 0o644),
        ]
    }

    #[test]
    fn round_trips_with_canonical_modes_and_order() {
        let bytes = write(&sample()).unwrap();
        assert_eq!(bytes.len() % 512, 0);
        let back = read(&bytes).unwrap();
        let paths: Vec<&str> = back.iter().map(|e| e.path.as_str()).collect();
        let mut want: Vec<String> = sample().into_iter().map(|e| e.path).collect();
        want.sort();
        assert_eq!(paths, want);
        let mode = |p: &str| back.iter().find(|e| e.path == p).unwrap().mode;
        assert_eq!(mode("bin"), 0o755);
        assert_eq!(mode("bin/tool"), 0o755); // owner-only exec becomes 0755
        assert_eq!(mode("etc/motd"), 0o644);
        assert_eq!(mode("bin/sh"), 0o777);
    }

    #[test]
    fn output_does_not_depend_on_input_order() {
        let mut reversed = sample();
        reversed.reverse();
        assert_eq!(write(&sample()).unwrap(), write(&reversed).unwrap());
    }

    #[test]
    fn unsafe_paths_are_refused_both_ways() {
        for path in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../../b",
            "a//b",
            "./a",
            "a/.",
            "a\0b",
        ] {
            assert!(check_path(path).is_err(), "accepted {path:?}");
            assert!(write(&[file(path, "", 0o644)]).is_err(), "wrote {path:?}");
        }
        // Built by hand, since write refuses: a '..' entry in a real archive.
        let mut bytes = write(&[file("aa/evil", "x", 0o644)]).unwrap();
        bytes[..7].copy_from_slice(b"../evil");
        fix_checksum(&mut bytes[..512]);
        let err = read(&bytes).unwrap_err();
        assert!(err.contains("'..'"), "{err}");
    }

    fn fix_checksum(header: &mut [u8]) {
        let sum = checksum((&*header).try_into().unwrap());
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    }

    #[test]
    fn devices_links_and_corruption_are_refused() {
        let good = write(&[file("dev", "", 0o644)]).unwrap();
        for (typeflag, what) in [
            (b'3', "char device"),
            (b'4', "block device"),
            (b'1', "hard link"),
            (b'6', "fifo"),
            (b'L', "GNU long name"),
            (b'x', "pax header"),
        ] {
            let mut bytes = good.clone();
            bytes[156] = typeflag;
            fix_checksum(&mut bytes[..512]);
            assert!(read(&bytes).is_err(), "accepted a {what}");
        }
        let mut flipped = good.clone();
        flipped[0] ^= 1;
        assert!(read(&flipped).unwrap_err().contains("checksum"));
        assert!(
            read(&good[..good.len() - 512 * 2]).is_err(),
            "no end marker"
        );
        let twice = [&good[..512], &good[..512], &good[512..]].concat();
        assert!(read(&twice).unwrap_err().contains("twice"));
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"junk");
        assert!(read(&trailing).is_err());
    }

    #[test]
    fn long_paths_use_the_prefix_field() {
        let long = format!("{}/{}", "p".repeat(150), "n".repeat(99));
        let back = read(&write(&[file(&long, "x", 0o644)]).unwrap()).unwrap();
        assert_eq!(back[0].path, long);
        let too_long = format!("{}/{}", "p".repeat(160), "n".repeat(99));
        assert!(write(&[file(&too_long, "x", 0o644)]).is_err());
    }
}
