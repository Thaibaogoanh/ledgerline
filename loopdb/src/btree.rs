//! B+tree over pages: ordered byte keys → byte values.
//!
//! Node layout (slotted page):
//!
//! ```text
//! 0   4  CRC-32 (page header, see page.rs)
//! 4   1  page type: 1 = leaf, 2 = internal
//! 5   1  reserved
//! 6   2  number of cells n
//! 8   2  offset of the lowest cell (start of the cell area)
//! 10  4  leaf: next leaf page id (0 = none)
//!        internal: rightmost child page id
//! 14  2  reserved
//! 16  2n slot array: offset of each cell, in key order
//! ... free space ...
//! cells, packed from the end of the page towards the slot array:
//!   leaf cell:     [key len u16][value len u16][key][value]
//!   internal cell: [key len u16][child u32][key]
//! ```
//!
//! An internal node with keys k0..k(n-1) has n+1 children: the child in cell
//! i holds keys < ki; the rightmost child holds keys >= k(n-1).
//!
//! The root page id never changes: when the root splits, its content moves
//! to a new page and the root becomes an internal node above it. Tables can
//! therefore store their root page id once in the catalog.
//!
//! Reads (lookup, descent) work on the page bytes through `View` without
//! allocating; adding a key to a leaf with room is done in place. Splits,
//! replacements and deletes decode the node, modify it and re-encode it
//! (which also compacts the cell area). Deletes never merge nodes (empty leaves stay in the chain, like
//! PostgreSQL before VACUUM). Concurrency is handled by the transaction
//! layer (copy-on-write pages), so no latches are needed here.

use std::ops::Bound;

use crate::error::{Error, Result};
use crate::page::{Page, PageId, PAGE_SIZE, PAGE_TYPE_INTERNAL, PAGE_TYPE_LEAF};
use crate::store::{PageRead, PageRef, PageWrite};

const HEADER: usize = 16;
const SLOT: usize = 2;

/// Largest cell allowed. Keeping cells under a quarter page guarantees that
/// both halves of a split fit and every node holds at least 4 cells.
pub const MAX_CELL: usize = (PAGE_SIZE - HEADER) / 4 - SLOT;

#[derive(Debug, Clone)]
enum Node {
    Leaf {
        entries: Vec<(Vec<u8>, Vec<u8>)>,
        next: PageId,
    },
    Internal {
        keys: Vec<Vec<u8>>,
        children: Vec<PageId>,
    },
}

fn leaf_cell_size(k: &[u8], v: &[u8]) -> usize {
    4 + k.len() + v.len()
}

fn internal_cell_size(k: &[u8]) -> usize {
    6 + k.len()
}

impl Node {
    fn encoded_size(&self) -> usize {
        HEADER
            + match self {
                Node::Leaf { entries, .. } => entries
                    .iter()
                    .map(|(k, v)| SLOT + leaf_cell_size(k, v))
                    .sum::<usize>(),
                Node::Internal { keys, .. } => keys
                    .iter()
                    .map(|k| SLOT + internal_cell_size(k))
                    .sum::<usize>(),
            }
    }

    fn fits(&self) -> bool {
        self.encoded_size() <= PAGE_SIZE
    }
}

fn corrupt(id: PageId, what: &str) -> Error {
    Error::Corrupt(format!("b+tree page {id}: {what}"))
}

