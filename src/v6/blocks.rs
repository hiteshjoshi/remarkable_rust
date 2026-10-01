//! Decoders for known v6 block types.
//!
//! Phase 0 scope: read everything we need to round-trip-validate against
//! rmscene's fixtures. The crown jewel is [`RootTextBlock`] — that's the
//! block our `self_push` path will *write* in Phase 1+.
//!
//! Blocks we don't fully parse yet are stored as [`Block::Raw`] (block type
//! plus raw payload bytes). That keeps the decoder resilient: a fixture with
//! a stroke block we don't understand still parses, we just preserve the
//! bytes verbatim for later round-trip use.

use uuid::Uuid;

use crate::error::{Error, Result};

use super::reader::{BlockFrame, TaggedReader};
use super::stream::{CrdtId, LwwValue, TagType};
use super::writer::TaggedWriter;

/// One top-level block. We decode the types we care about and stash the rest
/// as raw bytes so we can still round-trip arbitrary fixtures.
///
/// Typed blocks carry an `extra_data` slot that captures any trailing bytes
/// the typed decoder didn't consume — newer firmware versions append fields
/// our decoder doesn't model yet, and preserving them is the only way to
/// guarantee byte-equal round-trips against arbitrary on-device files.
#[derive(Debug, Clone)]
pub enum Block {
    Migration(MigrationInfoBlock),
    AuthorIds(AuthorIdsBlock),
    PageInfo(PageInfoBlock),
    SceneInfo(SceneInfoBlock),
    RootText(RootTextBlock),
    /// 0x05 — A single stroke (handwritten line) inside the scene CRDT.
    SceneLineItem(SceneLineItemBlock),
    /// 0x02 — Group metadata: node_id + label + visibility + optional
    /// anchor (where this group's strokes are positioned on the page).
    /// Strokes whose `parent_id` matches a group's `node_id` get
    /// translated by that group's anchor when rendered.
    TreeNode(TreeNodeBlock),
    /// 0x04 — Places a group as a child of another group. The block's
    /// outer `parent_id` is the parent group's node_id; the inner
    /// `child_id` (when present) is the nested child group. Walking
    /// these edges reconstructs the scene tree for transform-stacking
    /// during render.
    SceneGroupItem(SceneGroupItemBlock),
    Raw {
        block_type: u8,
        min_version: u8,
        current_version: u8,
        payload: Vec<u8>,
    },
}

/// Return the effective typed-text block for a page.
///
/// A v6 stream may contain more than one `RootTextBlock`. They are full
/// replacements rather than CRDT entries to merge: rmscene's scene builder
/// overwrites its current root text as it encounters each block. There is no
/// useful block clock (`block_id` is normally `(0, 0)`), so file order is the
/// update order and the last block wins.
pub(crate) fn latest_root_text(blocks: &[Block]) -> Option<&RootTextBlock> {
    blocks.iter().rev().find_map(|block| match block {
        Block::RootText(root_text) => Some(root_text),
        _ => None,
    })
}

impl Block {
    pub fn block_type(&self) -> u8 {
        match self {
            Block::Migration(_) => 0x00,
            Block::AuthorIds(_) => 0x09,
            Block::PageInfo(_) => 0x0A,
            Block::SceneInfo(_) => 0x0D,
            Block::RootText(_) => 0x07,
            Block::SceneLineItem(_) => 0x05,
            Block::TreeNode(_) => 0x02,
            Block::SceneGroupItem(_) => 0x04,
            Block::Raw { block_type, .. } => *block_type,
        }
    }

    /// `(min_version, current_version)` declared in the block envelope.
    pub fn versions(&self) -> (u8, u8) {
        match self {
            Block::Migration(b) => (b.min_version, b.current_version),
            Block::AuthorIds(b) => (b.min_version, b.current_version),
            Block::PageInfo(b) => (b.min_version, b.current_version),
            Block::SceneInfo(b) => (b.min_version, b.current_version),
            Block::RootText(b) => (b.min_version, b.current_version),
            Block::SceneLineItem(b) => (b.min_version, b.current_version),
            Block::TreeNode(b) => (b.min_version, b.current_version),
            Block::SceneGroupItem(b) => (b.min_version, b.current_version),
            Block::Raw {
                min_version,
                current_version,
                ..
            } => (*min_version, *current_version),
        }
    }

