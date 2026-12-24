//! Pure-Rust LLVM 3.7 bitstream reader and writer.
//!
//! Handles `BC\xC0\xDE` magic (plus optional 20-byte LLVM bitcode wrapper),
//! `BLOCKINFO` abbreviation inheritance, `Fixed`, `VBR`, `Char6`, `Array`, and
//! `Blob` operands, and preserves abbreviation IDs for exact byte-for-byte
//! round-tripping of real DXIL bitcode.

use std::collections::HashMap;

use crate::DxilError;

pub const BITCODE_MAGIC: [u8; 4] = [0x42, 0x43, 0xC0, 0xDE];
pub const BITCODE_WRAPPER_MAGIC: u32 = 0x0B17_C0DE;

pub const END_BLOCK: u32 = 0;
pub const ENTER_SUBBLOCK: u32 = 1;
pub const DEFINE_ABBREV: u32 = 2;
pub const UNABBREV_RECORD: u32 = 3;

pub const BLOCKINFO_BLOCK_ID: u32 = 0;
pub const BLOCKINFO_SETBID: u32 = 1;

const MAX_NESTING_DEPTH: usize = 64;
const CHAR6_ALPHABET: &[u8; 64] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._";

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbbrevOp {
    Literal(u64),
    Fixed(u8),
    Vbr(u8),
    Array(Box<AbbrevOp>),
    Char6,
    Blob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Abbrev {
    pub ops: Vec<AbbrevOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub code: u32,
    /// Original abbreviation ID (`>= 4`) when parsed from an abbreviated record.
    pub abbrev_id: Option<u32>,
    pub ops: Vec<u64>,
    pub blob: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockItem {
    SubBlock(Block),
    DefineAbbrev(Abbrev),
    Record(Record),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: u32,
    pub abbrev_width: u8,
    pub items: Vec<BlockItem>,
}

impl Block {
    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.items.iter().filter_map(|item| match item {
            BlockItem::Record(r) => Some(r),
            _ => None,
        })
    }

    pub fn subblocks(&self) -> impl Iterator<Item = &Block> {
        self.items.iter().filter_map(|item| match item {
            BlockItem::SubBlock(b) => Some(b),
            _ => None,
        })
    }

    pub fn find_subblock(&self, id: u32) -> Option<&Block> {
        self.subblocks().find(|b| b.id == id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitstream {
    /// Top-level items inside the virtual root block (abbrev width 2).
    pub items: Vec<BlockItem>,
}

// ---------------------------------------------------------------------------
// BitReader
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    total_bits: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self, DxilError> {
        let total_bits = data
            .len()
            .checked_mul(8)
            .ok_or_else(|| DxilError::InvalidBitcode("bitstream size overflow".into()))?;
        Ok(Self {
            data,
            bit_pos: 0,
            total_bits,
        })
    }

    #[inline]
    fn remaining_bits(&self) -> usize {
        self.total_bits.saturating_sub(self.bit_pos)
    }

    fn read_bits(&mut self, n: u8) -> Result<u64, DxilError> {
        if n > 64 {
            return Err(DxilError::InvalidBitcode(format!(
                "read_bits width {n} > 64"
            )));
        }
        let nu = n as usize;
        if nu > self.remaining_bits() {
            return Err(DxilError::InvalidBitcode(format!(
                "unexpected EOF reading {n} bits at bit {}",
                self.bit_pos
            )));
        }
        if nu == 0 {
            return Ok(0);
        }
        let mut val = 0u64;
        let mut bits_left = nu;
        let mut out_shift = 0usize;
        while bits_left > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_off = self.bit_pos & 7;
            let take = (8 - bit_off).min(bits_left);
            let mask = ((1u16 << take) - 1) as u8;
            let piece = (self.data[byte_idx] >> bit_off) & mask;
            val |= (piece as u64) << out_shift;
            self.bit_pos += take;
            out_shift += take;
            bits_left -= take;
        }
        Ok(val)
    }

    fn read_vbr64(&mut self, width: u8) -> Result<u64, DxilError> {
        if !(2..=32).contains(&width) {
            return Err(DxilError::InvalidBitcode(format!(
                "invalid VBR width {width}"
            )));
        }
        let payload_bits = (width - 1) as u32;
        let payload_mask = (1u64 << payload_bits) - 1;
        let high_bit = 1u64 << payload_bits;
        let mut val = 0u64;
        let mut shift = 0u32;
        loop {
            let piece = self.read_bits(width)?;
            let low = piece & payload_mask;
            if shift >= 64 {
                return Err(DxilError::InvalidBitcode("VBR64 overflow".into()));
            }
            if shift + payload_bits > 64 {
                let avail = 64 - shift;
                if (low >> avail) != 0 {
                    return Err(DxilError::InvalidBitcode("VBR64 exceeds 64 bits".into()));
                }
            }
            val |= low << shift;
            if (piece & high_bit) == 0 {
                return Ok(val);
            }
            shift += payload_bits;
        }
    }

    fn align32(&mut self) -> Result<(), DxilError> {
        let rem = self.bit_pos & 31;
        if rem != 0 {
            let skip = 32 - rem;
            if skip > self.remaining_bits() {
                return Err(DxilError::InvalidBitcode(
                    "unexpected EOF during align32".into(),
                ));
            }
            self.bit_pos += skip;
        }
        Ok(())
    }

    fn read_bytes_aligned(&mut self, count: usize) -> Result<Vec<u8>, DxilError> {
        self.align32()?;
        let need_bits = count
            .checked_mul(8)
            .ok_or_else(|| DxilError::InvalidBitcode("blob bit length overflow".into()))?;
        if need_bits > self.remaining_bits() {
            return Err(DxilError::InvalidBitcode(format!(
                "blob length {count} exceeds remaining stream"
            )));
        }
        let start = self.bit_pos >> 3;
        let end = start + count;
        let out = self.data[start..end].to_vec();
        self.bit_pos += need_bits;
        self.align32()?;
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// BitWriter
// ---------------------------------------------------------------------------

struct BitWriter {
    data: Vec<u8>,
    cur: u64,
    bits_in_cur: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    #[inline]
    fn bit_pos(&self) -> usize {
        self.data.len() * 8 + self.bits_in_cur as usize
    }

    fn write_bits(&mut self, val: u64, n: u8) -> Result<(), DxilError> {
        if n > 64 {
            return Err(DxilError::InvalidBitcode(format!(
                "write_bits width {n} > 64"
            )));
        }
        if n == 0 {
            return Ok(());
        }
        let masked = if n == 64 {
            val
        } else {
            val & ((1u64 << n) - 1)
        };
        let mut rem_val = masked;
        let mut rem_bits = n as u32;
        while rem_bits > 0 {
            let space = 64 - self.bits_in_cur;
            let take = space.min(rem_bits);
            let piece = if take == 64 {
                rem_val
            } else {
                rem_val & ((1u64 << take) - 1)
            };
            self.cur |= piece << self.bits_in_cur;
            self.bits_in_cur += take;
            if self.bits_in_cur == 64 {
                self.data.extend_from_slice(&self.cur.to_le_bytes());
                self.cur = 0;
                self.bits_in_cur = 0;
            }
            if take == 64 {
                rem_val = 0;
            } else {
                rem_val >>= take;
            }
            rem_bits -= take;
        }
        Ok(())
    }

    fn write_vbr64(&mut self, mut val: u64, width: u8) -> Result<(), DxilError> {
        if !(2..=32).contains(&width) {
            return Err(DxilError::InvalidBitcode(format!(
                "invalid VBR width {width}"
            )));
        }
        let payload_bits = (width - 1) as u32;
        let payload_mask = (1u64 << payload_bits) - 1;
        let high_bit = 1u64 << payload_bits;
        loop {
            let low = val & payload_mask;
            val >>= payload_bits;
            if val == 0 {
                self.write_bits(low, width)?;
                return Ok(());
            } else {
                self.write_bits(low | high_bit, width)?;
            }
        }
    }

    fn align32(&mut self) -> Result<(), DxilError> {
        let rem = self.bit_pos() & 31;
        if rem != 0 {
            self.write_bits(0, (32 - rem) as u8)?;
        }
        Ok(())
    }

    fn flush_aligned_bytes(&mut self) -> Result<(), DxilError> {
        self.align32()?;
        while self.bits_in_cur >= 8 {
            self.data.push((self.cur & 0xFF) as u8);
            self.cur >>= 8;
            self.bits_in_cur -= 8;
        }
        Ok(())
    }

    fn write_bytes_aligned(&mut self, bytes: &[u8]) -> Result<(), DxilError> {
        self.flush_aligned_bytes()?;
        self.data.extend_from_slice(bytes);
        self.align32()?;
        Ok(())
    }

    fn patch_u32_at_byte(&mut self, byte_offset: usize, val: u32) -> Result<(), DxilError> {
        let end = byte_offset
            .checked_add(4)
            .ok_or_else(|| DxilError::InvalidBitcode("patch offset overflow".into()))?;
        let slice = self
            .data
            .get_mut(byte_offset..end)
            .ok_or_else(|| DxilError::InvalidBitcode("patch offset out of bounds".into()))?;
        slice.copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, DxilError> {
        self.flush_aligned_bytes()?;
        Ok(self.data)
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

pub fn decode_char6(v: u64) -> Result<u8, DxilError> {
    let idx = usize::try_from(v)
        .map_err(|_| DxilError::InvalidBitcode(format!("invalid char6 value {v}")))?;
    CHAR6_ALPHABET
        .get(idx)
        .copied()
        .ok_or_else(|| DxilError::InvalidBitcode(format!("invalid char6 value {v}")))
}

pub fn encode_char6(b: u8) -> Result<u64, DxilError> {
    CHAR6_ALPHABET
        .iter()
        .position(|&c| c == b)
        .map(|i| i as u64)
        .ok_or_else(|| DxilError::InvalidBitcode(format!("byte {b} not in char6 alphabet")))
}

fn parse_abbrev_op(r: &mut BitReader<'_>) -> Result<AbbrevOp, DxilError> {
    let is_lit = r.read_bits(1)?;
    if is_lit == 1 {
        return Ok(AbbrevOp::Literal(r.read_vbr64(8)?));
    }
    let enc = r.read_bits(3)?;
    match enc {
        1 => {
            let w = r.read_vbr64(5)?;
            if w > 64 {
                return Err(DxilError::InvalidBitcode(format!(
                    "Fixed abbrev width {w} > 64"
                )));
            }
            Ok(AbbrevOp::Fixed(w as u8))
        }
        2 => {
            let w = r.read_vbr64(5)?;
            if !(2..=32).contains(&w) {
                return Err(DxilError::InvalidBitcode(format!(
                    "VBR abbrev width {w} outside [2, 32]"
                )));
            }
            Ok(AbbrevOp::Vbr(w as u8))
        }
        3 => Ok(AbbrevOp::Array(Box::new(AbbrevOp::Literal(0)))), // element filled by caller
        4 => Ok(AbbrevOp::Char6),
        5 => Ok(AbbrevOp::Blob),
        _ => Err(DxilError::InvalidBitcode(format!(
            "invalid abbrev encoding {enc}"
        ))),
    }
}

fn parse_abbrev(r: &mut BitReader<'_>) -> Result<Abbrev, DxilError> {
    let num_ops = r.read_vbr64(5)?;
    if num_ops == 0 || num_ops > 1024 {
        return Err(DxilError::InvalidBitcode(format!(
            "invalid abbrev operand count {num_ops}"
        )));
    }
    let mut ops = Vec::with_capacity(num_ops as usize);
    let mut i = 0u64;
    while i < num_ops {
        let op = parse_abbrev_op(r)?;
        match op {
            AbbrevOp::Array(_) => {
                if i + 2 != num_ops {
                    return Err(DxilError::InvalidBitcode(
                        "Array abbrev op must be followed by exactly one element op".into(),
                    ));
                }
                let elt = parse_abbrev_op(r)?;
                if matches!(elt, AbbrevOp::Array(_) | AbbrevOp::Blob) {
                    return Err(DxilError::InvalidBitcode(
                        "Array element op cannot be Array or Blob".into(),
                    ));
                }
                ops.push(AbbrevOp::Array(Box::new(elt)));
                i += 2;
            }
            AbbrevOp::Blob => {
                if i + 1 != num_ops {
                    return Err(DxilError::InvalidBitcode(
                        "Blob abbrev op must be last".into(),
                    ));
                }
                ops.push(AbbrevOp::Blob);
                i += 1;
            }
            other => {
                ops.push(other);
                i += 1;
            }
        }
    }
    Ok(Abbrev { ops })
}

fn read_scalar_op(r: &mut BitReader<'_>, op: &AbbrevOp) -> Result<u64, DxilError> {
    match op {
        AbbrevOp::Literal(v) => Ok(*v),
        AbbrevOp::Fixed(w) => r.read_bits(*w),
        AbbrevOp::Vbr(w) => r.read_vbr64(*w),
        AbbrevOp::Char6 => r.read_bits(6),
        AbbrevOp::Array(_) | AbbrevOp::Blob => Err(DxilError::InvalidBitcode(
            "nested Array/Blob in scalar abbrev op".into(),
        )),
    }
}

fn read_abbrev_record(
    r: &mut BitReader<'_>,
    abbrev_id: u32,
    ab: &Abbrev,
) -> Result<Record, DxilError> {
    let mut vals = Vec::new();
    let mut blob = None;
    for op in &ab.ops {
        match op {
            AbbrevOp::Array(elt) => {
                let count = r.read_vbr64(6)? as usize;
                let min_bits_per_elt = match elt.as_ref() {
                    AbbrevOp::Literal(_) => 0usize,
                    AbbrevOp::Fixed(w) => *w as usize,
                    AbbrevOp::Vbr(w) => *w as usize,
                    AbbrevOp::Char6 => 6usize,
                    _ => 1usize,
                };
                if let Some(max_possible) = r.remaining_bits().checked_div(min_bits_per_elt) {
                    if count > max_possible {
                        return Err(DxilError::InvalidBitcode(format!(
                            "array count {count} exceeds remaining bits"
                        )));
                    }
                } else if count > 1 << 24 {
                    return Err(DxilError::InvalidBitcode(format!(
                        "literal array count {count} too large"
                    )));
                }
                vals.reserve(count);
                for _ in 0..count {
                    vals.push(read_scalar_op(r, elt)?);
                }
            }
            AbbrevOp::Blob => {
                let count = r.read_vbr64(6)? as usize;
                blob = Some(r.read_bytes_aligned(count)?);
            }
            other => {
                vals.push(read_scalar_op(r, other)?);
            }
        }
    }
    if vals.is_empty() {
        return Err(DxilError::InvalidBitcode(
            "abbreviated record produced no record code".into(),
        ));
    }
    let code = u32::try_from(vals[0])
        .map_err(|_| DxilError::InvalidBitcode("record code exceeds u32".into()))?;
    vals.remove(0);
    Ok(Record {
        code,
        abbrev_id: Some(abbrev_id),
        ops: vals,
        blob,
    })
}

fn parse_block_items(
    r: &mut BitReader<'_>,
    block_id: Option<u32>,
    abbrev_width: u8,
    blockinfo_abbrevs: &mut HashMap<u32, Vec<Abbrev>>,
    depth: usize,
    expected_end_bit: Option<usize>,
) -> Result<Vec<BlockItem>, DxilError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(DxilError::InvalidBitcode("max block nesting depth exceeded".into()));
    }
    if !(1..=32).contains(&abbrev_width) {
        return Err(DxilError::InvalidBitcode(format!(
            "invalid block abbrev width {abbrev_width}"
        )));
    }
    let mut abbrevs: Vec<Abbrev> = block_id
        .and_then(|bid| blockinfo_abbrevs.get(&bid).cloned())
        .unwrap_or_default();
    let mut cur_blockinfo_bid: Option<u32> = None;
    let mut items = Vec::new();

    while r.remaining_bits() > 0 {
        if let Some(end_bit) = expected_end_bit {
            if r.bit_pos >= end_bit {
                return Err(DxilError::InvalidBitcode(
                    "subblock missing END_BLOCK terminator".into(),
                ));
            }
        }
        let aid = r.read_bits(abbrev_width)? as u32;
        match aid {
            END_BLOCK => {
                if block_id.is_none() {
                    return Err(DxilError::InvalidBitcode(
                        "unexpected END_BLOCK at top level".into(),
                    ));
                }
                r.align32()?;
                if let Some(end_bit) = expected_end_bit {
                    if r.bit_pos != end_bit {
                        return Err(DxilError::InvalidBitcode(format!(
                            "subblock length mismatch: ended at bit {}, expected {end_bit}",
                            r.bit_pos
                        )));
                    }
                }
                return Ok(items);
            }
            ENTER_SUBBLOCK => {
                let sub_id = u32::try_from(r.read_vbr64(8)?)
                    .map_err(|_| DxilError::InvalidBitcode("subblock id overflow".into()))?;
                let sub_abw_u64 = r.read_vbr64(4)?;
                if !(2..=32).contains(&sub_abw_u64) {
                    return Err(DxilError::InvalidBitcode(format!(
                        "invalid subblock abbrev width {sub_abw_u64}"
                    )));
                }
                let sub_abw = sub_abw_u64 as u8;
                r.align32()?;
                let sub_words = r.read_bits(32)? as usize;
                let sub_bits = sub_words
                    .checked_mul(32)
                    .ok_or_else(|| DxilError::InvalidBitcode("subblock bit size overflow".into()))?;
                if sub_bits > r.remaining_bits() {
                    return Err(DxilError::InvalidBitcode(format!(
                        "subblock {sub_id} size ({sub_words} words) exceeds remaining stream"
                    )));
                }
                let sub_end = r.bit_pos + sub_bits;
                let sub_items = parse_block_items(
                    r,
                    Some(sub_id),
                    sub_abw,
                    blockinfo_abbrevs,
                    depth + 1,
                    Some(sub_end),
                )?;
                items.push(BlockItem::SubBlock(Block {
                    id: sub_id,
                    abbrev_width: sub_abw,
                    items: sub_items,
                }));
            }
            DEFINE_ABBREV => {
                let ab = parse_abbrev(r)?;
                if block_id == Some(BLOCKINFO_BLOCK_ID) {
                    if let Some(target_bid) = cur_blockinfo_bid {
                        blockinfo_abbrevs
                            .entry(target_bid)
                            .or_default()
                            .push(ab.clone());
                    }
                } else {
                    abbrevs.push(ab.clone());
                }
                items.push(BlockItem::DefineAbbrev(ab));
            }
            UNABBREV_RECORD => {
                let code = u32::try_from(r.read_vbr64(6)?)
                    .map_err(|_| DxilError::InvalidBitcode("unabbrev record code overflow".into()))?;
                let num_ops = r.read_vbr64(6)? as usize;
                let max_possible = r.remaining_bits() / 6;
                if num_ops > max_possible {
                    return Err(DxilError::InvalidBitcode(format!(
                        "unabbrev operand count {num_ops} exceeds remaining bits"
                    )));
                }
                let mut ops = Vec::with_capacity(num_ops);
                for _ in 0..num_ops {
                    ops.push(r.read_vbr64(6)?);
                }
                if block_id == Some(BLOCKINFO_BLOCK_ID) && code == BLOCKINFO_SETBID {
                    let target = ops.first().copied().ok_or_else(|| {
                        DxilError::InvalidBitcode("BLOCKINFO SETBID missing operand".into())
                    })?;
                    cur_blockinfo_bid = Some(u32::try_from(target).map_err(|_| {
                        DxilError::InvalidBitcode("BLOCKINFO SETBID out of u32 range".into())
                    })?);
                }
                items.push(BlockItem::Record(Record {
                    code,
                    abbrev_id: None,
                    ops,
                    blob: None,
                }));
            }
            abbrev_id => {
                let idx = (abbrev_id - 4) as usize;
                let ab = abbrevs.get(idx).ok_or_else(|| {
                    DxilError::InvalidBitcode(format!(
                        "invalid abbrev id {abbrev_id} (have {} abbrevs)",
                        abbrevs.len()
                    ))
                })?;
                let rec = read_abbrev_record(r, abbrev_id, ab)?;
                if block_id == Some(BLOCKINFO_BLOCK_ID) && rec.code == BLOCKINFO_SETBID {
                    let target = rec.ops.first().copied().ok_or_else(|| {
                        DxilError::InvalidBitcode("BLOCKINFO SETBID missing operand".into())
                    })?;
                    cur_blockinfo_bid = Some(u32::try_from(target).map_err(|_| {
                        DxilError::InvalidBitcode("BLOCKINFO SETBID out of u32 range".into())
                    })?);
                }
                items.push(BlockItem::Record(rec));
            }
        }
    }

    if block_id.is_some() {
        return Err(DxilError::InvalidBitcode(
            "unexpected EOF inside block (missing END_BLOCK)".into(),
        ));
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// Writing helpers
// ---------------------------------------------------------------------------

fn write_abbrev_op(w: &mut BitWriter, op: &AbbrevOp) -> Result<(), DxilError> {
    match op {
        AbbrevOp::Literal(v) => {
            w.write_bits(1, 1)?;
            w.write_vbr64(*v, 8)?;
        }
        AbbrevOp::Fixed(bits) => {
            w.write_bits(0, 1)?;
            w.write_bits(1, 3)?;
            w.write_vbr64(*bits as u64, 5)?;
        }
        AbbrevOp::Vbr(bits) => {
            w.write_bits(0, 1)?;
            w.write_bits(2, 3)?;
            w.write_vbr64(*bits as u64, 5)?;
        }
        AbbrevOp::Array(elt) => {
            w.write_bits(0, 1)?;
            w.write_bits(3, 3)?;
            write_abbrev_op(w, elt)?;
        }
        AbbrevOp::Char6 => {
            w.write_bits(0, 1)?;
            w.write_bits(4, 3)?;
        }
        AbbrevOp::Blob => {
            w.write_bits(0, 1)?;
            w.write_bits(5, 3)?;
        }
    }
    Ok(())
}

fn abbrev_encoded_op_count(ab: &Abbrev) -> u64 {
    let mut n = 0u64;
    for op in &ab.ops {
        if matches!(op, AbbrevOp::Array(_)) {
            n += 2;
        } else {
            n += 1;
        }
    }
    n
}

fn write_abbrev(w: &mut BitWriter, ab: &Abbrev) -> Result<(), DxilError> {
    w.write_vbr64(abbrev_encoded_op_count(ab), 5)?;
    for op in &ab.ops {
        write_abbrev_op(w, op)?;
    }
    Ok(())
}

fn write_scalar_op(w: &mut BitWriter, op: &AbbrevOp, val: u64) -> Result<(), DxilError> {
    match op {
        AbbrevOp::Literal(_) => Ok(()),
        AbbrevOp::Fixed(bits) => w.write_bits(val, *bits),
        AbbrevOp::Vbr(bits) => w.write_vbr64(val, *bits),
        AbbrevOp::Char6 => w.write_bits(val, 6),
        AbbrevOp::Array(_) | AbbrevOp::Blob => Err(DxilError::InvalidBitcode(
            "nested Array/Blob in scalar abbrev op".into(),
        )),
    }
}

fn write_abbrev_record(w: &mut BitWriter, ab: &Abbrev, rec: &Record) -> Result<(), DxilError> {
    let mut all_ops = Vec::with_capacity(rec.ops.len() + 1);
    all_ops.push(rec.code as u64);
    all_ops.extend_from_slice(&rec.ops);

    let mut pos = 0usize;
    for op in &ab.ops {
        match op {
            AbbrevOp::Array(elt) => {
                let remaining = all_ops.len().saturating_sub(pos);
                w.write_vbr64(remaining as u64, 6)?;
                for &v in &all_ops[pos..] {
                    write_scalar_op(w, elt, v)?;
                }
                pos = all_ops.len();
            }
            AbbrevOp::Blob => {
                let bytes = rec.blob.as_deref().unwrap_or(&[]);
                w.write_vbr64(bytes.len() as u64, 6)?;
                w.write_bytes_aligned(bytes)?;
            }
            other => {
                let v = *all_ops.get(pos).ok_or_else(|| {
                    DxilError::InvalidBitcode("record has fewer operands than abbrev".into())
                })?;
                if let AbbrevOp::Literal(lit) = other {
                    if *lit != v {
                        return Err(DxilError::InvalidBitcode(
                            "record operand does not match abbrev literal".into(),
                        ));
                    }
                }
                write_scalar_op(w, other, v)?;
                pos += 1;
            }
        }
    }
    if pos != all_ops.len() {
        return Err(DxilError::InvalidBitcode(
            "record has more operands than abbrev".into(),
        ));
    }
    Ok(())
}

fn write_block_items(
    w: &mut BitWriter,
    block_id: Option<u32>,
    abbrev_width: u8,
    items: &[BlockItem],
    blockinfo_abbrevs: &mut HashMap<u32, Vec<Abbrev>>,
    preserve_abbrevs: bool,
) -> Result<(), DxilError> {
    let mut abbrevs: Vec<Abbrev> = if preserve_abbrevs {
        block_id
            .and_then(|bid| blockinfo_abbrevs.get(&bid).cloned())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut cur_blockinfo_bid: Option<u32> = None;

    for item in items {
        match item {
            BlockItem::SubBlock(sub) => {
                w.write_bits(ENTER_SUBBLOCK as u64, abbrev_width)?;
                w.write_vbr64(sub.id as u64, 8)?;
                w.write_vbr64(sub.abbrev_width as u64, 4)?;
                w.flush_aligned_bytes()?;
                let len_byte_pos = w.data.len();
                w.write_bits(0, 32)?;
                w.flush_aligned_bytes()?;
                let body_start_byte = w.data.len();

                write_block_items(
                    w,
                    Some(sub.id),
                    sub.abbrev_width,
                    &sub.items,
                    blockinfo_abbrevs,
                    preserve_abbrevs,
                )?;
                w.write_bits(END_BLOCK as u64, sub.abbrev_width)?;
                w.flush_aligned_bytes()?;
                let body_end_byte = w.data.len();
                let word_count = ((body_end_byte - body_start_byte) / 4) as u32;
                w.patch_u32_at_byte(len_byte_pos, word_count)?;
            }
            BlockItem::DefineAbbrev(ab) => {
                if preserve_abbrevs {
                    w.write_bits(DEFINE_ABBREV as u64, abbrev_width)?;
                    write_abbrev(w, ab)?;
                    if block_id == Some(BLOCKINFO_BLOCK_ID) {
                        if let Some(target_bid) = cur_blockinfo_bid {
                            blockinfo_abbrevs
                                .entry(target_bid)
                                .or_default()
                                .push(ab.clone());
                        }
                    } else {
                        abbrevs.push(ab.clone());
                    }
                }
            }
            BlockItem::Record(rec) => {
                if block_id == Some(BLOCKINFO_BLOCK_ID) && rec.code == BLOCKINFO_SETBID {
                    if let Some(&target) = rec.ops.first() {
                        cur_blockinfo_bid = Some(target as u32);
                    }
                }
                let use_abbrev = if preserve_abbrevs {
                    rec.abbrev_id.and_then(|aid| {
                        let idx = aid.checked_sub(4)? as usize;
                        abbrevs.get(idx).map(|ab| (aid, ab))
                    })
                } else {
                    None
                };

                if let Some((aid, ab)) = use_abbrev {
                    w.write_bits(aid as u64, abbrev_width)?;
                    write_abbrev_record(w, ab, rec)?;
                } else if rec.blob.is_some() {
                    return Err(DxilError::InvalidBitcode(
                        "blob record requires its abbreviation".into(),
                    ));
                } else {
                    w.write_bits(UNABBREV_RECORD as u64, abbrev_width)?;
                    w.write_vbr64(rec.code as u64, 6)?;
                    w.write_vbr64(rec.ops.len() as u64, 6)?;
                    for &v in &rec.ops {
                        w.write_vbr64(v, 6)?;
                    }
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

impl Bitstream {
    /// Parses an LLVM 3.7 bitcode stream (`BC\xC0\xDE` or 20-byte wrapper).
    pub fn parse(bytes: &[u8]) -> Result<Self, DxilError> {
        let slice = strip_bitcode_wrapper(bytes)?;
        if slice.len() < 4 || slice[0..4] != BITCODE_MAGIC {
            return Err(DxilError::InvalidBitcode("missing BC\\xC0\\xDE magic".into()));
        }
        let mut r = BitReader::new(&slice[4..])?;
        let mut blockinfo_abbrevs = HashMap::new();
        let items = parse_block_items(&mut r, None, 2, &mut blockinfo_abbrevs, 0, None)?;
        Ok(Self { items })
    }

    /// Re-emits the bitstream preserving abbreviation IDs (byte-for-byte round-trip).
    pub fn emit(&self) -> Result<Vec<u8>, DxilError> {
        self.emit_inner(true)
    }

    /// Re-emits all records as `UNABBREV_RECORD` (useful for structural equivalence checks).
    pub fn emit_unabbreviated(&self) -> Result<Vec<u8>, DxilError> {
        self.emit_inner(false)
    }

    fn emit_inner(&self, preserve_abbrevs: bool) -> Result<Vec<u8>, DxilError> {
        let mut w = BitWriter::new();
        w.write_bytes_aligned(&BITCODE_MAGIC)?;
        let mut blockinfo_abbrevs = HashMap::new();
        write_block_items(
            &mut w,
            None,
            2,
            &self.items,
            &mut blockinfo_abbrevs,
            preserve_abbrevs,
        )?;
        w.finish()
    }

    /// Finds the first top-level block with the given ID (e.g. `8` = `MODULE_BLOCK`).
    pub fn find_block(&self, id: u32) -> Option<&Block> {
        self.items.iter().find_map(|item| match item {
            BlockItem::SubBlock(b) if b.id == id => Some(b),
            _ => None,
        })
    }
}

fn strip_bitcode_wrapper(bytes: &[u8]) -> Result<&[u8], DxilError> {
    if bytes.len() >= 20 {
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic == BITCODE_WRAPPER_MAGIC {
            let offset =
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
            let size =
                u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
            let end = offset
                .checked_add(size)
                .ok_or_else(|| DxilError::InvalidBitcode("wrapper offset/size overflow".into()))?;
            if end > bytes.len() {
                return Err(DxilError::InvalidBitcode(
                    "bitcode wrapper slice out of bounds".into(),
                ));
            }
            return Ok(&bytes[offset..end]);
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxbc::{null_vs_bytecode, DxbcContainer};

    #[test]
    fn null_vs_bitcode_exact_byte_roundtrip() {
        let raw = null_vs_bytecode();
        let c = DxbcContainer::parse(&raw).unwrap();
        let (_hdr, bc) = c.dxil_bitcode().unwrap();

        let bs = Bitstream::parse(bc).expect("parse NullVs bitcode");
        let emitted = bs.emit().expect("emit NullVs bitcode");
        assert_eq!(emitted, bc, "exact byte-for-byte round-trip failed");

        let unabbrev = bs
            .emit_unabbreviated()
            .expect("emit unabbreviated NullVs bitcode");
        let bs2 = Bitstream::parse(&unabbrev).expect("re-parse unabbreviated");
        assert_eq!(
            bs.find_block(8).unwrap().subblocks().count(),
            bs2.find_block(8).unwrap().subblocks().count()
        );
    }

    #[test]
    fn blockinfo_abbrev_and_char6_and_blob_roundtrip() {
        let ab_str = Abbrev {
            ops: vec![
                AbbrevOp::Literal(2),
                AbbrevOp::Array(Box::new(AbbrevOp::Char6)),
            ],
        };
        let char6_ops: Vec<u64> = b"dxil_6.5".iter().map(|&b| encode_char6(b).unwrap()).collect();
        let bs = Bitstream {
            items: vec![
                BlockItem::SubBlock(Block {
                    id: BLOCKINFO_BLOCK_ID,
                    abbrev_width: 2,
                    items: vec![
                        BlockItem::Record(Record {
                            code: BLOCKINFO_SETBID,
                            abbrev_id: None,
                            ops: vec![8],
                            blob: None,
                        }),
                        BlockItem::DefineAbbrev(ab_str),
                    ],
                }),
                BlockItem::SubBlock(Block {
                    id: 8,
                    abbrev_width: 3,
                    items: vec![
                        BlockItem::Record(Record {
                            code: 2,
                            abbrev_id: Some(4),
                            ops: char6_ops,
                            blob: None,
                        }),
                        BlockItem::DefineAbbrev(Abbrev {
                            ops: vec![AbbrevOp::Literal(9), AbbrevOp::Blob],
                        }),
                        BlockItem::Record(Record {
                            code: 9,
                            abbrev_id: Some(5),
                            ops: Vec::new(),
                            blob: Some(vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42]),
                        }),
                    ],
                }),
            ],
        };
        let bytes = bs.emit().unwrap();
        let parsed = Bitstream::parse(&bytes).unwrap();
        assert_eq!(parsed, bs);
    }

    #[test]
    fn rejects_malformed_bitstreams_cleanly() {
        assert!(Bitstream::parse(&[]).is_err());
        assert!(Bitstream::parse(b"NOPE").is_err());
        let raw = null_vs_bytecode();
        let c = DxbcContainer::parse(&raw).unwrap();
        let (_hdr, bc) = c.dxil_bitcode().unwrap();
        for len in (0..4).chain(5..bc.len()) {
            assert!(
                Bitstream::parse(&bc[..len]).is_err(),
                "truncated bitcode at len {len} should fail"
            );
        }
    }
}
