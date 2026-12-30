//! Minimal protobuf codec for the SCIP `Index` subset this crate reads.
//!
//! SCIP indexes are proto3. Pulling `prost` + generated bindings would add a
//! build-time compiler and a runtime crate for a handful of fields, so this
//! module walks the wire format directly: length-delimited messages, varints,
//! packed `repeated int32` ranges. Unknown fields are skipped.
//!
//! Field numbers match `scip.proto` (Sourcegraph SCIP, proto3).

use crate::error::{IndexError, Result};

/// SCIP `SymbolRole.Definition`.
pub const ROLE_DEFINITION: i32 = 0x1;
/// SCIP `SymbolRole.Import`.
pub const ROLE_IMPORT: i32 = 0x2;
/// SCIP `SymbolRole.WriteAccess`.
#[allow(dead_code)]
pub const ROLE_WRITE: i32 = 0x4;
/// SCIP `SymbolRole.ReadAccess`.
#[allow(dead_code)]
pub const ROLE_READ: i32 = 0x8;

/// A decoded SCIP index: documents and the symbols marked external.
#[derive(Debug, Default, Clone)]
pub struct ScipIndex {
    /// Indexer name, when the metadata carries one.
    pub tool: String,
    /// Documents (one per source file).
    pub documents: Vec<ScipDocument>,
    /// Symbols defined outside this index.
    pub external_symbols: Vec<String>,
}

/// One source file of a SCIP index.
#[derive(Debug, Default, Clone)]
pub struct ScipDocument {
    /// Path relative to the project root, `/` separators.
    pub relative_path: String,
    /// Occurrences (definitions and references).
    pub occurrences: Vec<ScipOccurrence>,
}

/// One occurrence of a symbol in a document.
#[derive(Debug, Default, Clone)]
pub struct ScipOccurrence {
    /// 0-based start line.
    pub start_line: i32,
    /// SCIP symbol string; empty when the occurrence has none.
    pub symbol: String,
    /// `SymbolRole` bitset.
    pub symbol_roles: i32,
}

impl ScipOccurrence {
    /// Whether this occurrence is a definition.
    pub fn is_definition(&self) -> bool {
        self.symbol_roles & ROLE_DEFINITION != 0
    }
}

/// Decode a SCIP `Index` from protobuf bytes.
pub fn decode_index(bytes: &[u8]) -> Result<ScipIndex> {
    let mut idx = ScipIndex::default();
    let mut cur = Cursor::new(bytes);
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 2) => idx.tool = decode_metadata_tool(cur.bytes()?)?,
            (2, 2) => idx.documents.push(decode_document(cur.bytes()?)?),
            (3, 2) => {
                if let Some(sym) = decode_symbol_information_id(cur.bytes()?)? {
                    idx.external_symbols.push(sym);
                }
            }
            _ => cur.skip(wire)?,
        }
    }
    Ok(idx)
}

/// Encode a SCIP `Index`. Used by tests to write fixture indexes without
/// `protoc` or an external indexer.
pub fn encode_index(idx: &ScipIndex) -> Vec<u8> {
    let mut out = Vec::new();
    if !idx.tool.is_empty() {
        let mut meta = Vec::new();
        let mut tool = Vec::new();
        put_str(&mut tool, 1, &idx.tool);
        put_bytes(&mut meta, 2, &tool);
        put_bytes(&mut out, 1, &meta);
    }
    for doc in &idx.documents {
        put_bytes(&mut out, 2, &encode_document(doc));
    }
    for sym in &idx.external_symbols {
        let mut info = Vec::new();
        put_str(&mut info, 1, sym);
        put_bytes(&mut out, 3, &info);
    }
    out
}

fn decode_metadata_tool(bytes: &[u8]) -> Result<String> {
    let mut cur = Cursor::new(bytes);
    let mut name = String::new();
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (2, 2) => name = decode_tool_name(cur.bytes()?)?,
            _ => cur.skip(wire)?,
        }
    }
    Ok(name)
}

fn decode_tool_name(bytes: &[u8]) -> Result<String> {
    let mut cur = Cursor::new(bytes);
    let mut name = String::new();
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 2) => name = cur.string()?,
            _ => cur.skip(wire)?,
        }
    }
    Ok(name)
}

fn decode_document(bytes: &[u8]) -> Result<ScipDocument> {
    let mut doc = ScipDocument::default();
    let mut cur = Cursor::new(bytes);
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 2) => doc.relative_path = cur.string()?,
            (2, 2) => doc.occurrences.push(decode_occurrence(cur.bytes()?)?),
            _ => cur.skip(wire)?,
        }
    }
    Ok(doc)
}

fn encode_document(doc: &ScipDocument) -> Vec<u8> {
    let mut out = Vec::new();
    put_str(&mut out, 1, &doc.relative_path);
    for occ in &doc.occurrences {
        put_bytes(&mut out, 2, &encode_occurrence(occ));
    }
    out
}

fn decode_occurrence(bytes: &[u8]) -> Result<ScipOccurrence> {
    let mut occ = ScipOccurrence::default();
    let mut packed_range: Vec<i32> = Vec::new();
    let mut typed_line: Option<i32> = None;
    let mut cur = Cursor::new(bytes);
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 2) => packed_range = decode_packed_i32(cur.bytes()?)?,
            (1, 0) => packed_range.push(cur.varint()? as i32),
            (2, 2) => occ.symbol = cur.string()?,
            (3, 0) => occ.symbol_roles = cur.varint()? as i32,
            (8, 2) => typed_line = Some(decode_single_line(cur.bytes()?)?),
            (9, 2) => typed_line = Some(decode_multi_line_start(cur.bytes()?)?),
            _ => cur.skip(wire)?,
        }
    }
    occ.start_line = typed_line
        .or_else(|| packed_range.first().copied())
        .unwrap_or(0);
    Ok(occ)
}