    pub fn read(reader: &mut TaggedReader<'_>) -> Result<Self> {
        let frame = reader
            .read_block_frame()?
            .ok_or_else(|| Error::V6Format("expected block, got EOF".into()))?;
        let mut block = match frame.block_type {
            0x00 => Block::Migration(MigrationInfoBlock::from_stream(reader, &frame)?),
            0x09 => Block::AuthorIds(AuthorIdsBlock::from_stream(reader, &frame)?),
            0x0A => Block::PageInfo(PageInfoBlock::from_stream(reader, &frame)?),
            0x0D => Block::SceneInfo(SceneInfoBlock::from_stream(reader, &frame)?),
            0x07 => Block::RootText(RootTextBlock::from_stream(reader, &frame)?),
            0x05 => Block::SceneLineItem(SceneLineItemBlock::from_stream(reader, &frame)?),
            0x02 => Block::TreeNode(TreeNodeBlock::from_stream(reader, &frame)?),
            0x04 => Block::SceneGroupItem(SceneGroupItemBlock::from_stream(reader, &frame)?),
            _ => {
                let bytes = reader
                    .stream
                    .read_bytes(frame.payload_len as usize)?
                    .to_vec();
                Block::Raw {
                    block_type: frame.block_type,
                    min_version: frame.min_version,
                    current_version: frame.current_version,
                    payload: bytes,
                }
            }
        };

        // Capture any bytes the typed decoder didn't consume. These are
        // fields newer firmware added that we don't model yet; preserving
        // them lets us round-trip arbitrary on-device files byte-for-byte.
        // (Raw blocks consume the whole payload above, so there's nothing
        // left to capture for them.)
        if let Some(slot) = block.extra_data_mut() {
            let remaining = frame.payload_end().saturating_sub(reader.stream.position());
            if remaining > 0 {
                *slot = reader.stream.read_bytes(remaining)?.to_vec();
            }
        }
        reader.finish_block(&frame)?;
        Ok(block)
    }

    fn extra_data_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Block::Migration(b) => Some(&mut b.extra_data),
            Block::AuthorIds(b) => Some(&mut b.extra_data),
            Block::PageInfo(b) => Some(&mut b.extra_data),
            Block::SceneInfo(b) => Some(&mut b.extra_data),
            Block::RootText(b) => Some(&mut b.extra_data),
            Block::SceneLineItem(b) => Some(&mut b.extra_data),
            Block::TreeNode(b) => Some(&mut b.extra_data),
            Block::SceneGroupItem(b) => Some(&mut b.extra_data),
            Block::Raw { .. } => None,
        }
    }

    fn extra_data(&self) -> &[u8] {
        match self {
            Block::Migration(b) => &b.extra_data,
            Block::AuthorIds(b) => &b.extra_data,
            Block::PageInfo(b) => &b.extra_data,
            Block::SceneInfo(b) => &b.extra_data,
            Block::RootText(b) => &b.extra_data,
            Block::SceneLineItem(b) => &b.extra_data,
            Block::TreeNode(b) => &b.extra_data,
            Block::SceneGroupItem(b) => &b.extra_data,
            Block::Raw { .. } => &[],
        }
    }

    pub fn write(&self, w: &mut TaggedWriter) -> Result<()> {
        let (min_v, cur_v) = self.versions();
        let block_type = self.block_type();
        w.write_block(block_type, min_v, cur_v, |w| {
            match self {
                Block::Migration(b) => b.write_payload(w)?,
                Block::AuthorIds(b) => b.write_payload(w)?,
                Block::PageInfo(b) => b.write_payload(w)?,
                Block::SceneInfo(b) => b.write_payload(w)?,
                Block::RootText(b) => b.write_payload(w)?,
                Block::SceneLineItem(b) => b.write_payload(w)?,
                Block::TreeNode(b) => b.write_payload(w)?,
                Block::SceneGroupItem(b) => b.write_payload(w)?,
                Block::Raw { payload, .. } => w.write_raw_slice(payload),
            }
            w.write_raw_slice(self.extra_data());
            Ok(())
        })
    }
}

// ---------- 0x00 MigrationInfoBlock --------------------------------------

#[derive(Debug, Clone)]
pub struct MigrationInfoBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub migration_id: CrdtId,
    pub is_device: bool,
    /// Added in firmware v3.2.2. `None` means the field was not present in
    /// the source file — preserve that so re-encode produces byte-identical
    /// output for older fixtures.
    pub unknown: Option<bool>,
    /// Trailing bytes inside the block envelope that the typed decoder
    /// didn't consume — newer firmware may add fields we don't model.
    pub extra_data: Vec<u8>,
}

impl MigrationInfoBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let migration_id = r.read_id(1)?;
        let is_device = r.read_bool(2)?;
        let unknown = if r.bytes_remaining() > 0 {
            Some(r.read_bool(3)?)
        } else {
            None
        };
        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            migration_id,
            is_device,
            unknown,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_id(1, self.migration_id);
        w.write_bool(2, self.is_device);
        if let Some(u) = self.unknown {
            w.write_bool(3, u);
        }
        Ok(())
    }
}

// ---------- 0x09 AuthorIdsBlock ------------------------------------------

#[derive(Debug, Clone)]
pub struct AuthorIdsBlock {
    pub min_version: u8,
    pub current_version: u8,
    /// Author entries in original file order. Using a `Vec` rather than a
    /// map: xochitl writes authors in a specific order and round-trip
    /// byte-equality depends on preserving it.
    pub authors: Vec<(u16, Uuid)>,
    pub extra_data: Vec<u8>,
}