fn decode(id: PageId, page: &Page) -> Result<Node> {
    let n = page.u16_at(6) as usize;
    let link = page.u32_at(10);
    if HEADER + n * SLOT > PAGE_SIZE {
        return Err(corrupt(id, "slot array overflows the page"));
    }
    let bytes = page.as_bytes();
    let slice = |off: usize, len: usize| -> Result<&[u8]> {
        bytes
            .get(off..off + len)
            .ok_or_else(|| corrupt(id, "cell out of bounds"))
    };
    match page.page_type() {
        PAGE_TYPE_LEAF => {
            let mut entries = Vec::with_capacity(n);
            for i in 0..n {
                let off = page.u16_at(HEADER + i * SLOT) as usize;
                let head = slice(off, 4)?;
                let klen = u16::from_le_bytes([head[0], head[1]]) as usize;
                let vlen = u16::from_le_bytes([head[2], head[3]]) as usize;
                let key = slice(off + 4, klen)?.to_vec();
                let val = slice(off + 4 + klen, vlen)?.to_vec();
                entries.push((key, val));
            }
            Ok(Node::Leaf {
                entries,
                next: link,
            })
        }
        PAGE_TYPE_INTERNAL => {
            let mut keys = Vec::with_capacity(n);
            let mut children = Vec::with_capacity(n + 1);
            for i in 0..n {
                let off = page.u16_at(HEADER + i * SLOT) as usize;
                let head = slice(off, 6)?;
                let klen = u16::from_le_bytes([head[0], head[1]]) as usize;
                children.push(u32::from_le_bytes(head[2..6].try_into().unwrap()));
                keys.push(slice(off + 6, klen)?.to_vec());
            }
            children.push(link);
            Ok(Node::Internal { keys, children })
        }
        t => Err(corrupt(id, &format!("unexpected page type {t}"))),
    }
}

/// Zero-copy, bounds-checked view of a node: reads keys, values and child
/// pointers straight from the page bytes. Lookups and tree descent use it, so
/// they allocate nothing; only modifications decode a node into `Node`.
struct View<'a> {
    id: PageId,
    b: &'a [u8],
    n: usize,
    leaf: bool,
}

impl<'a> View<'a> {
    fn new(id: PageId, page: &'a Page) -> Result<View<'a>> {
        let leaf = match page.page_type() {
            PAGE_TYPE_LEAF => true,
            PAGE_TYPE_INTERNAL => false,
            t => return Err(corrupt(id, &format!("unexpected page type {t}"))),
        };
        let n = page.u16_at(6) as usize;
        if HEADER + n * SLOT > PAGE_SIZE {
            return Err(corrupt(id, "slot array overflows the page"));
        }
        Ok(View {
            id,
            b: page.as_bytes(),
            n,
            leaf,
        })
    }

    fn u16(&self, off: usize) -> usize {
        u16::from_le_bytes([self.b[off], self.b[off + 1]]) as usize
    }

    fn slice(&self, off: usize, len: usize) -> Result<&'a [u8]> {
        self.b
            .get(off..off + len)
            .ok_or_else(|| corrupt(self.id, "cell out of bounds"))
    }

    fn cell(&self, i: usize) -> Result<usize> {
        let off = self.u16(HEADER + i * SLOT);
        if off < HEADER + self.n * SLOT || off + 4 > PAGE_SIZE {
            return Err(corrupt(self.id, "slot points outside the cell area"));
        }
        Ok(off)
    }

    fn key(&self, i: usize) -> Result<&'a [u8]> {
        let off = self.cell(i)?;
        let klen = self.u16(off);
        self.slice(off + if self.leaf { 4 } else { 6 }, klen)
    }

    fn value(&self, i: usize) -> Result<&'a [u8]> {
        let off = self.cell(i)?;
        let (klen, vlen) = (self.u16(off), self.u16(off + 2));
        self.slice(off + 4 + klen, vlen)
    }

    /// Child `i` of an internal node; `i == n` is the rightmost child.
    fn child(&self, i: usize) -> Result<PageId> {
        let at = if i == self.n { 10 } else { self.cell(i)? + 2 };
        Ok(u32::from_le_bytes(self.slice(at, 4)?.try_into().unwrap()))
    }

    /// Binary search: `Ok(i)` if key i equals `key`, else `Err(insert pos)`.
    fn search(&self, key: &[u8]) -> Result<std::result::Result<usize, usize>> {
        let (mut lo, mut hi) = (0, self.n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.key(mid)?.cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Ok(mid)),
            }
        }
        Ok(Err(lo))
    }

    /// Internal node: the child that may contain `key` (first key > `key`).
    fn child_for(&self, key: &[u8]) -> Result<PageId> {
        let i = match self.search(key)? {
            Ok(i) => i + 1, // keys equal to a separator live on its right
            Err(i) => i,
        };
        self.child(i)
    }

    /// Contiguous free bytes between the slot array and the cell area.
    fn free(&self) -> usize {
        self.u16(8).saturating_sub(HEADER + self.n * SLOT)
    }
}

