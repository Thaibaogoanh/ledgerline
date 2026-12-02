//! The interface between data structures (B+tree) and transactions.
//!
//! The B+tree never touches files, the cache or the WAL. It asks a
//! transaction for pages. A read transaction serves pages from its snapshot;
//! a write transaction additionally keeps private, copy-on-write versions of
//! the pages it modifies until commit.

use std::ops::Deref;
use std::sync::Arc;

use crate::error::Result;
use crate::page::{Page, PageId};

/// A page borrowed from a transaction.
pub enum PageRef<'a> {
    /// A committed version shared with other readers through the cache.
    Shared(Arc<Page>),
    /// A page already modified by the current write transaction.
    Local(&'a Page),
}

impl Deref for PageRef<'_> {
    type Target = Page;
    fn deref(&self) -> &Page {
        match self {
            PageRef::Shared(p) => p,
            PageRef::Local(p) => p,
        }
    }
}

pub trait PageRead {
    fn page(&self, id: PageId) -> Result<PageRef<'_>>;
}

pub trait PageWrite: PageRead {
    /// Mutable access to a page; the first call copies it into the
    /// transaction's private dirty set (copy-on-write).
    fn page_mut(&mut self, id: PageId) -> Result<&mut Page>;

    /// Allocate a new, zeroed page at the end of the database.
    fn allocate(&mut self) -> Result<PageId>;
}