impl AuthorIdsBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let n = r.stream.read_varuint()?;
        // Every author consumes at least one byte inside this block.
        if n > r.bytes_remaining() as u64 {
            return Err(Error::V6Format(format!(
                "author count {n} exceeds remaining block bytes {}",
                r.bytes_remaining()
            )));
        }
        let n = n as usize;
        let mut authors = Vec::with_capacity(n);
        for _ in 0..n {
            r.read_subblock(0, |r| {
                let uuid_len = r.stream.read_varuint()? as usize;
                if uuid_len != 16 {
                    return Err(Error::V6Format(format!(
                        "expected 16-byte UUID, got {uuid_len}"
                    )));
                }
                let bytes = r.stream.read_bytes(16)?;
                // The UUID is stored "bytes_le" — same layout used by the
                // .NET Guid binary form. uuid::Uuid::from_bytes_le matches.
                let mut buf = [0u8; 16];
                buf.copy_from_slice(bytes);
                let uuid = Uuid::from_bytes_le(buf);
                let author_id = r.stream.read_u16()?;
                authors.push((author_id, uuid));
                Ok(())
            })?;
        }
        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            authors,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_raw_varuint(self.authors.len() as u64);
        for (author_id, uuid) in &self.authors {
            w.write_subblock(0, |w| {
                let bytes = uuid.to_bytes_le();
                w.write_raw_varuint(bytes.len() as u64);
                w.write_raw_slice(&bytes);
                w.write_raw_u16(*author_id);
                Ok(())
            })?;
        }
        Ok(())
    }
}

// ---------- 0x0A PageInfoBlock -------------------------------------------

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PageInfoBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub loads_count: u32,
    pub merges_count: u32,
    pub text_chars_count: u32,
    pub text_lines_count: u32,
    /// Type code stamped on the page by xochitl. Optional in older files.
    pub type_code: Option<u32>,
    pub extra_data: Vec<u8>,
}

impl PageInfoBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let loads_count = r.read_u32(1)?;
        let merges_count = r.read_u32(2)?;
        let text_chars_count = r.read_u32(3)?;
        let text_lines_count = r.read_u32(4)?;
        let type_code = if r.bytes_remaining() > 0 {
            Some(r.read_u32(5)?)
        } else {
            None
        };
        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            loads_count,
            merges_count,
            text_chars_count,
            text_lines_count,
            type_code,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_u32_tagged(1, self.loads_count);
        w.write_u32_tagged(2, self.merges_count);
        w.write_u32_tagged(3, self.text_chars_count);
        w.write_u32_tagged(4, self.text_lines_count);
        if let Some(code) = self.type_code {
            w.write_u32_tagged(5, code);
        }
        Ok(())
    }
}

// ---------- 0x0D SceneInfoBlock ------------------------------------------

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SceneInfoBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub current_layer: LwwValue<CrdtId>,
    pub background_visible: Option<LwwValue<bool>>,
    pub root_document_visible: Option<LwwValue<bool>>,
    pub paper_size: Option<(u32, u32)>,
    pub extra_data: Vec<u8>,
}

impl SceneInfoBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let current_layer = r.read_lww_id(1)?;
        let background_visible = if r.bytes_remaining() > 0 {
            Some(r.read_lww_bool(2)?)
        } else {
            None
        };
        let root_document_visible = if r.bytes_remaining() > 0 {
            Some(r.read_lww_bool(3)?)
        } else {
            None
        };
        let paper_size = if r.bytes_remaining() > 0 {
            Some(r.read_int_pair(5)?)
        } else {
            None
        };
        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            current_layer,
            background_visible,
            root_document_visible,
            paper_size,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_lww_id(1, self.current_layer)?;
        if let Some(v) = self.background_visible {
            w.write_lww_bool(2, v)?;
        }
        if let Some(v) = self.root_document_visible {
            w.write_lww_bool(3, v)?;
        }
        if let Some(pair) = self.paper_size {
            w.write_int_pair(5, pair)?;
        }
        Ok(())
    }
}

// ---------- 0x07 RootTextBlock — the typed-text payload ------------------

/// Paragraph styles recognised by xochitl's typed-text renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ParagraphStyle {
    Basic = 0,
    Plain = 1,
    Heading = 2,
    Bold = 3,
    Bullet = 4,
    Bullet2 = 5,
    Checkbox = 6,
    CheckboxChecked = 7,
}

impl ParagraphStyle {
    pub fn from_u8(n: u8) -> Result<Self> {
        match n {
            0 => Ok(Self::Basic),
            1 => Ok(Self::Plain),
            2 => Ok(Self::Heading),
            3 => Ok(Self::Bold),
            4 => Ok(Self::Bullet),
            5 => Ok(Self::Bullet2),
            6 => Ok(Self::Checkbox),
            7 => Ok(Self::CheckboxChecked),
            // Newer firmware introduced style codes beyond 7 (e.g. 10
            // observed on Paper Pro). We don't model them but want decode
            // to survive — fall back to Plain so callers can still read
            // the rest of the file.
            _ => Ok(Self::Plain),
        }
    }
}

/// A single entry in the text CRDT sequence. Either a run of characters
/// (`Run`) or an inline formatting code (`Format`).
#[derive(Debug, Clone)]
pub enum TextItemValue {
    /// Run of UTF-8 characters. The `item_id` identifies the first char;
    /// subsequent chars have implicit sequential ids.
    Run(String),
    /// Inline formatting: 1=bold-on, 2=bold-off, 3=italic-on, 4=italic-off.
    Format(u32),
}

#[derive(Debug, Clone)]
pub struct TextItem {
    pub item_id: CrdtId,
    pub left_id: CrdtId,
    pub right_id: CrdtId,
    pub deleted_length: u32,
    pub value: TextItemValue,
}