/// Insert a new leaf cell at slot `i` in place (no decode/encode): write the
/// cell just below the cell area, shift the slot array right by one.
/// The caller checked that `free() >= SLOT + cell size`.
fn leaf_insert_in_place(page: &mut Page, i: usize, key: &[u8], val: &[u8]) {
    let n = page.u16_at(6) as usize;
    let start = page.u16_at(8) as usize - leaf_cell_size(key, val);
    let buf = page.as_bytes_mut();
    buf[start..start + 2].copy_from_slice(&(key.len() as u16).to_le_bytes());
    buf[start + 2..start + 4].copy_from_slice(&(val.len() as u16).to_le_bytes());
    buf[start + 4..start + 4 + key.len()].copy_from_slice(key);
    buf[start + 4 + key.len()..start + 4 + key.len() + val.len()].copy_from_slice(val);
    let slots = HEADER + i * SLOT;
    buf.copy_within(slots..HEADER + n * SLOT, slots + SLOT);
    page.put_u16(slots, start as u16);
    page.put_u16(6, (n + 1) as u16);
    page.put_u16(8, start as u16);
}

fn encode(node: &Node, page: &mut Page) {
    debug_assert!(node.fits());
    page.as_bytes_mut()[4..].fill(0);
    let mut cell_start = PAGE_SIZE;
    match node {
        Node::Leaf { entries, next } => {
            page.set_page_type(PAGE_TYPE_LEAF);
            page.put_u16(6, entries.len() as u16);
            page.put_u32(10, *next);
            for (i, (k, v)) in entries.iter().enumerate() {
                cell_start -= leaf_cell_size(k, v);
                let buf = page.as_bytes_mut();
                buf[cell_start..cell_start + 2].copy_from_slice(&(k.len() as u16).to_le_bytes());
                buf[cell_start + 2..cell_start + 4]
                    .copy_from_slice(&(v.len() as u16).to_le_bytes());
                buf[cell_start + 4..cell_start + 4 + k.len()].copy_from_slice(k);
                buf[cell_start + 4 + k.len()..cell_start + 4 + k.len() + v.len()]
                    .copy_from_slice(v);
                page.put_u16(HEADER + i * SLOT, cell_start as u16);
            }
        }
        Node::Internal { keys, children } => {
            page.set_page_type(PAGE_TYPE_INTERNAL);
            page.put_u16(6, keys.len() as u16);
            page.put_u32(10, *children.last().expect("internal node has children"));
            for (i, k) in keys.iter().enumerate() {
                cell_start -= internal_cell_size(k);
                let buf = page.as_bytes_mut();
                buf[cell_start..cell_start + 2].copy_from_slice(&(k.len() as u16).to_le_bytes());
                buf[cell_start + 2..cell_start + 6].copy_from_slice(&children[i].to_le_bytes());
                buf[cell_start + 6..cell_start + 6 + k.len()].copy_from_slice(k);
                page.put_u16(HEADER + i * SLOT, cell_start as u16);
            }
        }
    }
    page.put_u16(8, cell_start as u16);
}

/// Index of the child that may contain `key`.
fn child_index(keys: &[Vec<u8>], key: &[u8]) -> usize {
    keys.partition_point(|k| k.as_slice() <= key)
}

/// Split point for a list of cell sizes: first index where the left half
/// holds at least half of the bytes, clamped so both halves are non-empty.
fn split_point(sizes: impl Iterator<Item = usize> + Clone, len: usize) -> usize {
    let total: usize = sizes.clone().sum();
    let mut acc = 0;
    let mut mid = len / 2;
    for (i, s) in sizes.enumerate() {
        acc += s;
        if acc * 2 >= total {
            mid = i + 1;
            break;
        }
    }
    mid.clamp(1, len - 1)
}

type Split = Option<(Vec<u8>, PageId)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BTree {
    root: PageId,
}

