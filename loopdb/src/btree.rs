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
//! Simplifications, documented in docs/loopdb/05-btree.md: nodes are decoded
//! into memory, modified and re-encoded (instead of editing slots in place),
//! and deletes never merge nodes (empty leaves stay in the chain, like
//! PostgreSQL before VACUUM). Concurrency is handled by the transaction
//! layer (copy-on-write pages), so no latches are needed here.

use std::ops::Bound;

use crate::error::{Error, Result};
use crate::page::{Page, PageId, PAGE_SIZE, PAGE_TYPE_INTERNAL, PAGE_TYPE_LEAF};
use crate::store::{PageRead, PageWrite};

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
            match decode(pid, &*tx.page(pid)?)? {
                Node::Internal { keys, children } => pid = children[child_index(&keys, key)],
                Node::Leaf { entries, .. } => {
                    return Ok(entries
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| entries[i].1.clone()));
                }
            }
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
            Node::Internal {
                mut keys,
                mut children,
            } => {
                let i = child_index(&keys, key);
                let (old, split) = self.insert_rec(tx, children[i], key, val)?;
                let Some((sep, right)) = split else {
                    return Ok((old, None));
                };
                keys.insert(i, sep);
                children.insert(i + 1, right);
                let node = Node::Internal { keys, children };
                if node.fits() {
                    encode(&node, tx.page_mut(pid)?);
                    return Ok((old, None));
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
                Ok((old, Some((promoted, rid))))
            }
        }
    }

    /// Remove a key. Returns its value, if it existed.
    pub fn delete(&self, tx: &mut impl PageWrite, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut pid = self.root;
        loop {
            match decode(pid, &*tx.page(pid)?)? {
                Node::Internal { keys, children } => pid = children[child_index(&keys, key)],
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
        let mut pid = self.root;
        let (entries, next) = loop {
            match decode(pid, &*tx.page(pid)?)? {
                Node::Internal { keys, children } => {
                    pid = match lower {
                        Bound::Unbounded => children[0],
                        Bound::Included(k) | Bound::Excluded(k) => children[child_index(&keys, k)],
                    }
                }
                Node::Leaf { entries, next } => break (entries, next),
            }
        };
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|(k, _)| match lower {
                Bound::Unbounded => true,
                Bound::Included(l) => k.as_slice() >= l,
                Bound::Excluded(l) => k.as_slice() > l,
            })
            .collect();
        Ok(RangeIter {
            tx,
            entries: entries.into_iter(),
            next,
            upper: match upper {
                Bound::Unbounded => Bound::Unbounded,
                Bound::Included(u) => Bound::Included(u.to_vec()),
                Bound::Excluded(u) => Bound::Excluded(u.to_vec()),
            },
            done: false,
        })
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

pub struct RangeIter<'t, T: PageRead> {
    tx: &'t T,
    entries: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
    next: PageId,
    upper: Bound<Vec<u8>>,
    done: bool,
}

impl<T: PageRead> Iterator for RangeIter<'_, T> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            if let Some((k, v)) = self.entries.next() {
                let past_end = match &self.upper {
                    Bound::Unbounded => false,
                    Bound::Included(u) => k > *u,
                    Bound::Excluded(u) => k >= *u,
                };
                if past_end {
                    self.done = true;
                    return None;
                }
                return Some(Ok((k, v)));
            }
            if self.next == 0 {
                self.done = true;
                return None;
            }
            let pid = self.next;
            let page = match self.tx.page(pid) {
                Ok(p) => p,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            match decode(pid, &page) {
                Ok(Node::Leaf { entries, next }) => {
                    self.entries = entries.into_iter();
                    self.next = next;
                }
                Ok(Node::Internal { .. }) => {
                    self.done = true;
                    return Some(Err(corrupt(pid, "leaf chain points at an internal node")));
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}
