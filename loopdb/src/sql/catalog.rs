//! The system catalog: table and index definitions, stored in the B+tree
//! rooted at page 1 (`CATALOG_ROOT`).
//!
//! | catalog key        | value |
//! |--------------------|-------|
//! | `"t" 0x00 <table>` | serialized `TableDef` |
//! | `"i" 0x00 <index>` | owning table name |
//!
//! The catalog is read through the same transaction as the data, so DDL is
//! transactional for free: a `CREATE TABLE` inside a rolled-back
//! transaction never existed, and readers see the schema of their snapshot.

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
}

impl TableDef {
    pub fn types(&self) -> Vec<DataType> {
        self.columns.iter().map(|c| c.ty).collect()
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = vec![1u8]; // format version
        put_str(&mut out, &self.name);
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
        if r.u8()? != 1 {
            return Err(Error::Corrupt("unknown catalog entry version".into()));
        }
        let name = r.str()?;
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
    catalog().delete(tx, &table_key(&def.name))?;
    Ok(())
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
        };
        assert_eq!(TableDef::decode(&def.encode()).unwrap(), def);
    }
}
