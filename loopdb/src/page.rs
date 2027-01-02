//! Fixed-size pages: the unit of every read, write, cache entry and WAL frame.
//!
//! Layout shared by all page types:
//!
//! ```text
//! offset  size  field
//! 0       4     CRC-32 of bytes 4..PAGE_SIZE (written by `seal`)
//! 4       1     page type
//! 5..     -     type-specific content
//! ```

use crate::error::{Error, Result};

/// 8 KiB, the same page size PostgreSQL uses.
pub const PAGE_SIZE: usize = 8192;

pub type PageId = u32;

pub const PAGE_TYPE_FREE: u8 = 0;
pub const PAGE_TYPE_LEAF: u8 = 1;
pub const PAGE_TYPE_INTERNAL: u8 = 2;
pub const PAGE_TYPE_META: u8 = 3;

#[derive(Clone)]
pub struct Page {
    buf: Box<[u8; PAGE_SIZE]>,
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Page(type={})", self.page_type())
    }
}

impl Page {
    pub fn new() -> Self {
        let buf: Box<[u8; PAGE_SIZE]> = vec![0u8; PAGE_SIZE]
            .into_boxed_slice()
            .try_into()
            .expect("PAGE_SIZE-length vector");
        Page { buf }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut p = Page::new();
        p.buf.copy_from_slice(bytes);
        p
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..]
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.buf[..]
    }

    fn compute_checksum(&self) -> u32 {
        crate::crc32::hash(&self.buf[4..])
    }

    /// Store the checksum. Called right before a page leaves memory.
    pub fn seal(&mut self) {
        let c = self.compute_checksum();
        self.buf[0..4].copy_from_slice(&c.to_le_bytes());
    }

    /// `seal`, and return the CRC32 of the whole sealed page (what a WAL
    /// frame checksum needs), from the one pass over `buf[4..]`: the CRC of
    /// the 4 checksum bytes is joined to it with `crc32::Combiner`.
    pub fn seal_with_crc(&mut self) -> u32 {
        static TAIL: std::sync::OnceLock<crate::crc32::Combiner> = std::sync::OnceLock::new();
        let tail = crate::crc32::hash(&self.buf[4..]);
        self.buf[0..4].copy_from_slice(&tail.to_le_bytes());
        let head = crate::crc32::hash(&self.buf[0..4]);
        TAIL.get_or_init(|| crate::crc32::Combiner::new(PAGE_SIZE as u64 - 4))
            .combine(head, tail)
    }

    /// Check the checksum of a page just read from disk.
    pub fn verify(&self, id: PageId) -> Result<()> {
        let stored = self.u32_at(0);
        let actual = self.compute_checksum();
        if stored != actual {
            return Err(Error::Corrupt(format!(
                "page {id}: checksum mismatch (stored {stored:#010x}, computed {actual:#010x})"
            )));
        }
        Ok(())
    }

    pub fn page_type(&self) -> u8 {
        self.buf[4]
    }

    pub fn set_page_type(&mut self, t: u8) {
        self.buf[4] = t;
    }

    pub fn u16_at(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.buf[off], self.buf[off + 1]])
    }

    pub fn put_u16(&mut self, off: usize, v: u16) {
        self.buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }

    pub fn u32_at(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.buf[off..off + 4].try_into().unwrap())
    }

    pub fn put_u32(&mut self, off: usize, v: u32) {
        self.buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_with_crc_gives_the_crc_of_the_sealed_page() {
        let mut p = Page::new();
        p.set_page_type(PAGE_TYPE_LEAF);
        for (i, b) in p.as_bytes_mut().iter_mut().enumerate().skip(4) {
            *b = (i * 31 % 251) as u8;
        }
        let crc = p.seal_with_crc();
        assert!(p.verify(7).is_ok());
        assert_eq!(crc, crate::crc32::hash(p.as_bytes()));
    }

    #[test]
    fn seal_then_verify_and_detect_bit_flip() {
        let mut p = Page::new();
        p.set_page_type(PAGE_TYPE_LEAF);
        p.as_bytes_mut()[100] = 42;
        p.seal();
        assert!(p.verify(7).is_ok());

        p.as_bytes_mut()[5000] ^= 0x01; // one flipped bit
        let err = p.verify(7).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
    }
}
