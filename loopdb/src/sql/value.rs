//! SQL values, types, and their two on-disk encodings.
//!
//! * **Row encoding** (`encode_row` / `decode_row`): compact, used for the
//!   value part of a B+tree entry.
//! * **Key encoding** (`encode_key`): *memcomparable*. Comparing two encoded
//!   keys with `memcmp` gives the same order as comparing the SQL values
//!   column by column. The B+tree only knows byte order, so this is what lets
//!   it serve `ORDER BY`, range predicates and composite primary keys.
//!
//! See docs/loopdb/07-sql-layer.md §3.

use std::cmp::Ordering;
use std::fmt;

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    /// 64-bit signed integer (`BIGINT`; `INT`, `INTEGER`, `SMALLINT` map here).
    Int,
    /// UTF-8 text (`TEXT`, `VARCHAR(n)`; the length is not enforced).
    Text,
    Bool,
}

impl DataType {
    pub fn name(self) -> &'static str {
        match self {
            DataType::Int => "bigint",
            DataType::Text => "text",
            DataType::Bool => "boolean",
        }
    }

    /// PostgreSQL type OID reported to clients in RowDescription.
    pub fn pg_oid(self) -> u32 {
        match self {
            DataType::Int => 20,  // int8
            DataType::Text => 25, // text
            DataType::Bool => 16, // bool
        }
    }

    /// Fixed size reported in RowDescription (-1 = variable).
    pub fn pg_len(self) -> i16 {
        match self {
            DataType::Int => 8,
            DataType::Text => -1,
            DataType::Bool => 1,
        }
    }

    pub(crate) fn tag(self) -> u8 {
        match self {
            DataType::Int => 1,
            DataType::Text => 2,
            DataType::Bool => 3,
        }
    }

    pub(crate) fn from_tag(t: u8) -> Result<DataType> {
        Ok(match t {
            1 => DataType::Int,
            2 => DataType::Text,
            3 => DataType::Bool,
            _ => return Err(Error::Corrupt(format!("unknown type tag {t}"))),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    Null,
    Int(i64),
    Text(String),
    Bool(bool),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Int(_) => Some(DataType::Int),
            Value::Text(_) => Some(DataType::Text),
            Value::Bool(_) => Some(DataType::Bool),
        }
    }

    /// Convert to `ty`, the way PostgreSQL treats an untyped literal: `'42'`
    /// becomes an integer when compared with or stored into an integer column.
    pub fn coerce(self, ty: DataType) -> Result<Value> {
        match (self, ty) {
            (Value::Null, _) => Ok(Value::Null),
            (v @ Value::Int(_), DataType::Int)
            | (v @ Value::Text(_), DataType::Text)
            | (v @ Value::Bool(_), DataType::Bool) => Ok(v),
            (Value::Text(s), DataType::Int) => {
                s.trim().parse::<i64>().map(Value::Int).map_err(|_| {
                    Error::sql(
                        "22P02",
                        format!("invalid input syntax for type bigint: \"{s}\""),
                    )
                })
            }
            (Value::Text(s), DataType::Bool) => parse_bool(&s).map(Value::Bool),
            (Value::Int(i), DataType::Text) => Ok(Value::Text(i.to_string())),
            (Value::Bool(b), DataType::Text) => {
                Ok(Value::Text(if b { "true" } else { "false" }.into()))
            }
            (Value::Int(i), DataType::Bool) => Ok(Value::Bool(i != 0)),
            (Value::Bool(b), DataType::Int) => Ok(Value::Int(b as i64)),
        }
    }

    /// Text form sent to clients (PostgreSQL text format).
    pub fn to_pg_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Int(i) => Some(i.to_string()),
            Value::Text(s) => Some(s.clone()),
            Value::Bool(b) => Some(if *b { "t" } else { "f" }.into()),
        }
    }

    /// Total order used by ORDER BY and GROUP BY: NULL sorts after every
    /// value (PostgreSQL's default `NULLS LAST` for ascending order).
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            // Mixed types: order by type tag so sorting stays total.
            (a, b) => a
                .data_type()
                .map(|t| t.tag())
                .cmp(&b.data_type().map(|t| t.tag())),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Text(s) => write!(f, "'{}'", s.replace('\'', "''")),
            Value::Bool(b) => write!(f, "{}", if *b { "TRUE" } else { "FALSE" }),
        }
    }
}

pub fn parse_bool(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Ok(true),
        "f" | "false" | "n" | "no" | "off" | "0" => Ok(false),
        _ => Err(Error::sql(
            "22P02",
            format!("invalid input syntax for type boolean: \"{s}\""),
        )),
    }
}

// ---------------------------------------------------------------------------
// Memcomparable key encoding
// ---------------------------------------------------------------------------
//
// Per column:
//   NULL      -> 0x00
//   non-NULL  -> 0x01, then
//     Int     -> 8 bytes big-endian of (v XOR 1<<63)  (flipping the sign bit
//                makes negative numbers sort before positive ones)
//     Bool    -> 0x00 / 0x01
//     Text    -> bytes with 0x00 escaped as 0x00 0xFF, terminated by 0x00 0x01
//
// The terminator 0x00 0x01 is smaller than an escaped NUL (0x00 0xFF) and
// than any non-zero byte, so "ab" < "ab\0" < "abc". Every column encoding is
// self-delimiting, so a composite key is the plain concatenation, and a
// prefix of columns is a byte prefix of the key.