#[derive(Debug, Clone)]
pub struct RootTextBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub block_id: CrdtId,
    pub items: Vec<TextItem>,
    /// Paragraph styles keyed by the CrdtId of the first character of the
    /// paragraph. `CrdtId::ZERO` is a sentinel meaning "the trailing
    /// paragraph after the last `\n`." Stored as a Vec to preserve file
    /// order for byte-equal round-trips.
    pub styles: Vec<(CrdtId, LwwValue<ParagraphStyle>)>,
    pub pos_x: f64,
    pub pos_y: f64,
    pub width: f32,
    pub extra_data: Vec<u8>,
}

impl RootTextBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let block_id = r.read_id(1)?;

        let (items, styles) = r.read_subblock(2, |r| {
            let items = r.read_subblock(1, |r| {
                r.read_subblock(1, |r| {
                    let n = r.stream.read_varuint()?;
                    // Every item consumes at least one byte inside this subblock.
                    if n > r.bytes_remaining() as u64 {
                        return Err(Error::V6Format(format!(
                            "text item count {n} exceeds remaining subblock bytes {}",
                            r.bytes_remaining()
                        )));
                    }
                    let n = n as usize;
                    let mut out = Vec::with_capacity(n);
                    for _ in 0..n {
                        out.push(read_text_item(r)?);
                    }
                    Ok(out)
                })
            })?;

            let styles = r.read_subblock(2, |r| {
                r.read_subblock(1, |r| {
                    let n = r.stream.read_varuint()?;
                    // Every style consumes at least one byte inside this subblock.
                    if n > r.bytes_remaining() as u64 {
                        return Err(Error::V6Format(format!(
                            "text style count {n} exceeds remaining subblock bytes {}",
                            r.bytes_remaining()
                        )));
                    }
                    let n = n as usize;
                    let mut out = Vec::with_capacity(n);
                    for _ in 0..n {
                        out.push(read_text_format(r)?);
                    }
                    Ok(out)
                })
            })?;

            Ok((items, styles))
        })?;

        let (pos_x, pos_y) = r.read_subblock(3, |r| {
            let x = r.stream.read_f64()?;
            let y = r.stream.read_f64()?;
            Ok((x, y))
        })?;
        let width = r.read_f32(4)?;

        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            block_id,
            items,
            styles,
            pos_x,
            pos_y,
            width,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_id(1, self.block_id);

        w.write_subblock(2, |w| {
            // Text items wrapper (field 1) → inner subblock (field 1)
            w.write_subblock(1, |w| {
                w.write_subblock(1, |w| {
                    w.write_raw_varuint(self.items.len() as u64);
                    for item in &self.items {
                        write_text_item(item, w)?;
                    }
                    Ok(())
                })
            })?;

            // Formatting wrapper (field 2) → inner subblock (field 1)
            w.write_subblock(2, |w| {
                w.write_subblock(1, |w| {
                    w.write_raw_varuint(self.styles.len() as u64);
                    for (char_id, lww) in &self.styles {
                        write_text_format(*char_id, *lww, w)?;
                    }
                    Ok(())
                })
            })?;

            Ok(())
        })?;

        w.write_subblock(3, |w| {
            w.bytes.extend_from_slice(&self.pos_x.to_le_bytes());
            w.bytes.extend_from_slice(&self.pos_y.to_le_bytes());
            Ok(())
        })?;

        w.write_f32_tagged(4, self.width);
        Ok(())
    }
}

fn read_text_item(r: &mut TaggedReader<'_>) -> Result<TextItem> {
    r.read_subblock(0, |r| {
        let item_id = r.read_id(2)?;
        let left_id = r.read_id(3)?;
        let right_id = r.read_id(4)?;
        let deleted_length = r.read_u32(5)?;
        // Field 6 is either a string (subblock) or a 4-byte int format code.
        // String comes through `read_string_with_format`: text + optional
        // format code in field 2. For our purposes, a deleted-length>0
        // item carries an empty string; a normal item carries either a
        // string or a single format-int that lives at index 6 directly.
        // rmscene's read flow: try string first; if not present, value is
        // the format int. We mirror that.
        let value = if r.has_subblock(6) {
            let (text, fmt) = read_string_with_format(r, 6)?;
            match fmt {
                Some(code) if text.is_empty() => TextItemValue::Format(code),
                _ => TextItemValue::Run(text),
            }
        } else {
            // Some items legitimately have no value (deleted markers).
            TextItemValue::Run(String::new())
        };
        Ok(TextItem {
            item_id,
            left_id,
            right_id,
            deleted_length,
            value,
        })
    })
}

fn read_string_with_format(r: &mut TaggedReader<'_>, index: u32) -> Result<(String, Option<u32>)> {
    use super::stream::TagType;
    r.read_subblock(index, |r| {
        let len = r.stream.read_varuint()? as usize;
        let is_ascii = r.stream.read_u8()?;
        if is_ascii != 1 {
            return Err(Error::V6Format(format!(
                "string is_ascii flag expected 1, got {is_ascii}"
            )));
        }
        let bytes = r.stream.read_bytes(len)?;
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|e| Error::V6Format(format!("invalid utf-8: {e}")))?;
        // Format code is optional. rmscene checks the tag explicitly rather
        // than guessing from "is there data left," because the trailing
        // bytes of the subblock may legitimately not be a format code.
        let fmt = match r.stream.peek_tag()? {
            Some((2, TagType::Byte4)) => Some(r.read_u32(2)?),
            _ => None,
        };
        Ok((text, fmt))
    })
}