impl BTree {
    /// Create an empty tree in a newly allocated page.
    pub fn create(tx: &mut impl PageWrite) -> Result<BTree> {
        let root = tx.allocate()?;
        encode(
            &Node::Leaf {
                entries: Vec::new(),
                next: 0,
            },
            tx.page_mut(root)?,
        );
        Ok(BTree { root })
    }

    pub fn open(root: PageId) -> BTree {
        BTree { root }
    }

    pub fn root(&self) -> PageId {
        self.root
    }

    fn check_size(key: &[u8], val: &[u8]) -> Result<()> {
        let size = leaf_cell_size(key, val).max(internal_cell_size(key));
        if size > MAX_CELL {
            return Err(Error::TooLarge {
                size,
                max: MAX_CELL,
            });
        }
        Ok(())
    }

    pub fn get(&self, tx: &impl PageRead, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut pid = self.root;
        loop {
            let page = tx.page(pid)?;
            let v = View::new(pid, &page)?;
            if !v.leaf {
                pid = v.child_for(key)?;
                continue;
            }
            return match v.search(key)? {
                Ok(i) => Ok(Some(v.value(i)?.to_vec())),
                Err(_) => Ok(None),
            };
        }
    }

    /// Insert or replace. Returns the previous value, if any.
    pub fn insert(
        &self,
        tx: &mut impl PageWrite,
        key: &[u8],
        val: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        Self::check_size(key, val)?;
        let (old, split) = self.insert_rec(tx, self.root, key, val)?;
        if let Some((sep, right)) = split {
            // Root split: move the left half out of the root page, then turn
            // the root into an internal node pointing at both halves.
            let left_node = decode(self.root, &*tx.page(self.root)?)?;
            let left = tx.allocate()?;
            encode(&left_node, tx.page_mut(left)?);
            let new_root = Node::Internal {
                keys: vec![sep],
                children: vec![left, right],
            };
            encode(&new_root, tx.page_mut(self.root)?);
        }
        Ok(old)
    }

