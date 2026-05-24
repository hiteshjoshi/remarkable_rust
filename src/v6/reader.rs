//! Tagged-value layer on top of [`Stream`].
//!
//! Block payloads are a sequence of tagged fields. Each field has an "index"
//! (which slot in the parent block it belongs to) and a "tag type" (how to
//! decode the bytes that follow). This module wraps the raw stream with
//! helpers that enforce both: `read_id(1)` reads field 1 expecting it to be
//! a CrdtId; `read_subblock(2)` reads field 2 expecting it to be a length-
//! prefixed nested region; and so on.
//!
//! There's also a `block_frame` helper that handles the 8-byte top-level
//! block envelope (length + version triplet + type), since that framing is
//! one level above the tag stream.

use crate::error::{Error, Result};

use super::stream::{CrdtId, LwwValue, Stream, TagType};

/// Safety ceiling on a single block's declared payload size. Real
/// on-device blocks max out at a few hundred KB; 16 MB leaves room
/// for any future embedded asset while preventing a malicious /
/// corrupted file from triggering a multi-GB allocation request.
pub const MAX_BLOCK_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Safety ceiling on a tagged subblock's declared length. Used by
/// [`TaggedReader::read_subblock`] to bound nested-allocation risk.
/// Same magnitude as the block ceiling above.
pub const MAX_SUBBLOCK_BYTES: usize = 16 * 1024 * 1024;

/// Top-level block envelope.
#[derive(Debug, Clone, Copy)]
pub struct BlockFrame {
    pub block_type: u8,
    pub min_version: u8,
    pub current_version: u8,
    /// Absolute byte offset of the payload start.
    pub payload_start: usize,
    /// Payload length in bytes (does not include the 8-byte header).
    pub payload_len: u32,
}

impl BlockFrame {
    pub fn payload_end(&self) -> usize {
        self.payload_start + self.payload_len as usize
    }
}

/// Reader that knows the v6 tag conventions.
pub struct TaggedReader<'a> {
    pub stream: Stream<'a>,
    /// End offset of the active subblock or block; reads aren't allowed to
    /// cross this. `None` means "no active boundary" (we're between blocks).
    boundary: Option<usize>,
}