pub fn encode_key_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0x00),
        Value::Int(i) => {
            out.push(0x01);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Bool(b) => {
            out.push(0x01);
            out.push(*b as u8);
        }
        Value::Text(s) => {
            out.push(0x01);
            for &b in s.as_bytes() {
                if b == 0 {
                    out.extend_from_slice(&[0x00, 0xFF]);
                } else {
                    out.push(b);
                }
            }
            out.extend_from_slice(&[0x00, 0x01]);
        }
    }
}

pub fn encode_key<'a>(values: impl IntoIterator<Item = &'a Value>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        encode_key_value(v, &mut out);
    }
    out
}

/// The smallest byte string greater than every string that starts with
/// `prefix`, or `None` if there is none (the prefix is empty or all 0xFF).
pub fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut s = prefix.to_vec();
    while let Some(last) = s.pop() {
        if last != 0xFF {
            s.push(last + 1);
            return Some(s);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Row encoding
// ---------------------------------------------------------------------------
//
//   u16 column count | null bitmap (ceil(n/8) bytes) | non-null values
//     Int  -> 8 bytes little-endian
//     Bool -> 1 byte
//     Text -> u32 length + UTF-8 bytes
//
// Types are not stored per row: the table schema says how to read each
// column.

pub fn encode_row(row: &[Value]) -> Vec<u8> {
    let n = row.len();
    let mut out = Vec::with_capacity(2 + n.div_ceil(8) + n * 9);
    out.extend_from_slice(&(n as u16).to_le_bytes());
    let bitmap_at = out.len();
    out.resize(bitmap_at + n.div_ceil(8), 0);
    for (i, v) in row.iter().enumerate() {
        match v {
            Value::Null => out[bitmap_at + i / 8] |= 1 << (i % 8),
            Value::Int(x) => out.extend_from_slice(&x.to_le_bytes()),
            Value::Bool(b) => out.push(*b as u8),
            Value::Text(s) => {
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    out
}

pub fn decode_row(bytes: &[u8], types: &[DataType]) -> Result<Vec<Value>> {
    decode_columns(bytes, types, None)
}

/// `decode_row`, with NULL for the columns `needed` leaves out (their
/// bytes are checked, not copied).
pub fn decode_columns(
    bytes: &[u8],
    types: &[DataType],
    needed: Option<&[bool]>,
) -> Result<Vec<Value>> {
    let mut r = Reader::new(bytes);
    let n = r.u16()? as usize;
    if n != types.len() {
        return Err(Error::Corrupt(format!(
            "row has {n} columns, schema has {}",
            types.len()
        )));
    }
    let bitmap = r.take(n.div_ceil(8))?;
    let mut row = Vec::with_capacity(n);
    for (i, ty) in types.iter().enumerate() {
        if bitmap[i / 8] & (1 << (i % 8)) != 0 {
            row.push(Value::Null);
            continue;
        }
        let v = match ty {
            DataType::Int => Value::Int(r.u64()? as i64),
            DataType::Bool => Value::Bool(r.u8()? != 0),
            DataType::Text => {
                let len = r.u32()? as usize;
                let s = std::str::from_utf8(r.take(len)?)
                    .map_err(|_| Error::Corrupt("invalid UTF-8 in row".into()))?;
                if needed.is_some_and(|n| !n[i]) {
                    Value::Null
                } else {
                    Value::Text(s.to_owned())
                }
            }
        };
        row.push(if needed.is_some_and(|n| !n[i]) {
            Value::Null
        } else {
            v
        });
    }
    Ok(row)
}

/// Little-endian reader shared by the row decoder and the catalog.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, pos: 0 }
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .bytes
            .get(self.pos..self.pos + n)
            .ok_or_else(|| Error::Corrupt("truncated record".into()))?;
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn str(&mut self) -> Result<String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec())
            .map_err(|_| Error::Corrupt("invalid UTF-8 in catalog".into()))
    }
    /// Every byte was read.
    pub fn at_end(&self) -> bool {
        self.pos == self.bytes.len()
    }
}

pub(crate) fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(v: Value) -> Vec<u8> {
        encode_key([&v])
    }

    #[test]
    fn int_keys_sort_like_integers() {
        let xs = [i64::MIN, -1_000_000, -1, 0, 1, 42, i64::MAX];
        for w in xs.windows(2) {
            assert!(key(Value::Int(w[0])) < key(Value::Int(w[1])));
        }
    }

    #[test]
    fn text_keys_sort_like_strings_even_with_nul_bytes() {
        let xs = ["", "a", "a\0", "a\0\0", "a\0b", "ab", "b"];
        for w in xs.windows(2) {
            assert!(w[0] < w[1]);
            assert!(
                key(Value::Text(w[0].into())) < key(Value::Text(w[1].into())),
                "{:?} < {:?}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn null_sorts_first_in_keys() {
        assert!(key(Value::Null) < key(Value::Int(i64::MIN)));
        assert!(key(Value::Null) < key(Value::Text(String::new())));
    }

    #[test]
    fn composite_keys_compare_column_by_column() {
        let a = encode_key([&Value::Text("a".into()), &Value::Int(9)]);
        let b = encode_key([&Value::Text("ab".into()), &Value::Int(1)]);
        assert!(a < b);
        let p = encode_key([&Value::Text("a".into())]);
        assert!(a.starts_with(&p) && !b.starts_with(&p));
        assert!(prefix_successor(&p).unwrap() > a);
    }

    #[test]
    fn rows_roundtrip() {
        let types = [DataType::Int, DataType::Text, DataType::Bool, DataType::Int];
        let row = vec![
            Value::Int(-5),
            Value::Text("xin chào".into()),
            Value::Null,
            Value::Int(i64::MAX),
        ];
        assert_eq!(decode_row(&encode_row(&row), &types).unwrap(), row);
    }
}
