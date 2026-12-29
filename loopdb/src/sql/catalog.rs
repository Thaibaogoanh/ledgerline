//! The system catalog: table and index definitions, stored in the B+tree
//! rooted at page 1 (`CATALOG_ROOT`).
//!
//! | catalog key        | value |
//! |--------------------|-------|
//! | `"t" 0x00 <table>` | serialized `TableDef` |
//! | `"i" 0x00 <index>` | owning table name |
//! | `"p" 0x00 <len u16><table><user>` | privileges of `user` on `table` (one byte, see `authz`) |
//! | `"d" 0x00 <user>`  | privileges of `user` on the database |
//! | `"s" 0x00 <len u16><table><chunk u16>` | `ANALYZE` statistics of `table`, in chunks (see `stats`) |
//! | `"h" 0x00 <len u16><table>` | 64-bit hash of those statistics (`stats_stamp`) |
//!
//! Privilege keys carry the table name's length instead of a separator, so no
//! table or user name, whatever it contains, can make two keys collide.
//!
//! The catalog is read through the same transaction as the data, so DDL is
//! transactional for free: a `CREATE TABLE` inside a rolled-back
//! transaction never existed, and readers see the schema of their snapshot.

use super::stats::TableStats;
use super::value::{put_str, DataType, Reader};
use crate::btree::BTree;
use crate::db::CATALOG_ROOT;
use crate::error::{Error, Result};
use crate::page::PageId;
use crate::store::{PageRead, PageWrite};

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexDef {
    pub name: String,
    /// Positions of the indexed columns in the table.
    pub columns: Vec<usize>,
    pub unique: bool,
    pub root: PageId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<Column>,
    /// Positions of the primary-key columns; empty means the table is keyed
    /// by a hidden, ever-increasing row id.
    pub pk: Vec<usize>,
    /// Root of the B+tree holding `key(pk) -> row`.
    pub root: PageId,
    pub indexes: Vec<IndexDef>,
    /// Next hidden row id (tables without a primary key).
    pub next_rowid: u64,
    /// Who created the table. Empty for tables created before privileges
    /// existed (format version 1): only superusers own those.
    pub owner: String,
}