    fn insert_rec(
        &self,
        tx: &mut impl PageWrite,
        pid: PageId,
        key: &[u8],
        val: &[u8],
    ) -> Result<(Option<Vec<u8>>, Split)> {
        // Fast paths that need no decode: descend through an internal node,
        // or add a new key to a leaf with enough contiguous free space.
        let (leaf, child, slot) = {
            let page = tx.page(pid)?;
            let v = View::new(pid, &page)?;
            if v.leaf {
                let slot = match v.search(key)? {
                    Err(i) if v.free() >= SLOT + leaf_cell_size(key, val) => Some(i),
                    _ => None,
                };
                (true, 0, slot)
            } else {
                (false, v.child_for(key)?, None)
            }
        };
        if let Some(i) = slot {
            leaf_insert_in_place(tx.page_mut(pid)?, i, key, val);
            return Ok((None, None));
        }
        if !leaf {
            let (old, split) = self.insert_rec(tx, child, key, val)?;
            let Some((sep, right)) = split else {
                return Ok((old, None));
            };
            return self.absorb_split(tx, pid, sep, right).map(|s| (old, s));
        }
        match decode(pid, &*tx.page(pid)?)? {
            Node::Leaf { mut entries, next } => {
                let old = match entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
                    Ok(i) => Some(std::mem::replace(&mut entries[i].1, val.to_vec())),
                    Err(i) => {
                        entries.insert(i, (key.to_vec(), val.to_vec()));
                        None
                    }
                };
                let node = Node::Leaf { entries, next };
                if node.fits() {
                    encode(&node, tx.page_mut(pid)?);
                    return Ok((old, None));
                }
                let Node::Leaf { mut entries, next } = node else {
                    unreachable!()
                };
                let len = entries.len();
                let mid = split_point(
                    entries.iter().map(|(k, v)| SLOT + leaf_cell_size(k, v)),
                    len,
                );
                let right_entries = entries.split_off(mid);
                let sep = right_entries[0].0.clone();
                let right = tx.allocate()?;
                encode(
                    &Node::Leaf {
                        entries: right_entries,
                        next,
                    },
                    tx.page_mut(right)?,
                );
                encode(
                    &Node::Leaf {
                        entries,
                        next: right,
                    },
                    tx.page_mut(pid)?,
                );
                Ok((old, Some((sep, right))))
            }
            Node::Internal { .. } => unreachable!("internal nodes take the fast path"),
        }
    }

    /// A child of internal node `pid` split: insert the separator and the
    /// new right sibling; split `pid` itself if it overflows.
    fn absorb_split(
        &self,
        tx: &mut impl PageWrite,
        pid: PageId,
        sep: Vec<u8>,
        right: PageId,
    ) -> Result<Split> {
        match decode(pid, &*tx.page(pid)?)? {
            Node::Leaf { .. } => Err(corrupt(pid, "split reported by a leaf's parent leaf")),
            Node::Internal {
                mut keys,
                mut children,
            } => {
                let i = child_index(&keys, &sep);
                keys.insert(i, sep);
                children.insert(i + 1, right);
                let node = Node::Internal { keys, children };
                if node.fits() {
                    encode(&node, tx.page_mut(pid)?);
                    return Ok(None);
                }
                let Node::Internal {
                    mut keys,
                    mut children,
                } = node
                else {
                    unreachable!()
                };
                let len = keys.len();
                // Index of the key promoted to the parent; it must leave at
                // least one key on each side.
                let m = split_point(keys.iter().map(|k| SLOT + internal_cell_size(k)), len)
                    .clamp(1, len - 2);
                let right_keys = keys.split_off(m + 1);
                let promoted = keys.pop().expect("m >= 1");
                let right_children = children.split_off(m + 1);
                let rid = tx.allocate()?;
                encode(
                    &Node::Internal {
                        keys: right_keys,
                        children: right_children,
                    },
                    tx.page_mut(rid)?,
                );
                encode(&Node::Internal { keys, children }, tx.page_mut(pid)?);
                Ok(Some((promoted, rid)))
            }
        }
    }

    /// Remove a key. Returns its value, if it existed.
    pub fn delete(&self, tx: &mut impl PageWrite, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut pid = self.root;
        loop {
            {
                let page = tx.page(pid)?;
                let v = View::new(pid, &page)?;
                if !v.leaf {
                    pid = v.child_for(key)?;
                    continue;
                }
                if v.search(key)?.is_err() {
                    return Ok(None); // absent: no copy-on-write of the leaf
                }
            }
            match decode(pid, &*tx.page(pid)?)? {
                Node::Internal { .. } => unreachable!("checked above"),
                Node::Leaf { mut entries, next } => {
                    let Ok(i) = entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) else {
                        return Ok(None);
                    };
                    let (_, old) = entries.remove(i);
                    encode(&Node::Leaf { entries, next }, tx.page_mut(pid)?);
                    return Ok(Some(old));
                }
            }
        }
    }

    /// Iterate over keys in `[lower, upper]` (per the bounds), in key order.
    pub fn range<'t, T: PageRead>(
        &self,
        tx: &'t T,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<RangeIter<'t, T>> {
        // Descend to the leaf that may hold the lower bound.
        let mut pid = self.root;
        let (page, pos) = loop {
            let page = tx.page(pid)?;
            let v = View::new(pid, &page)?;
            if v.leaf {
                // First slot >= / > the lower bound.
                let pos = match lower {
                    Bound::Unbounded => 0,
                    Bound::Included(k) => match v.search(k)? {
                        Ok(i) | Err(i) => i,
                    },
                    Bound::Excluded(k) => match v.search(k)? {
                        Ok(i) => i + 1,
                        Err(i) => i,
                    },
                };
                drop(v);
                break (page, pos);
            }
            pid = match lower {
                Bound::Unbounded => v.child(0)?,
                Bound::Included(k) | Bound::Excluded(k) => v.child_for(k)?,
            };
        };
        Ok(RangeIter {
            tx,
            pid,
            page: Some(page),
            pos,
            upper: match upper {
                Bound::Unbounded => Bound::Unbounded,
                Bound::Included(u) => Bound::Included(u.to_vec()),
                Bound::Excluded(u) => Bound::Excluded(u.to_vec()),
            },
        })
    }

    /// Number of leaf pages: down the leftmost path, then along the sibling
    /// links. Reads one page per leaf (ANALYZE has just read them all).
    pub fn leaf_pages(&self, tx: &impl PageRead) -> Result<u64> {
        let mut pid = self.root;
        loop {
            let page = tx.page(pid)?;
            let v = View::new(pid, &page)?;
            if v.leaf {
                break;
            }
            pid = v.child(0)?;
        }
        let mut n = 0u64;
        while pid != 0 {
            n += 1;
            pid = tx.page(pid)?.u32_at(10);
        }
        Ok(n)
    }

    /// Count pages reachable from the root, by level (for tests and stats).
    pub fn height(&self, tx: &impl PageRead) -> Result<usize> {
        let mut h = 1;
        let mut pid = self.root;
        while let Node::Internal { children, .. } = decode(pid, &*tx.page(pid)?)? {
            pid = children[0];
            h += 1;
        }
        Ok(h)
    }
}