/// Decode one text-format entry from the formats wrapper.
///
/// The entries in this section are appended back-to-back — they are *not*
/// individually wrapped in a subblock. From rmscene:
///
/// 1. `char_id`: a **raw** CrdtId (no preceding tag).
/// 2. `timestamp`: a tagged ID at field index 1.
/// 3. Subblock at field index 2 containing two raw bytes: the first must
///    be 17 (0x11) — its meaning is undocumented — and the second is the
///    `ParagraphStyle` enum value.
fn read_text_format(r: &mut TaggedReader<'_>) -> Result<(CrdtId, LwwValue<ParagraphStyle>)> {
    let char_id = r.stream.read_crdt_id()?;
    let timestamp = r.read_id(1)?;
    let value = r.read_subblock(2, |r| {
        let marker = r.stream.read_u8()?;
        if marker != 17 {
            return Err(Error::V6Format(format!(
                "text format marker byte expected 17, got {marker}"
            )));
        }
        let style_byte = r.stream.read_u8()?;
        ParagraphStyle::from_u8(style_byte)
    })?;
    Ok((char_id, LwwValue { timestamp, value }))
}

fn write_text_item(item: &TextItem, w: &mut TaggedWriter) -> Result<()> {
    w.write_subblock(0, |w| {
        w.write_id(2, item.item_id);
        w.write_id(3, item.left_id);
        w.write_id(4, item.right_id);
        w.write_u32_tagged(5, item.deleted_length);
        match &item.value {
            // rmscene only emits field 6 when the value is non-empty (str or
            // int format code). Empty runs produce no subblock at all.
            TextItemValue::Run(s) if s.is_empty() => {}
            TextItemValue::Run(s) => {
                w.write_string(6, s)?;
            }
            TextItemValue::Format(code) => {
                // Format codes are stored as an empty string + trailing
                // u32-tagged format code, per rmscene's
                // `write_string_with_format(6, "", item.value)`.
                w.write_string_with_format(6, "", Some(*code))?;
            }
        }
        Ok(())
    })
}

fn write_text_format(
    char_id: CrdtId,
    lww: LwwValue<ParagraphStyle>,
    w: &mut TaggedWriter,
) -> Result<()> {
    // Raw char_id (no tag), tagged timestamp at field 1, then a subblock
    // (field 2) holding [0x11, style_code]. Mirrors the rmscene encoder.
    w.write_raw_crdt_id(char_id);
    w.write_id(1, lww.timestamp);
    w.write_subblock(2, |w| {
        w.write_raw_u8(17);
        w.write_raw_u8(lww.value as u8);
        Ok(())
    })?;
    Ok(())
}

// ---------- 0x05 SceneLineItemBlock --------------------------------------
//
// A single handwritten stroke in the scene CRDT. Wire format (shared with
// every SceneItemBlock variant):
//
//   tag 1: parent_id      CrdtId
//   tag 2: item_id        CrdtId
//   tag 3: left_id        CrdtId
//   tag 4: right_id       CrdtId
//   tag 5: deleted_length int (varuint via Byte4)
//   tag 6: subblock       optional; absent when item is tombstoned
//          inside: u8 item_type (== 0x03 for line) + line fields
//
// Line fields (inside the value subblock):
//   tag 1: tool        u32
//   tag 2: color       u32
//   tag 3: thickness_scale f64
//   tag 4: starting_length f32
//   tag 5: points      subblock of Point records (length-prefixed)
//   tag 6: timestamp   CrdtId
//   tag 7: move_id     CrdtId  (optional, newer firmware)
//   tag 8: color_rgba  u32     (optional, newer firmware)
//
// Decode logic lands in a follow-up commit; this struct exists now so the
// failing test that drives implementation can compile and reference the
// variant.
//
// References:
//   - rmscene scene_stream.py:636 (SceneLineItemBlock)
//   - rmscene scene_stream.py:465 (shared SceneItemBlock framing)

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SceneLineItemBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub parent_id: CrdtId,
    pub item_id: CrdtId,
    pub left_id: CrdtId,
    pub right_id: CrdtId,
    pub deleted_length: u32,
    /// `None` when the item is tombstoned (no value subblock present).
    pub line: Option<Line>,
    /// Raw bytes of the original payload, preserved so re-encode produces
    /// byte-identical output until the real decoder lands.
    pub raw_payload: Vec<u8>,
    /// Trailing bytes inside the block envelope not consumed by the typed
    /// decoder. Unused for stroke blocks today but kept for symmetry with
    /// the other typed variants.
    pub extra_data: Vec<u8>,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Line {
    pub tool: u32,
    pub color: u32,
    pub thickness_scale: f64,
    pub starting_length: f32,
    pub points: Vec<Point>,
    pub timestamp: CrdtId,
    /// `None` on older firmware that didn't write the tag.
    pub move_id: Option<CrdtId>,
    /// Explicit RGBA color set in newer firmware (overrides `color` when present).
    pub color_rgba: Option<u32>,
    /// Trailing bytes inside the line-value subblock that this decoder
    /// didn't consume. Captured verbatim so re-encode produces byte-equal
    /// output across firmware versions we haven't fully decoded yet.
    /// Empty for the rmscene reference fixtures.
    pub extra_value_data: Vec<u8>,
}