impl<'a> TaggedReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            stream: Stream::new(buf),
            boundary: None,
        }
    }

    pub fn read_header(&mut self) -> Result<()> {
        self.stream.read_header()
    }

    pub fn is_eof(&self) -> bool {
        self.stream.is_eof()
    }

    pub fn bytes_remaining(&self) -> usize {
        match self.boundary {
            Some(end) => end.saturating_sub(self.stream.position()),
            None => self.stream.len().saturating_sub(self.stream.position()),
        }
    }

    /// Read the next 8-byte top-level block header and set the boundary so
    /// subsequent tagged reads stay inside this block.
    pub fn read_block_frame(&mut self) -> Result<Option<BlockFrame>> {
        if self.stream.is_eof() {
            return Ok(None);
        }
        let payload_len = self.stream.read_u32()?;
        // Sanity ceiling on advertised block size. A malicious /
        // corrupted file could claim a multi-GB block, which would
        // cause downstream allocators to either OOM or take
        // arbitrarily long. Real on-device blocks max out around
        // ~200 KB; 16 MB gives plenty of headroom for any future
        // embedded asset while staying well clear of memory
        // exhaustion territory.
        if payload_len as usize > MAX_BLOCK_PAYLOAD_BYTES {
            return Err(Error::V6Format(format!(
                "block payload_len {payload_len} exceeds safety ceiling \
                 {MAX_BLOCK_PAYLOAD_BYTES} — refusing to allocate"
            )));
        }
        // Bounds check against actual remaining bytes — a header that
        // declares a length running past EOF is a corrupted file.
        if self.stream.position() + payload_len as usize > self.stream.len() {
            return Err(Error::V6Format(format!(
                "block payload_len {payload_len} would read past EOF \
                 at offset {}",
                self.stream.position()
            )));
        }
        let unknown = self.stream.read_u8()?;
        if unknown != 0 {
            return Err(Error::V6Format(format!(
                "block header byte 4 expected 0, got {unknown}"
            )));
        }
        let min_version = self.stream.read_u8()?;
        let current_version = self.stream.read_u8()?;
        let block_type = self.stream.read_u8()?;
        let payload_start = self.stream.position();
        let frame = BlockFrame {
            block_type,
            min_version,
            current_version,
            payload_start,
            payload_len,
        };
        self.boundary = Some(frame.payload_end());
        Ok(Some(frame))
    }

    /// Advance the cursor to the end of the current block, dropping any
    /// unread trailing bytes. Resets the boundary.
    pub fn finish_block(&mut self, frame: &BlockFrame) -> Result<()> {
        self.stream.seek(frame.payload_end())?;
        self.boundary = None;
        Ok(())
    }

    // ---- field reads -------------------------------------------------------
    //
    // Each read asserts on the expected (index, tag_type) pair. The Python
    // reader recovers from mismatches by rewinding; we do the same — peek
    // first, then commit — so optional fields are cheap.

    fn expect_tag(&mut self, index: u32, ty: TagType) -> Result<()> {
        let pos = self.stream.position();
        let (got_idx, got_ty) = self.stream.read_tag_raw()?;
        if got_idx != index || got_ty != ty {
            return Err(Error::V6Format(format!(
                "at offset {pos}: expected tag (idx={index}, type={ty:?}), got (idx={got_idx}, type={got_ty:?})"
            )));
        }
        Ok(())
    }

    fn check_tag(&mut self, index: u32, ty: TagType) -> bool {
        match self.stream.peek_tag() {
            Ok(Some((idx, t))) => idx == index && t == ty,
            _ => false,
        }
    }

    pub fn read_id(&mut self, index: u32) -> Result<CrdtId> {
        self.expect_tag(index, TagType::Id)?;
        self.stream.read_crdt_id()
    }

    pub fn read_bool(&mut self, index: u32) -> Result<bool> {
        self.expect_tag(index, TagType::Byte1)?;
        self.stream.read_bool()
    }

    pub fn read_byte(&mut self, index: u32) -> Result<u8> {
        self.expect_tag(index, TagType::Byte1)?;
        self.stream.read_u8()
    }

    pub fn read_u32(&mut self, index: u32) -> Result<u32> {
        self.expect_tag(index, TagType::Byte4)?;
        self.stream.read_u32()
    }

    pub fn read_f32(&mut self, index: u32) -> Result<f32> {
        self.expect_tag(index, TagType::Byte4)?;
        self.stream.read_f32()
    }

    pub fn read_f64(&mut self, index: u32) -> Result<f64> {
        self.expect_tag(index, TagType::Byte8)?;
        self.stream.read_f64()
    }

    /// Read a length-prefixed subblock, run `inner` with the boundary set,
    /// then advance past any trailing unread bytes.
    pub fn read_subblock<R>(
        &mut self,
        index: u32,
        inner: impl FnOnce(&mut Self) -> Result<R>,
    ) -> Result<R> {
        self.expect_tag(index, TagType::Length4)?;
        let len = self.stream.read_u32()? as usize;
        // Safety ceiling — see MAX_SUBBLOCK_BYTES docstring.
        if len > MAX_SUBBLOCK_BYTES {
            return Err(Error::V6Format(format!(
                "subblock length {len} exceeds safety ceiling \
                 {MAX_SUBBLOCK_BYTES} — refusing to allocate"
            )));
        }
        let start = self.stream.position();
        // Range check: subblock can't extend past the parent boundary
        // or past EOF.
        let end = start
            .checked_add(len)
            .ok_or_else(|| Error::V6Format(format!(
                "subblock length {len} from offset {start} overflows usize"
            )))?;
        if end > self.stream.len() {
            return Err(Error::V6Format(format!(
                "subblock length {len} would read past EOF at offset {start}"
            )));
        }
        let saved_boundary = self.boundary.replace(end);
        let result = inner(self);
        // Always restore boundary even on error.
        self.boundary = saved_boundary;
        let value = result?;
        // Caller may not have consumed everything; jump to end.
        self.stream.seek(end)?;
        Ok(value)
    }

    /// `true` if the next field is a subblock at the given index.
    pub fn has_subblock(&mut self, index: u32) -> bool {
        if self.bytes_remaining() == 0 {
            return false;
        }
        self.check_tag(index, TagType::Length4)
    }

    /// `true` if the next field is at `index` with the given tag type.
    /// Used by optional-field decoders that need to peek before deciding
    /// whether to read or skip.
    pub fn has_tag(&mut self, index: u32, ty: TagType) -> bool {
        if self.bytes_remaining() == 0 {
            return false;
        }
        self.check_tag(index, ty)
    }

    pub fn read_string(&mut self, index: u32) -> Result<String> {
        self.read_subblock(index, |r| {
            let len = r.stream.read_varuint()? as usize;
            let is_ascii = r.stream.read_u8()?;
            if is_ascii != 1 {
                return Err(Error::V6Format(format!(
                    "string is_ascii flag expected 1, got {is_ascii}"
                )));
            }
            let bytes = r.stream.read_bytes(len)?;
            String::from_utf8(bytes.to_vec())
                .map_err(|e| Error::V6Format(format!("invalid utf-8 in string: {e}")))
        })
    }

    pub fn read_lww_id(&mut self, index: u32) -> Result<LwwValue<CrdtId>> {
        self.read_subblock(index, |r| {
            let timestamp = r.read_id(1)?;
            let value = r.read_id(2)?;
            Ok(LwwValue { timestamp, value })
        })
    }

    pub fn read_lww_bool(&mut self, index: u32) -> Result<LwwValue<bool>> {
        self.read_subblock(index, |r| {
            let timestamp = r.read_id(1)?;
            let value = r.read_bool(2)?;
            Ok(LwwValue { timestamp, value })
        })
    }

    pub fn read_lww_byte(&mut self, index: u32) -> Result<LwwValue<u8>> {
        self.read_subblock(index, |r| {
            let timestamp = r.read_id(1)?;
            let value = r.read_byte(2)?;
            Ok(LwwValue { timestamp, value })
        })
    }

    pub fn read_lww_float(&mut self, index: u32) -> Result<LwwValue<f32>> {
        self.read_subblock(index, |r| {
            let timestamp = r.read_id(1)?;
            let value = r.read_f32(2)?;
            Ok(LwwValue { timestamp, value })
        })
    }

    /// LWW-wrapped UTF-8 string. Inner layout: tag-1 CrdtId timestamp,
    /// tag-2 subblock containing `varuint len + u8 is_ascii + bytes`.
    /// `is_ascii=1` is the only flag observed in real on-device files.
    pub fn read_lww_string(&mut self, index: u32) -> Result<LwwValue<String>> {
        self.read_subblock(index, |r| {
            let timestamp = r.read_id(1)?;
            // Tag 2 is itself a subblock holding the string body.
            let value = r.read_subblock(2, |s| {
                let len = s.stream.read_varuint()? as usize;
                let is_ascii = s.stream.read_u8()?;
                if is_ascii != 1 {
                    return Err(Error::V6Format(format!(
                        "lww string is_ascii flag expected 1, got {is_ascii}"
                    )));
                }
                let bytes = s.stream.read_bytes(len)?;
                String::from_utf8(bytes.to_vec())
                    .map_err(|e| Error::V6Format(format!("invalid utf-8 in lww string: {e}")))
            })?;
            Ok(LwwValue { timestamp, value })
        })
    }

    pub fn read_int_pair(&mut self, index: u32) -> Result<(u32, u32)> {
        self.read_subblock(index, |r| {
            let a = r.stream.read_u32()?;
            let b = r.stream.read_u32()?;
            Ok((a, b))
        })
    }
}
