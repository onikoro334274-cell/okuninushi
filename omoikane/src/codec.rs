//! Hand-written little-endian binary encoding for record payloads.
//!
//! Strings are `u32 length + UTF-8 bytes`. Every value is prefixed with
//! a one-byte type tag so records are self-describing during replay.

use crate::error::{Error, Result};
use crate::value::{ColType, Column, Value};

pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Writer { buf: Vec::new() }
    }
    /// Wrap an existing buffer so encoding can continue appending
    /// into it (used to encode records directly into a batch's
    /// single staged buffer instead of a throwaway Vec).
    pub fn wrap(buf: Vec<u8>) -> Self {
        Writer { buf }
    }
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.u64(v.to_bits());
    }
    pub fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }
    pub fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(Error::Corrupt("record payload truncated".into()));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// Bytes not yet consumed. Used to read optional trailing fields
    /// of records written by newer format revisions (older payloads
    /// simply end earlier).
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> Result<i64> {
        Ok(self.u64()? as i64)
    }
    pub fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_bits(self.u64()?))
    }
    pub fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.u32()?))
    }
    pub fn string(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| Error::Corrupt("invalid UTF-8 in record".into()))
    }
}

// ---- values ----

const TAG_NULL: u8 = 0;
const TAG_INT: u8 = 1;
const TAG_FLOAT: u8 = 2;
const TAG_TEXT: u8 = 3;
const TAG_BOOL: u8 = 4;
const TAG_TIMESTAMP: u8 = 5;
const TAG_JSON: u8 = 6;
const TAG_VECTOR: u8 = 7;

pub fn write_value(w: &mut Writer, v: &Value) {
    match v {
        Value::Null => w.u8(TAG_NULL),
        Value::Int(i) => {
            w.u8(TAG_INT);
            w.i64(*i);
        }
        Value::Float(x) => {
            w.u8(TAG_FLOAT);
            w.f64(*x);
        }
        Value::Text(s) => {
            w.u8(TAG_TEXT);
            w.string(s);
        }
        Value::Bool(b) => {
            w.u8(TAG_BOOL);
            w.u8(if *b { 1 } else { 0 });
        }
        Value::Timestamp(t) => {
            w.u8(TAG_TIMESTAMP);
            w.i64(*t);
        }
        Value::Json(s) => {
            w.u8(TAG_JSON);
            w.string(s);
        }
        Value::Vector(v) => {
            w.u8(TAG_VECTOR);
            w.u32(v.len() as u32);
            for x in v {
                w.f32(*x);
            }
        }
    }
}

pub fn read_value(r: &mut Reader) -> Result<Value> {
    match r.u8()? {
        TAG_NULL => Ok(Value::Null),
        TAG_INT => Ok(Value::Int(r.i64()?)),
        TAG_FLOAT => Ok(Value::Float(r.f64()?)),
        TAG_TEXT => Ok(Value::Text(r.string()?)),
        TAG_BOOL => Ok(Value::Bool(r.u8()? != 0)),
        TAG_TIMESTAMP => Ok(Value::Timestamp(r.i64()?)),
        TAG_JSON => Ok(Value::Json(r.string()?)),
        TAG_VECTOR => {
            let n = r.u32()? as usize;
            // Each element is 4 bytes; refuse absurd counts up front so a
            // corrupt length cannot force a huge allocation.
            let mut v = Vec::with_capacity(n.min(1 << 20));
            for _ in 0..n {
                v.push(r.f32()?);
            }
            Ok(Value::Vector(v))
        }
        other => Err(Error::Corrupt(format!("unknown value tag {other}"))),
    }
}

// ---- columns ----

pub fn write_column(w: &mut Writer, c: &Column) {
    w.string(&c.name);
    match c.ty {
        ColType::Int => w.u8(TAG_INT),
        ColType::Float => w.u8(TAG_FLOAT),
        ColType::Text => w.u8(TAG_TEXT),
        ColType::Bool => w.u8(TAG_BOOL),
        ColType::Timestamp => w.u8(TAG_TIMESTAMP),
        ColType::Json => w.u8(TAG_JSON),
        ColType::Vector(dim) => {
            w.u8(TAG_VECTOR);
            w.u32(dim);
        }
    }
}

pub fn read_column(r: &mut Reader) -> Result<Column> {
    let name = r.string()?;
    let ty = match r.u8()? {
        TAG_INT => ColType::Int,
        TAG_FLOAT => ColType::Float,
        TAG_TEXT => ColType::Text,
        TAG_BOOL => ColType::Bool,
        TAG_TIMESTAMP => ColType::Timestamp,
        TAG_JSON => ColType::Json,
        TAG_VECTOR => ColType::Vector(r.u32()?),
        other => return Err(Error::Corrupt(format!("unknown column type tag {other}"))),
    };
    Ok(Column { name, ty })
}