/// Iterator over a key range. It holds the current leaf page (a cheap
/// `Arc` clone of the cached page, or a borrow of a private page) and a slot
/// position; only the entries actually returned are copied out.
pub struct RangeIter<'t, T: PageRead> {
    tx: &'t T,
    pid: PageId,
    /// `None` once the iterator is exhausted or failed.
    page: Option<PageRef<'t>>,
    pos: usize,
    upper: Bound<Vec<u8>>,
}

impl<T: PageRead> RangeIter<'_, T> {
    fn step(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        loop {
            let Some(page) = &self.page else {
                return Ok(None);
            };
            let v = View::new(self.pid, page)?;
            if !v.leaf {
                return Err(corrupt(self.pid, "leaf chain points at an internal node"));
            }
            if self.pos < v.n {
                let k = v.key(self.pos)?;
                let past_end = match &self.upper {
                    Bound::Unbounded => false,
                    Bound::Included(u) => k > u.as_slice(),
                    Bound::Excluded(u) => k >= u.as_slice(),
                };
                if past_end {
                    self.page = None;
                    return Ok(None);
                }
                let item = (k.to_vec(), v.value(self.pos)?.to_vec());
                self.pos += 1;
                return Ok(Some(item));
            }
            // Leaf exhausted: follow the sibling link.
            let next = page.u32_at(10);
            self.page = None;
            if next == 0 {
                return Ok(None);
            }
            self.page = Some(self.tx.page(next)?);
            self.pid = next;
            self.pos = 0;
        }
    }
}

/// `f(key, value)` over entries in place; `false` stops (`RangeIter::visit`).
pub type Visitor<'a> = dyn FnMut(&[u8], &[u8]) -> Result<bool> + 'a;

impl<T: PageRead> RangeIter<'_, T> {
    /// The remaining entries without copying them: `f(key, value)` sees
    /// slices of the page, and returns `false` to stop. One `View` per
    /// leaf instead of one per entry; for scans that decode in place
    /// (docs/loopdb/22 §2).
    pub fn visit(&mut self, f: &mut Visitor) -> Result<()> {
        loop {
            // Taken: after an error or the end the iterator is exhausted.
            let Some(page) = self.page.take() else {
                return Ok(());
            };
            let v = View::new(self.pid, &page)?;
            if !v.leaf {
                return Err(corrupt(self.pid, "leaf chain points at an internal node"));
            }
            while self.pos < v.n {
                let k = v.key(self.pos)?;
                let past_end = match &self.upper {
                    Bound::Unbounded => false,
                    Bound::Included(u) => k > u.as_slice(),
                    Bound::Excluded(u) => k >= u.as_slice(),
                };
                if past_end {
                    return Ok(());
                }
                let val = v.value(self.pos)?;
                self.pos += 1;
                if !f(k, val)? {
                    self.page = Some(page);
                    return Ok(());
                }
            }
            let next = page.u32_at(10);
            if next == 0 {
                return Ok(());
            }
            self.page = Some(self.tx.page(next)?);
            self.pid = next;
            self.pos = 0;
        }
    }
}

impl<T: PageRead> Iterator for RangeIter<'_, T> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.step() {
            Ok(item) => item.map(Ok),
            Err(e) => {
                self.page = None; // stop after the first error
                Some(Err(e))
            }
        }
    }
}