/// A single sampled point along a stroke.
///
/// All fields are `f32` regardless of on-disk version. For v1 fixtures the
/// values are the raw 32-bit floats; for v2 fixtures they're the packed
/// integers widened to `f32` (lossless — v2 widths/speeds fit in u16 and
/// u16 → f32 is exact). Storing as `f32` is what lets us round-trip
/// v1 fixtures byte-for-byte; treating these as integers would quantize
/// the floats and the re-encoded bytes wouldn't match the originals.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Point {
    pub x: f32,
    pub y: f32,
    pub speed: f32,
    pub direction: f32,
    pub width: f32,
    pub pressure: f32,
}

impl SceneLineItemBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        // Shared SceneItemBlock framing (rmscene scene_stream.py:465).
        let parent_id = r.read_id(1)?;
        let item_id = r.read_id(2)?;
        let left_id = r.read_id(3)?;
        let right_id = r.read_id(4)?;
        let deleted_length = r.read_u32(5)?;

        // Tag 6 = value subblock. Absent when this stroke is tombstoned —
        // the entry still occupies a CRDT slot for ordering, but it has
        // no geometry.
        let line = if r.has_subblock(6) {
            // The line's point-encoding layout depends on the block-envelope
            // version: v1 (legacy, 24-byte points) vs v2 (current, 14-byte
            // points). Captured here before we descend into the subblock.
            let point_version = frame.current_version;
            let parsed = r.read_subblock(6, |sub| {
                let item_type = sub.stream.read_u8()?;
                if item_type != 0x03 {
                    return Err(Error::V6Format(format!(
                        "SceneLineItemBlock value subblock has item_type 0x{item_type:02X}, expected 0x03"
                    )));
                }
                let mut line = read_line(sub, point_version)?;
                // Capture any trailing bytes inside the line-value subblock —
                // newer firmware adds tags here (e.g. tilt fields seen in
                // v3.15+) that this decoder doesn't model yet. Preserving
                // them is what lets re-encode survive byte-for-byte across
                // firmware versions we haven't fully decoded.
                let remaining = sub.bytes_remaining();
                if remaining > 0 {
                    line.extra_value_data = sub.stream.read_bytes(remaining)?.to_vec();
                }
                Ok(line)
            })?;
            Some(parsed)
        } else {
            None
        };

        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            parent_id,
            item_id,
            left_id,
            right_id,
            deleted_length,
            line,
            raw_payload: Vec::new(),
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_id(1, self.parent_id);
        w.write_id(2, self.item_id);
        w.write_id(3, self.left_id);
        w.write_id(4, self.right_id);
        w.write_u32_tagged(5, self.deleted_length);

        if let Some(line) = &self.line {
            let point_version = self.current_version;
            w.write_subblock(6, |w| {
                w.write_raw_u8(0x03);
                write_line(line, w, point_version)?;
                // Restore any newer-firmware tags we captured but didn't
                // model. Empty for fixtures from rmscene's reference era;
                // populated for on-device files from current firmware.
                w.write_raw_slice(&line.extra_value_data);
                Ok(())
            })?;
        }
        Ok(())
    }
}

/// Read a Line from inside the value-subblock cursor. The leading item_type
/// byte has already been consumed by the caller.
fn read_line(r: &mut TaggedReader<'_>, point_version: u8) -> Result<Line> {
    let tool = r.read_u32(1)?;
    let color = r.read_u32(2)?;
    let thickness_scale = r.read_f64(3)?;
    let starting_length = r.read_f32(4)?;

    // Tag 5 = subblock holding tightly-packed Point records. No tagged
    // fields inside — just N × point_size bytes.
    let points = r.read_subblock(5, |sub| {
        let len = sub.bytes_remaining();
        let point_size = point_serialized_size(point_version)?;
        if len % point_size != 0 {
            return Err(Error::V6Format(format!(
                "point data size {len} is not a multiple of point_size {point_size}"
            )));
        }
        let n = len / point_size;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(read_point(&mut sub.stream, point_version)?);
        }
        Ok(out)
    })?;

    let timestamp = r.read_id(6)?;

    // Tags 7 (move_id) and 8 (color_rgba) are optional — added in newer
    // firmware. Peek before reading so we don't fault on older files.
    let move_id = if r.has_tag(7, TagType::Id) {
        Some(r.read_id(7)?)
    } else {
        None
    };

    let color_rgba = if r.has_tag(8, TagType::Byte4) {
        Some(r.read_u32(8)?)
    } else {
        None
    };

    Ok(Line {
        tool,
        color,
        thickness_scale,
        starting_length,
        points,
        timestamp,
        move_id,
        color_rgba,
        extra_value_data: Vec::new(),
    })
}