fn encode_occurrence(occ: &ScipOccurrence) -> Vec<u8> {
    let mut out = Vec::new();
    // Deprecated packed range: [startLine, startChar, endChar] — still the
    // form most indexers emit, and the one the decoder accepts first.
    let mut range = Vec::new();
    put_varint(&mut range, occ.start_line as u64);
    put_varint(&mut range, 0);
    put_varint(&mut range, 1);
    put_bytes(&mut out, 1, &range);
    if !occ.symbol.is_empty() {
        put_str(&mut out, 2, &occ.symbol);
    }
    if occ.symbol_roles != 0 {
        put_key(&mut out, 3, 0);
        put_varint(&mut out, occ.symbol_roles as u64);
    }
    out
}

fn decode_single_line(bytes: &[u8]) -> Result<i32> {
    let mut cur = Cursor::new(bytes);
    let mut line = 0;
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 0) => line = cur.varint()? as i32,
            _ => cur.skip(wire)?,
        }
    }
    Ok(line)
}

fn decode_multi_line_start(bytes: &[u8]) -> Result<i32> {
    decode_single_line(bytes)
}

fn decode_symbol_information_id(bytes: &[u8]) -> Result<Option<String>> {
    let mut cur = Cursor::new(bytes);
    let mut symbol = None;
    while !cur.done() {
        let (field, wire) = cur.key()?;
        match (field, wire) {
            (1, 2) => symbol = Some(cur.string()?),
            _ => cur.skip(wire)?,
        }
    }
    Ok(symbol)
}

fn decode_packed_i32(bytes: &[u8]) -> Result<Vec<i32>> {
    let mut cur = Cursor::new(bytes);
    let mut out = Vec::new();
    while !cur.done() {
        out.push(cur.varint()? as i32);
    }
    Ok(out)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }
    fn key(&mut self) -> Result<(u32, u8)> {
        let v = self.varint()?;
        Ok(((v >> 3) as u32, (v & 7) as u8))
    }
    fn varint(&mut self) -> Result<u64> {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            if self.pos >= self.buf.len() {
                return Err(IndexError::Scip("truncated varint".into()));
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            n |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(n);
            }
            shift += 7;
            if shift > 63 {
                return Err(IndexError::Scip("varint too long".into()));
            }
        }
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.varint()? as usize;
        if self.pos + len > self.buf.len() {
            return Err(IndexError::Scip("truncated length-delimited field".into()));
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }
    fn string(&mut self) -> Result<String> {
        let b = self.bytes()?;
        String::from_utf8(b.to_vec()).map_err(|e| IndexError::Scip(format!("utf-8: {e}")))
    }
    fn skip(&mut self, wire: u8) -> Result<()> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => {
                if self.pos + 8 > self.buf.len() {
                    return Err(IndexError::Scip("truncated 64-bit field".into()));
                }
                self.pos += 8;
            }
            2 => {
                self.bytes()?;
            }
            5 => {
                if self.pos + 4 > self.buf.len() {
                    return Err(IndexError::Scip("truncated 32-bit field".into()));
                }
                self.pos += 4;
            }
            _ => {
                return Err(IndexError::Scip(format!("unknown wire type {wire}")));
            }
        }
        Ok(())
    }
}

fn put_key(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, u64::from((field << 3) | u32::from(wire)));
}

fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn put_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_key(out, field, 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_str(out: &mut Vec<u8>, field: u32, s: &str) {
    put_bytes(out, field, s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_index_with_definition_and_reference() {
        let idx = ScipIndex {
            tool: "test-indexer".into(),
            documents: vec![ScipDocument {
                relative_path: "src/lib.rs".into(),
                occurrences: vec![
                    ScipOccurrence {
                        start_line: 0,
                        symbol: "scip-test . . . helper().".into(),
                        symbol_roles: ROLE_DEFINITION,
                    },
                    ScipOccurrence {
                        start_line: 3,
                        symbol: "scip-test . . . helper().".into(),
                        symbol_roles: ROLE_READ,
                    },
                ],
            }],
            external_symbols: vec!["scip-test cargo dep 1.0 std/vec/Vec#".into()],
        };
        let bytes = encode_index(&idx);
        let back = decode_index(&bytes).unwrap();
        assert_eq!(back.tool, "test-indexer");
        assert_eq!(back.documents.len(), 1);
        assert_eq!(back.documents[0].relative_path, "src/lib.rs");
        assert_eq!(back.documents[0].occurrences.len(), 2);
        assert!(back.documents[0].occurrences[0].is_definition());
        assert_eq!(back.documents[0].occurrences[1].start_line, 3);
        assert_eq!(back.external_symbols.len(), 1);
    }

    #[test]
    fn typed_single_line_range_is_preferred() {
        // Occurrence with typed_range (field 8) and no deprecated range.
        let mut occ = Vec::new();
        let mut range = Vec::new();
        put_key(&mut range, 1, 0);
        put_varint(&mut range, 7);
        put_bytes(&mut occ, 8, &range);
        put_str(&mut occ, 2, "scip-test . . . foo().");
        let mut doc = Vec::new();
        put_str(&mut doc, 1, "a.rs");
        put_bytes(&mut doc, 2, &occ);
        let mut idx = Vec::new();
        put_bytes(&mut idx, 2, &doc);
        let back = decode_index(&idx).unwrap();
        assert_eq!(back.documents[0].occurrences[0].start_line, 7);
    }
}