impl TableDef {
    pub fn types(&self) -> Vec<DataType> {
        self.columns.iter().map(|c| c.ty).collect()
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = vec![2u8]; // format version
        put_str(&mut out, &self.name);
        put_str(&mut out, &self.owner);
        out.extend_from_slice(&self.root.to_le_bytes());
        out.extend_from_slice(&self.next_rowid.to_le_bytes());
        out.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            put_str(&mut out, &c.name);
            out.push(c.ty.tag());
            out.push(c.not_null as u8);
        }
        out.extend_from_slice(&(self.pk.len() as u16).to_le_bytes());
        for &p in &self.pk {
            out.extend_from_slice(&(p as u16).to_le_bytes());
        }
        out.extend_from_slice(&(self.indexes.len() as u16).to_le_bytes());
        for ix in &self.indexes {
            put_str(&mut out, &ix.name);
            out.extend_from_slice(&ix.root.to_le_bytes());
            out.push(ix.unique as u8);
            out.extend_from_slice(&(ix.columns.len() as u16).to_le_bytes());
            for &c in &ix.columns {
                out.extend_from_slice(&(c as u16).to_le_bytes());
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<TableDef> {
        let mut r = Reader::new(bytes);
        let version = r.u8()?;
        if version != 1 && version != 2 {
            return Err(Error::Corrupt("unknown catalog entry version".into()));
        }
        let name = r.str()?;
        let owner = if version == 2 {
            r.str()?
        } else {
            String::new()
        };
        let root = r.u32()?;
        let next_rowid = r.u64()?;
        let n = r.u16()?;
        let mut columns = Vec::with_capacity(n as usize);
        for _ in 0..n {
            columns.push(Column {
                name: r.str()?,
                ty: DataType::from_tag(r.u8()?)?,
                not_null: r.u8()? != 0,
            });
        }
        let n = r.u16()?;
        let mut pk = Vec::new();
        for _ in 0..n {
            pk.push(r.u16()? as usize);
        }
        let n = r.u16()?;
        let mut indexes = Vec::new();
        for _ in 0..n {
            let name = r.str()?;
            let root = r.u32()?;
            let unique = r.u8()? != 0;
            let m = r.u16()?;
            let mut cols = Vec::new();
            for _ in 0..m {
                cols.push(r.u16()? as usize);
            }
            indexes.push(IndexDef {
                name,
                columns: cols,
                unique,
                root,
            });
        }
        Ok(TableDef {
            name,
            columns,
            pk,
            root,
            indexes,
            next_rowid,
            owner,
        })
    }
}

fn table_key(name: &str) -> Vec<u8> {
    let mut k = b"t\0".to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

fn index_key(name: &str) -> Vec<u8> {
    let mut k = b"i\0".to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

fn catalog() -> BTree {
    BTree::open(CATALOG_ROOT)
}

pub fn get_table(tx: &impl PageRead, name: &str) -> Result<Option<TableDef>> {
    match catalog().get(tx, &table_key(name))? {
        Some(v) => Ok(Some(TableDef::decode(&v)?)),
        None => Ok(None),
    }
}

pub fn require_table(tx: &impl PageRead, name: &str) -> Result<TableDef> {
    get_table(tx, name)?
        .ok_or_else(|| Error::sql("42P01", format!("relation \"{name}\" does not exist")))
}

pub fn put_table(tx: &mut impl PageWrite, def: &TableDef) -> Result<()> {
    catalog().insert(tx, &table_key(&def.name), &def.encode())?;
    Ok(())
}

pub fn drop_table(tx: &mut impl PageWrite, def: &TableDef) -> Result<()> {
    // The table's pages are not reclaimed yet (no free list); see
    // docs/loopdb/07-sql-layer.md "Giới hạn".
    for ix in &def.indexes {
        catalog().delete(tx, &index_key(&ix.name))?;
    }
    // The grants go with the table: a new table of the same name starts
    // with none, instead of inheriting who could read the old one.
    use std::ops::Bound;
    let prefix = privilege_prefix(&def.name);
    let mut end = prefix.clone();
    end.push(0xFF); // user names are UTF-8: never a 0xFF byte
    let mut keys = Vec::new();
    for item in catalog().range(tx, Bound::Included(&prefix[..]), Bound::Excluded(&end[..]))? {
        keys.push(item?.0);
    }
    for k in keys {
        catalog().delete(tx, &k)?;
    }
    // Statistics too: a new table of the same name must not be planned
    // with the old one's row counts.
    delete_stats(tx, &def.name)?;
    catalog().delete(tx, &table_key(&def.name))?;
    Ok(())
}

/// Statistics are larger than one B+tree cell (`MAX_CELL`, about 2 KiB:
/// 100 MCVs and 101 histogram bounds per column), so they are stored in
/// chunks: `"s" 0x00 <len u16><table> <chunk u16, big-endian>`. Big-endian
/// so the chunks sort in order; the length prefix so table `a` never sees
/// the chunks of table `ab`.
const STATS_CHUNK: usize = 1024;

fn stats_prefix(table: &str) -> Vec<u8> {
    let mut k = b"s\0".to_vec();
    k.extend_from_slice(&(table.len() as u16).to_le_bytes());
    k.extend_from_slice(table.as_bytes());
    k
}

fn stats_chunks(tx: &impl PageRead, table: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    use std::ops::Bound;
    let prefix = stats_prefix(table);
    let mut end = prefix.clone();
    end.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // past any 2-byte chunk number
    let mut out = Vec::new();
    for item in catalog().range(tx, Bound::Included(&prefix[..]), Bound::Excluded(&end[..]))? {
        out.push(item?);
    }
    Ok(out)
}

/// The statistics of `def`, if it was analyzed (and its columns have not
/// changed shape since).
pub fn get_stats(tx: &impl PageRead, def: &TableDef) -> Result<Option<TableStats>> {
    match get_stats_bytes(tx, &def.name)? {
        Some(bytes) => TableStats::decode(&bytes, &def.types()),
        None => Ok(None),
    }
}

/// The encoded statistics of `table`, undecoded (the planner caches the
/// decoded form and compares these bytes to know it is current).
pub fn get_stats_bytes(tx: &impl PageRead, table: &str) -> Result<Option<Vec<u8>>> {
    let chunks = stats_chunks(tx, table)?;
    if chunks.is_empty() {
        return Ok(None);
    }
    Ok(Some(chunks.into_iter().flat_map(|(_, v)| v).collect()))
}

/// The hash of `table`'s encoded statistics, written by the same ANALYZE
/// as the chunks. One point read, where the chunks are a range read of
/// several KiB (12 µs for 4 columns): the planner reads the stamp on every
/// plan and the chunks only when the stamp changed. `None`: never analyzed,
/// or analyzed before stamps existed (then the planner reads the chunks).
pub fn get_stats_stamp(tx: &impl PageRead, table: &str) -> Result<Option<u64>> {
    Ok(catalog()
        .get(tx, &stamp_key(table))?
        .and_then(|v| <[u8; 8]>::try_from(v.as_slice()).ok())
        .map(u64::from_le_bytes))
}

/// FNV-1a, 64 bits, of encoded statistics. A hash of the contents, not a
/// counter: a counter would roll back with an aborted ANALYZE and the next
/// one would reuse its number for different statistics. A collision would
/// only make the planner use another table state's statistics: a worse
/// plan, never wrong rows.
pub fn stats_stamp(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn stamp_key(table: &str) -> Vec<u8> {
    let mut k = stats_prefix(table);
    k[0] = b'h';
    k
}

pub fn put_stats(tx: &mut impl PageWrite, table: &str, stats: &TableStats) -> Result<()> {
    delete_stats(tx, table)?; // the new statistics may have fewer chunks
    let bytes = stats.encode();
    catalog().insert(tx, &stamp_key(table), &stats_stamp(&bytes).to_le_bytes())?;
    for (i, chunk) in bytes.chunks(STATS_CHUNK).enumerate() {
        let n = u16::try_from(i).map_err(|_| Error::sql("54000", "statistics too large"))?;
        let mut k = stats_prefix(table);
        k.extend_from_slice(&n.to_be_bytes());
        catalog().insert(tx, &k, chunk)?;
    }
    Ok(())
}

fn delete_stats(tx: &mut impl PageWrite, table: &str) -> Result<()> {
    for (k, _) in stats_chunks(tx, table)? {
        catalog().delete(tx, &k)?;
    }
    catalog().delete(tx, &stamp_key(table))?;
    Ok(())
}

fn privilege_prefix(table: &str) -> Vec<u8> {
    let mut k = b"p\0".to_vec();
    k.extend_from_slice(&(table.len() as u16).to_le_bytes());
    k.extend_from_slice(table.as_bytes());
    k
}

fn privilege_key(table: &str, user: &str) -> Vec<u8> {
    let mut k = privilege_prefix(table);
    k.extend_from_slice(user.as_bytes());
    k
}

fn database_privilege_key(user: &str) -> Vec<u8> {
    let mut k = b"d\0".to_vec();
    k.extend_from_slice(user.as_bytes());
    k
}

fn get_bits(tx: &impl PageRead, key: &[u8]) -> Result<u8> {
    Ok(catalog()
        .get(tx, key)?
        .and_then(|v| v.first().copied())
        .unwrap_or(0))
}

fn set_bits(tx: &mut impl PageWrite, key: &[u8], bits: u8) -> Result<()> {
    if bits == 0 {
        catalog().delete(tx, key)?;
    } else {
        catalog().insert(tx, key, &[bits])?;
    }
    Ok(())
}

/// What was granted to `user` on `table` (ownership not included).
pub fn get_privileges(tx: &impl PageRead, table: &str, user: &str) -> Result<u8> {
    get_bits(tx, &privilege_key(table, user))
}

pub fn set_privileges(tx: &mut impl PageWrite, table: &str, user: &str, bits: u8) -> Result<()> {
    set_bits(tx, &privilege_key(table, user), bits)
}

pub fn get_database_privileges(tx: &impl PageRead, user: &str) -> Result<u8> {
    get_bits(tx, &database_privilege_key(user))
}

pub fn set_database_privileges(tx: &mut impl PageWrite, user: &str, bits: u8) -> Result<()> {
    set_bits(tx, &database_privilege_key(user), bits)
}

pub fn index_exists(tx: &impl PageRead, name: &str) -> Result<bool> {
    Ok(catalog().get(tx, &index_key(name))?.is_some())
}

pub fn register_index(tx: &mut impl PageWrite, index: &str, table: &str) -> Result<()> {
    catalog().insert(tx, &index_key(index), table.as_bytes())?;
    Ok(())
}

pub fn list_tables(tx: &impl PageRead) -> Result<Vec<TableDef>> {
    use std::ops::Bound;
    let mut out = Vec::new();
    for item in catalog().range(tx, Bound::Included(b"t\0"), Bound::Excluded(b"t\x01"))? {
        let (_, v) = item?;
        out.push(TableDef::decode(&v)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_def_roundtrip() {
        let def = TableDef {
            name: "entries".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    ty: DataType::Int,
                    not_null: true,
                },
                Column {
                    name: "account".into(),
                    ty: DataType::Text,
                    not_null: false,
                },
            ],
            pk: vec![0],
            root: 7,
            indexes: vec![IndexDef {
                name: "by_acct".into(),
                columns: vec![1],
                unique: false,
                root: 9,
            }],
            next_rowid: 3,
            owner: "alice".into(),
        };
        assert_eq!(TableDef::decode(&def.encode()).unwrap(), def);
    }

    /// A catalog written before privileges existed still opens; its tables
    /// have no owner.
    #[test]
    fn version_1_entries_decode_without_owner() {
        let def = TableDef {
            name: "old".into(),
            columns: Vec::new(),
            pk: Vec::new(),
            root: 3,
            indexes: Vec::new(),
            next_rowid: 1,
            owner: "bob".into(),
        };
        let v2 = def.encode();
        // Version 1 is version 2 without the owner string (u16 length + bytes).
        let owner_at = 1 + 2 + def.name.len();
        let mut v1 = vec![1u8];
        v1.extend_from_slice(&v2[1..owner_at]);
        v1.extend_from_slice(&v2[owner_at + 2 + def.owner.len()..]);
        let old = TableDef::decode(&v1).unwrap();
        assert_eq!(old.owner, "");
        assert_eq!(old.root, 3);
    }
}