fn write_line(line: &Line, w: &mut TaggedWriter, point_version: u8) -> Result<()> {
    w.write_u32_tagged(1, line.tool);
    w.write_u32_tagged(2, line.color);
    w.write_f64_tagged(3, line.thickness_scale);
    w.write_f32_tagged(4, line.starting_length);
    w.write_subblock(5, |w| {
        for p in &line.points {
            write_point(p, w, point_version)?;
        }
        Ok(())
    })?;
    w.write_id(6, line.timestamp);
    if let Some(mid) = line.move_id {
        w.write_id(7, mid);
    }
    if let Some(rgba) = line.color_rgba {
        w.write_u32_tagged(8, rgba);
    }
    Ok(())
}

/// Byte size of one Point record at the given block-envelope version.
/// v1 (legacy, ≤ firmware 3.0): 6 × f32 = 24 bytes.
/// v2 (current): f32 x, f32 y, u16 speed, u16 width, u8 direction, u8 pressure = 14 bytes.
fn point_serialized_size(version: u8) -> Result<usize> {
    match version {
        1 => Ok(0x18),
        2 => Ok(0x0E),
        v => Err(Error::V6Format(format!("unknown point version {v}"))),
    }
}

fn read_point(s: &mut super::stream::Stream<'_>, version: u8) -> Result<Point> {
    let x = s.read_f32()?;
    let y = s.read_f32()?;
    let (speed, direction, width, pressure) = match version {
        1 => {
            // Legacy: every field is a raw 32-bit float. The values on
            // disk already encode the renderer's expected units (no
            // rescaling needed) — we keep them as-is so re-encode is
            // byte-identical. Rendering code that wants "ints" can apply
            // rmscene's classic scale factors itself.
            let speed = s.read_f32()?;
            let direction = s.read_f32()?;
            let width = s.read_f32()?;
            let pressure = s.read_f32()?;
            (speed, direction, width, pressure)
        }
        2 => {
            // Packed-integer layout. The widening to f32 is lossless
            // (u16 maxes at 65535, well inside f32's exact-integer range)
            // and lets a single Point type cover both versions.
            let speed = s.read_u16()? as f32;
            let width = s.read_u16()? as f32;
            let direction = s.read_u8()? as f32;
            let pressure = s.read_u8()? as f32;
            (speed, direction, width, pressure)
        }
        v => return Err(Error::V6Format(format!("unknown point version {v}"))),
    };
    Ok(Point {
        x,
        y,
        speed,
        direction,
        width,
        pressure,
    })
}

fn write_point(p: &Point, w: &mut TaggedWriter, version: u8) -> Result<()> {
    w.write_raw_f32(p.x);
    w.write_raw_f32(p.y);
    match version {
        1 => {
            // Inverse of read_point v1: raw f32s, no transform.
            w.write_raw_f32(p.speed);
            w.write_raw_f32(p.direction);
            w.write_raw_f32(p.width);
            w.write_raw_f32(p.pressure);
        }
        2 => {
            // v2 stores these as packed u16/u8. Round-trip safe when
            // the value originated from a v2 read (widening was
            // lossless). But out-of-range values from corrupted /
            // synthetic input would silently wrap to 0 here; clamp
            // and surface via the V6Format error path so callers
            // know we lost precision.
            w.write_raw_u16(clamp_u16_lossy(p.speed, "speed")?);
            w.write_raw_u16(clamp_u16_lossy(p.width, "width")?);
            w.write_raw_u8(clamp_u8_lossy(p.direction, "direction")?);
            w.write_raw_u8(clamp_u8_lossy(p.pressure, "pressure")?);
        }
        v => return Err(Error::V6Format(format!("unknown point version {v}"))),
    }
    Ok(())
}

/// Truncate an f32 to u16 with a range check. Returns V6Format error
/// if the value falls outside `[0, u16::MAX]` — this catches silent
/// wrap-around when writing corrupted / out-of-range stroke data.
fn clamp_u16_lossy(v: f32, field: &str) -> Result<u16> {
    if !(0.0..=(u16::MAX as f32)).contains(&v) {
        return Err(Error::V6Format(format!(
            "Point.{field}={v} out of range for u16 (0..={})",
            u16::MAX
        )));
    }
    Ok(v as u16)
}

fn clamp_u8_lossy(v: f32, field: &str) -> Result<u8> {
    if !(0.0..=(u8::MAX as f32)).contains(&v) {
        return Err(Error::V6Format(format!(
            "Point.{field}={v} out of range for u8 (0..={})",
            u8::MAX
        )));
    }
    Ok(v as u8)
}

// ---------- 0x02 TreeNodeBlock -------------------------------------------
//
// Carries a `Group` — the v6 scene's organizational primitive. A group has
// a node_id, a label, a visibility flag, and optionally an anchor: where
// the group's strokes are positioned on the page.
//
// A stroke (SceneLineItemBlock) whose `parent_id` matches a group's
// `node_id` should be rendered translated by that group's anchor. Without
// this, every stroke draws at its raw (x, y) coords — which is wrong:
// strokes are stored relative to their anchor's page position. (Skipping
// this is why my first stroke-only SVG render had everything piled on top
// of itself.)
//
// Wire format:
//   tag 1: node_id     CrdtId
//   tag 2: label       LwwValue<String>
//   tag 3: visible     LwwValue<bool>
//   tag 7: anchor_id   LwwValue<CrdtId>  (optional)
//   tag 8: anchor_type LwwValue<u8>      (optional)
//   tag 9: anchor_threshold LwwValue<f32> (optional)
//   tag 10: anchor_origin_x LwwValue<f32> (optional)
//
// All anchor fields are present together or all absent.

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Group {
    pub node_id: CrdtId,
    pub label: LwwValue<String>,
    pub visible: LwwValue<bool>,
    pub anchor: Option<GroupAnchor>,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GroupAnchor {
    pub id: LwwValue<CrdtId>,
    pub kind: LwwValue<u8>,
    pub threshold: LwwValue<f32>,
    pub origin_x: LwwValue<f32>,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TreeNodeBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub group: Group,
    pub extra_data: Vec<u8>,
}

impl TreeNodeBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let node_id = r.read_id(1)?;
        let label = r.read_lww_string(2)?;
        let visible = r.read_lww_bool(3)?;
        // Anchor block (tags 7–10) — only present when the group is
        // anchored to a paragraph. Free-floating groups omit them.
        let anchor = if r.bytes_remaining() > 0 && r.has_tag(7, TagType::Length4) {
            let id = r.read_lww_id(7)?;
            let kind = r.read_lww_byte(8)?;
            let threshold = r.read_lww_float(9)?;
            let origin_x = r.read_lww_float(10)?;
            Some(GroupAnchor {
                id,
                kind,
                threshold,
                origin_x,
            })
        } else {
            None
        };

        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            group: Group {
                node_id,
                label,
                visible,
                anchor,
            },
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        let g = &self.group;
        w.write_id(1, g.node_id);
        w.write_lww_string(2, &g.label)?;
        w.write_lww_bool(3, g.visible)?;
        if let Some(a) = &g.anchor {
            w.write_lww_id(7, a.id)?;
            w.write_lww_byte(8, a.kind)?;
            w.write_lww_float(9, a.threshold)?;
            w.write_lww_float(10, a.origin_x)?;
        }
        Ok(())
    }
}

// ---------- 0x04 SceneGroupItemBlock -------------------------------------
//
// Places a group as a child of another group in the scene tree. Uses the
// shared SceneItemBlock framing; the value subblock holds a single CrdtId
// at tag 2 — the child group's node_id.
//
//   outer parent_id (tag 1): parent group's node_id
//   value subblock (tag 6) + ITEM_TYPE 0x02:
//     tag 2: child group's node_id
//
// A child group can have its own anchor; transforms compose as the tree
// is walked downward at render time.

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SceneGroupItemBlock {
    pub min_version: u8,
    pub current_version: u8,
    pub parent_id: CrdtId,
    pub item_id: CrdtId,
    pub left_id: CrdtId,
    pub right_id: CrdtId,
    pub deleted_length: u32,
    /// `None` when the item is tombstoned. When `Some`, names the child
    /// group node this item places under `parent_id`.
    pub child_id: Option<CrdtId>,
    /// Trailing bytes inside the value subblock we didn't decode — kept
    /// for byte-equal round-trip across firmware versions.
    pub extra_value_data: Vec<u8>,
    pub extra_data: Vec<u8>,
}

impl SceneGroupItemBlock {
    fn from_stream(r: &mut TaggedReader<'_>, frame: &BlockFrame) -> Result<Self> {
        let parent_id = r.read_id(1)?;
        let item_id = r.read_id(2)?;
        let left_id = r.read_id(3)?;
        let right_id = r.read_id(4)?;
        let deleted_length = r.read_u32(5)?;

        let (child_id, extra_value_data) = if r.has_subblock(6) {
            r.read_subblock(6, |sub| {
                let item_type = sub.stream.read_u8()?;
                if item_type != 0x02 {
                    return Err(Error::V6Format(format!(
                        "SceneGroupItemBlock value subblock has item_type 0x{item_type:02X}, expected 0x02"
                    )));
                }
                let id = sub.read_id(2)?;
                let remaining = sub.bytes_remaining();
                let extra = if remaining > 0 {
                    sub.stream.read_bytes(remaining)?.to_vec()
                } else {
                    Vec::new()
                };
                Ok((Some(id), extra))
            })?
        } else {
            (None, Vec::new())
        };

        Ok(Self {
            min_version: frame.min_version,
            current_version: frame.current_version,
            parent_id,
            item_id,
            left_id,
            right_id,
            deleted_length,
            child_id,
            extra_value_data,
            extra_data: Vec::new(),
        })
    }

    fn write_payload(&self, w: &mut TaggedWriter) -> Result<()> {
        w.write_id(1, self.parent_id);
        w.write_id(2, self.item_id);
        w.write_id(3, self.left_id);
        w.write_id(4, self.right_id);
        w.write_u32_tagged(5, self.deleted_length);
        if let Some(child) = self.child_id {
            w.write_subblock(6, |w| {
                w.write_raw_u8(0x02);
                w.write_id(2, child);
                w.write_raw_slice(&self.extra_value_data);
                Ok(())
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v6::HEADER_V6;

    #[test]
    fn rejects_bad_header() {
        let bytes = b"not a remarkable file";
        let mut r = TaggedReader::new(bytes);
        assert!(r.read_header().is_err());
    }

    #[test]
    fn accepts_v6_header() {
        let mut r = TaggedReader::new(HEADER_V6);
        r.read_header().unwrap();
        assert!(r.is_eof());
    }
}
