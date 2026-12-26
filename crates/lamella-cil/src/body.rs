//! Method bodies: the II.25.4 header, the instruction stream, and the
//! exception-handling clauses, decoded together.

use crate::codec::{self, DecodeError, EncodeError};
use crate::instruction::Instruction;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;
use lamella_token::Token;

const FORMAT_MASK: u8 = 0x3;
const TINY_FORMAT: u8 = 0x2;
const FAT_FORMAT: u8 = 0x3;
const FAT_HEADER_LEN: usize = 12;
const FLAG_MORE_SECTS: u16 = 0x8;
const FLAG_INIT_LOCALS: u16 = 0x10;

const SECT_EH_TABLE: u8 = 0x1;
const SECT_FAT_FORMAT: u8 = 0x40;
const SECT_MORE_SECTS: u8 = 0x80;

const CLAUSE_FILTER: u32 = 0x1;
const CLAUSE_FINALLY: u32 = 0x2;
const CLAUSE_FAULT: u32 = 0x4;

/// A decoded method body: the header values, the instruction list, and the
/// exception-handling clauses (ECMA-335 1st ed, II.24.4).
///
/// The local-variable signature is kept as its StandAloneSig [`Token`]
/// ([`MethodBodyImage::local_var_sig`]); resolving it to a signature is
/// `lamella-metadata`'s job.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodBodyImage {
    /// The maximum depth of the evaluation stack (II.24.4.3); 8 for a tiny body.
    pub max_stack: u16,
    /// Whether the runtime must zero the locals on entry (`CorILMethod_InitLocals`).
    pub init_locals: bool,
    /// The StandAloneSig token describing the local variables, or `None` when the
    /// method declares no locals (a token of 0).
    pub local_var_sig: Option<Token>,
    /// The decoded instruction stream.
    pub code: Box<[Instruction]>,
    /// The exception-handling clauses, in file order.
    pub handlers: Box<[EhClause]>,
}

/// One exception-handling clause: a protected (try) region, a handler region, and
/// what the handler is (II.24.4.6). Regions are half-open instruction-index
/// ranges, resolved from the clause's byte offsets at decode time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EhClause {
    /// The protected region the handler guards.
    pub try_range: InstructionRange,
    /// The handler's own region.
    pub handler_range: InstructionRange,
    /// What kind of handler this is, and any type or filter it carries.
    pub kind: EhKind,
}

/// What an [`EhClause`] does (II.24.4.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EhKind {
    /// A typed `catch`, carrying the caught type's metadata token.
    Catch(Token),
    /// A filtered handler; the filter code begins at this instruction index.
    Filter {
        /// The instruction index where the filter expression starts.
        filter_start: u32,
    },
    /// A `finally` handler, run on both normal exit and exception.
    Finally,
    /// A `fault` handler, run only when an exception leaves the try region.
    Fault,
}

/// A half-open `[start, end)` range of instruction indices. `end` may equal the
/// instruction count, denoting a region that runs to the end of the method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionRange {
    /// The first instruction in the range.
    pub start: u32,
    /// One past the last instruction in the range.
    pub end: u32,
}

/// Why a method body could not be read or written. Reported instead of panicking.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyError {
    /// The bytes ended before a complete header, code, or section was available.
    UnexpectedEnd,
    /// The header's format bits were neither tiny nor fat (II.24.4.1).
    BadHeaderFormat {
        /// The first header byte whose low bits named no format.
        first_byte: u8,
    },
    /// A data section was not a supported exception-handling table (II.24.4.5).
    UnsupportedSection {
        /// The section's kind byte.
        kind: u8,
    },
    /// A section's declared size was not a whole number of clauses.
    BadSectionSize {
        /// The declared data size, including the 4-byte section header.
        data_size: u32,
    },
    /// A clause's flags named no known handler kind (II.24.4.6).
    BadClauseKind {
        /// The unrecognised clause flags.
        flags: u32,
    },
    /// A try, handler, or filter region did not align to an instruction boundary.
    RegionNotAtBoundary {
        /// The byte offset that did not begin (or end) an instruction.
        offset: u32,
    },
    /// A region named an instruction index outside the method (on the way out).
    RegionIndexOutOfRange {
        /// The offending instruction index.
        index: u32,
    },
    /// The encoded body or an exception section would exceed its size field.
    TooLarge,
    /// Decoding the instruction stream failed.
    Code(DecodeError),
    /// Encoding the instruction stream failed.
    Encode(EncodeError),
}

impl From<DecodeError> for BodyError {
    fn from(error: DecodeError) -> BodyError {
        BodyError::Code(error)
    }
}

impl From<EncodeError> for BodyError {
    fn from(error: EncodeError) -> BodyError {
        BodyError::Encode(error)
    }
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BodyError::UnexpectedEnd => f.write_str("method body ended unexpectedly"),
            BodyError::BadHeaderFormat { first_byte } => {
                write!(
                    f,
                    "method header byte 0x{first_byte:02X} is neither tiny nor fat"
                )
            }
            BodyError::UnsupportedSection { kind } => {
                write!(f, "unsupported method data section kind 0x{kind:02X}")
            }
            BodyError::BadSectionSize { data_size } => {
                write!(
                    f,
                    "exception section size {data_size} is not a whole number of clauses"
                )
            }
            BodyError::BadClauseKind { flags } => {
                write!(
                    f,
                    "exception clause flags 0x{flags:X} name no known handler kind"
                )
            }
            BodyError::RegionNotAtBoundary { offset } => {
                write!(
                    f,
                    "exception region offset {offset} is not an instruction boundary"
                )
            }
            BodyError::RegionIndexOutOfRange { index } => {
                write!(
                    f,
                    "exception region instruction index {index} is out of range"
                )
            }
            BodyError::TooLarge => f.write_str("method body exceeds its size field"),
            BodyError::Code(error) => write!(f, "method code: {error}"),
            BodyError::Encode(error) => write!(f, "method code: {error}"),
        }
    }
}

/// Reads a complete method body (header, CIL, and any exception section) into a
/// [`MethodBodyImage`].
///
/// # Errors
/// Returns a [`BodyError`] for a truncated or malformed header, code, or
/// exception section.
pub fn read_method_body(bytes: &[u8]) -> Result<MethodBodyImage, BodyError> {
    read_method_body_sized(bytes).map(|(body, _)| body)
}

/// Like [`read_method_body`], but also returns the body's total byte length (header + CIL + any
/// exception section). A caller can use the length to slice the exact raw body region out of an
/// assembly -- e.g. to store the raw bytes and re-decode the body lazily on first use.
///
/// # Errors
/// Returns a [`BodyError`] for a truncated or malformed header, code, or exception section.
pub fn read_method_body_sized(bytes: &[u8]) -> Result<(MethodBodyImage, usize), BodyError> {
    let first = *bytes.first().ok_or(BodyError::UnexpectedEnd)?;
    let (header_len, max_stack, init_locals, local_var_sig, code_size, more_sections) =
        match first & FORMAT_MASK {
            TINY_FORMAT => (1usize, 8u16, false, None, (first >> 2) as usize, false),
            FAT_FORMAT => read_fat_header(bytes)?,
            _ => return Err(BodyError::BadHeaderFormat { first_byte: first }),
        };

    let code_bytes = bytes
        .get(header_len..header_len.saturating_add(code_size))
        .ok_or(BodyError::UnexpectedEnd)?;
    let (code, offsets) = codec::decode_with_offsets(code_bytes)?;

    let (handlers, total_len) = if more_sections {
        let section_start = round_up_to_4(header_len.saturating_add(code_size));
        read_sections(bytes, section_start, &|clause| {
            resolve_clause(clause, &offsets, code_size as u32)
        })?
    } else {
        (Vec::new(), header_len.saturating_add(code_size))
    };

    Ok((
        MethodBodyImage {
            max_stack,
            init_locals,
            local_var_sig,
            code: code.into_boxed_slice(),
            handlers: handlers.into_boxed_slice(),
        },
        total_len,
    ))
}

/// A raw method body's layout, read WITHOUT decoding its instruction stream: where the code
/// bytes sit, and the exception-handling clauses in BYTE-OFFSET form -- each region and
/// `filter_start` holds CIL byte offsets exactly as the file encodes them, NOT the
/// instruction-index form [`read_method_body`] produces.
///
/// This is the `code_loading = in_place` load shape: the code region stays where it is (a flash
/// slice) and is decoded one instruction per step ([`crate::codec::decode_at`]), and the
/// byte-form clauses compare directly against a byte instruction pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyLayout {
    /// Where the instruction bytes begin, relative to the body's first byte.
    pub code_offset: usize,
    /// The instruction bytes' length.
    pub code_len: usize,
    /// The exception-handling clauses with byte-offset regions, in file order.
    pub handlers: Vec<EhClause>,
}

/// Reads a method body's [`BodyLayout`] -- the header and any exception section, but never the
/// instruction stream itself. Region boundaries cannot be validated against instruction starts
/// here (that requires the very decode this avoids); the image is trusted as any
/// execute-in-place code trusts its flash.
///
/// # Errors
/// Returns a [`BodyError`] for a truncated or malformed header or exception section.
pub fn read_body_layout(bytes: &[u8]) -> Result<BodyLayout, BodyError> {
    let first = *bytes.first().ok_or(BodyError::UnexpectedEnd)?;
    let (header_len, _, _, _, code_size, more_sections) = match first & FORMAT_MASK {
        TINY_FORMAT => (1usize, 8u16, false, None, (first >> 2) as usize, false),
        FAT_FORMAT => read_fat_header(bytes)?,
        _ => return Err(BodyError::BadHeaderFormat { first_byte: first }),
    };
    if bytes
        .get(header_len..header_len.saturating_add(code_size))
        .is_none()
    {
        return Err(BodyError::UnexpectedEnd);
    }
    let handlers = if more_sections {
        let section_start = round_up_to_4(header_len.saturating_add(code_size));
        read_sections(bytes, section_start, &byte_clause)?.0
    } else {
        Vec::new()
    };
    Ok(BodyLayout {
        code_offset: header_len,
        code_len: code_size,
        handlers,
    })
}

/// Where a method body names the type of each typed `catch` clause (ECMA-335 6th ed II.24.4.6): the offset of the token's four
/// bytes, from the body's first byte, and the token.
///
/// It is for a copy of a generic method's body, `catch (Problem<T>)`: no instruction names that type.
///
/// # Errors
/// As [`read_body_layout`]'s.
pub fn caught_types(bytes: &[u8]) -> Result<Vec<(usize, Token)>, BodyError> {
    let first = *bytes.first().ok_or(BodyError::UnexpectedEnd)?;
    let mut found = Vec::new();
    // A body with a tiny header has no sections (II.25.4.2).
    if first & FORMAT_MASK == FAT_FORMAT {
        let (header_len, _, _, _, code_size, more_sections) = read_fat_header(bytes)?;
        if more_sections {
            let places = RefCell::new(&mut found);
            read_sections(bytes, round_up_to_4(header_len.saturating_add(code_size)), &|clause| {
                let last_at = clause.last_at;
                let clause = byte_clause(clause)?;
                if let EhKind::Catch(token) = clause.kind {
                    places.borrow_mut().push((last_at, token));
                }
                Ok(clause)
            })?;
        }
    }
    Ok(found)
}

type FatHeader = (usize, u16, bool, Option<Token>, usize, bool);

fn read_fat_header(bytes: &[u8]) -> Result<FatHeader, BodyError> {
    let header = bytes
        .get(..FAT_HEADER_LEN)
        .ok_or(BodyError::UnexpectedEnd)?;
    let flags_and_size = u16::from_le_bytes([header[0], header[1]]);
    let flags = flags_and_size & 0x0FFF;
    let max_stack = u16::from_le_bytes([header[2], header[3]]);
    let code_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let sig = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    Ok((
        FAT_HEADER_LEN,
        max_stack,
        flags & FLAG_INIT_LOCALS != 0,
        (sig != 0).then_some(Token(sig)),
        code_size,
        flags & FLAG_MORE_SECTS != 0,
    ))
}

fn read_sections(
    bytes: &[u8],
    mut pos: usize,
    make_clause: &dyn Fn(RawClause) -> Result<EhClause, BodyError>,
) -> Result<(Vec<EhClause>, usize), BodyError> {
    let mut handlers = Vec::new();
    loop {
        let kind = *bytes.get(pos).ok_or(BodyError::UnexpectedEnd)?;
        if kind & SECT_EH_TABLE == 0 {
            return Err(BodyError::UnsupportedSection { kind });
        }
        let fat = kind & SECT_FAT_FORMAT != 0;
        let (data_size, clause_len) = if fat {
            let head = bytes.get(pos..pos + 4).ok_or(BodyError::UnexpectedEnd)?;
            (
                u32::from_le_bytes([head[1], head[2], head[3], 0]) as usize,
                24usize,
            )
        } else {
            (
                *bytes.get(pos + 1).ok_or(BodyError::UnexpectedEnd)? as usize,
                12usize,
            )
        };
        if data_size < 4 || (data_size - 4) % clause_len != 0 {
            return Err(BodyError::BadSectionSize {
                data_size: data_size as u32,
            });
        }
        let count = (data_size - 4) / clause_len;
        let clauses = bytes
            .get(pos + 4..pos + 4 + count * clause_len)
            .ok_or(BodyError::UnexpectedEnd)?;
        for (index, clause) in clauses.chunks_exact(clause_len).enumerate() {
            // The last four bytes of a clause, in either form.
            let last_at = pos + 4 + (index + 1) * clause_len - 4;
            handlers.push(make_clause(read_raw_clause(clause, fat, last_at))?);
        }
        let section_end = pos + data_size;
        if kind & SECT_MORE_SECTS == 0 {
            return Ok((handlers, section_end));
        }
        pos = round_up_to_4(section_end);
    }
}

/// One clause exactly as the file encodes it (II.24.4.6): byte offsets and lengths, with `last`
/// the class token or filter offset depending on `flags`.
struct RawClause {
    flags: u32,
    try_offset: u32,
    try_len: u32,
    handler_offset: u32,
    handler_len: u32,
    last: u32,
    /// Where `last` stands, from the body's first byte.
    last_at: usize,
}

fn read_raw_clause(clause: &[u8], fat: bool, last_at: usize) -> RawClause {
    let (flags, try_offset, try_len, handler_offset, handler_len, last) = if fat {
        (
            le32(clause, 0),
            le32(clause, 4),
            le32(clause, 8),
            le32(clause, 12),
            le32(clause, 16),
            le32(clause, 20),
        )
    } else {
        (
            le16(clause, 0),
            le16(clause, 2),
            clause[4] as u32,
            le16(clause, 5),
            clause[7] as u32,
            le32(clause, 8),
        )
    };
    RawClause {
        flags,
        try_offset,
        try_len,
        handler_offset,
        handler_len,
        last,
        last_at,
    }
}

/// Classifies a raw clause's kind from its flags, mapping the `last` field through `filter` for
/// a filter clause (the two resolutions differ: index form maps it to an instruction index, byte
/// form keeps the offset).
fn clause_kind(
    clause: &RawClause,
    filter: &dyn Fn(u32) -> Result<u32, BodyError>,
) -> Result<EhKind, BodyError> {
    if clause.flags & CLAUSE_FILTER != 0 {
        Ok(EhKind::Filter {
            filter_start: filter(clause.last)?,
        })
    } else if clause.flags & CLAUSE_FINALLY != 0 {
        Ok(EhKind::Finally)
    } else if clause.flags & CLAUSE_FAULT != 0 {
        Ok(EhKind::Fault)
    } else if clause.flags == 0 {
        Ok(EhKind::Catch(Token(clause.last)))
    } else {
        Err(BodyError::BadClauseKind {
            flags: clause.flags,
        })
    }
}

/// Resolves a raw clause's byte regions to instruction-index regions (the [`read_method_body`]
/// form, matched to its decoded instruction list).
fn resolve_clause(clause: RawClause, offsets: &[u32], code_size: u32) -> Result<EhClause, BodyError> {
    let try_range = resolve_region(offsets, code_size, clause.try_offset, clause.try_len)?;
    let handler_range =
        resolve_region(offsets, code_size, clause.handler_offset, clause.handler_len)?;
    let kind = clause_kind(&clause, &|last| resolve_offset(offsets, code_size, last))?;
    Ok(EhClause {
        try_range,
        handler_range,
        kind,
    })
}

/// Keeps a raw clause's regions in byte-offset form (the [`read_body_layout`] form, matched to a
/// byte instruction pointer).
fn byte_clause(clause: RawClause) -> Result<EhClause, BodyError> {
    let byte_region = |offset: u32, length: u32| -> Result<InstructionRange, BodyError> {
        let end = offset
            .checked_add(length)
            .ok_or(BodyError::RegionNotAtBoundary { offset })?;
        Ok(InstructionRange { start: offset, end })
    };
    let try_range = byte_region(clause.try_offset, clause.try_len)?;
    let handler_range = byte_region(clause.handler_offset, clause.handler_len)?;
    let kind = clause_kind(&clause, &|offset| Ok(offset))?;
    Ok(EhClause {
        try_range,
        handler_range,
        kind,
    })
}

/// Writes a method body back to bytes: a tiny header when the body is eligible,
/// otherwise a fat header, and a fat exception section when there are handlers.
///
/// # Errors
/// Returns a [`BodyError`] if the instruction stream cannot be encoded or a
/// region names an instruction index that does not exist.
pub fn write_method_body(body: &MethodBodyImage) -> Result<Vec<u8>, BodyError> {
    let (code, offsets) = codec::encode_with_offsets(&body.code)?;
    let mut out = Vec::new();

    let tiny = body.handlers.is_empty()
        && body.local_var_sig.is_none()
        && !body.init_locals
        && body.max_stack <= 8
        && code.len() < 64;

    if tiny {
        out.push(((code.len() as u8) << 2) | TINY_FORMAT);
        out.extend_from_slice(&code);
        return Ok(out);
    }

    let mut flags = FAT_FORMAT as u16;
    if body.init_locals {
        flags |= FLAG_INIT_LOCALS;
    }
    if !body.handlers.is_empty() {
        flags |= FLAG_MORE_SECTS;
    }
    out.extend_from_slice(&(flags | ((FAT_HEADER_LEN as u16 / 4) << 12)).to_le_bytes());
    out.extend_from_slice(&body.max_stack.to_le_bytes());
    out.extend_from_slice(&(code.len() as u32).to_le_bytes());
    out.extend_from_slice(&body.local_var_sig.map_or(0, |token| token.0).to_le_bytes());
    out.extend_from_slice(&code);

    if !body.handlers.is_empty() {
        write_eh_section(&mut out, &body.handlers, &offsets)?;
    }
    Ok(out)
}

fn write_eh_section(
    out: &mut Vec<u8>,
    handlers: &[EhClause],
    offsets: &[u32],
) -> Result<(), BodyError> {
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let data_size = handlers
        .len()
        .checked_mul(24)
        .and_then(|clauses| clauses.checked_add(4))
        .filter(|size| *size <= 0x00FF_FFFF)
        .ok_or(BodyError::TooLarge)? as u32;
    out.push(SECT_EH_TABLE | SECT_FAT_FORMAT);
    out.extend_from_slice(&data_size.to_le_bytes()[..3]);
    for clause in handlers {
        let (flags, last) = match clause.kind {
            EhKind::Catch(token) => (0u32, token.0),
            EhKind::Filter { filter_start } => (CLAUSE_FILTER, offset_of(offsets, filter_start)?),
            EhKind::Finally => (CLAUSE_FINALLY, 0),
            EhKind::Fault => (CLAUSE_FAULT, 0),
        };
        let (try_offset, try_len) = region_bytes(offsets, clause.try_range)?;
        let (handler_offset, handler_len) = region_bytes(offsets, clause.handler_range)?;
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&try_offset.to_le_bytes());
        out.extend_from_slice(&try_len.to_le_bytes());
        out.extend_from_slice(&handler_offset.to_le_bytes());
        out.extend_from_slice(&handler_len.to_le_bytes());
        out.extend_from_slice(&last.to_le_bytes());
    }
    Ok(())
}

/// Maps a clause's `[offset, offset + length)` byte region to an instruction-index
/// range, allowing the end to be the end of the code.
fn resolve_region(
    offsets: &[u32],
    code_size: u32,
    offset: u32,
    length: u32,
) -> Result<InstructionRange, BodyError> {
    let end = offset
        .checked_add(length)
        .ok_or(BodyError::RegionNotAtBoundary { offset })?;
    Ok(InstructionRange {
        start: resolve_offset(offsets, code_size, offset)?,
        end: resolve_offset(offsets, code_size, end)?,
    })
}

/// Maps a byte offset to the index of the instruction that begins there, treating
/// the code size as the index one past the last instruction.
fn resolve_offset(offsets: &[u32], code_size: u32, offset: u32) -> Result<u32, BodyError> {
    if offset == code_size {
        return Ok(offsets.len() as u32);
    }
    offsets
        .binary_search(&offset)
        .map(|index| index as u32)
        .map_err(|_| BodyError::RegionNotAtBoundary { offset })
}

/// The byte offset of the instruction at `index`, where `index` may be the
/// instruction count (the end of the code). `offsets` has one entry per
/// instruction plus a final total, as [`codec::encode_with_offsets`] returns.
fn offset_of(offsets: &[u32], index: u32) -> Result<u32, BodyError> {
    offsets
        .get(index as usize)
        .copied()
        .ok_or(BodyError::RegionIndexOutOfRange { index })
}

fn region_bytes(offsets: &[u32], range: InstructionRange) -> Result<(u32, u32), BodyError> {
    let start = offset_of(offsets, range.start)?;
    let end = offset_of(offsets, range.end)?;
    Ok((start, end.saturating_sub(start)))
}

fn round_up_to_4(value: usize) -> usize {
    value.wrapping_add(3) & !3
}

fn le16(bytes: &[u8], at: usize) -> u32 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]) as u32
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction::{Instruction, Operand};
    use crate::opcode::Opcode;
    use alloc::vec;

    fn body(code: Vec<Instruction>, handlers: Vec<EhClause>) -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 8,
            init_locals: false,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: handlers.into_boxed_slice(),
        }
    }

    fn round_trip(image: &MethodBodyImage) {
        let bytes = write_method_body(image).expect("write");
        let read = read_method_body(&bytes).expect("read");
        assert_eq!(&read, image, "structure round-trip");
        assert_eq!(
            write_method_body(&read).expect("rewrite"),
            bytes,
            "byte round-trip"
        );
        let (sized, len) = read_method_body_sized(&bytes).expect("sized read");
        assert_eq!(&sized, image, "sized structure round-trip");
        assert_eq!(len, bytes.len(), "exact body length");
    }

    #[test]
    fn tiny_header_for_two_plus_two() {
        let image = body(
            vec![
                Instruction::simple(Opcode::LdcI42),
                Instruction::simple(Opcode::LdcI42),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ],
            vec![],
        );
        let bytes = write_method_body(&image).unwrap();
        assert_eq!(bytes[0], (4 << 2) | 0x2);
        assert_eq!(bytes.len(), 5);
        round_trip(&image);
    }

    #[test]
    fn fat_header_when_locals_are_present() {
        let image = MethodBodyImage {
            max_stack: 3,
            init_locals: true,
            local_var_sig: Some(Token::new(0x11, 1)),
            code: vec![Instruction::simple(Opcode::Ret)].into_boxed_slice(),
            handlers: Box::new([]),
        };
        let bytes = write_method_body(&image).unwrap();
        assert_eq!(bytes[0] & FORMAT_MASK, FAT_FORMAT);
        round_trip(&image);
    }

    #[test]
    fn fat_header_when_the_code_is_large() {
        let mut code: Vec<Instruction> =
            (0..80).map(|_| Instruction::simple(Opcode::Nop)).collect();
        code.push(Instruction::simple(Opcode::Ret));
        let image = body(code, vec![]);
        let bytes = write_method_body(&image).unwrap();
        assert_eq!(bytes[0] & FORMAT_MASK, FAT_FORMAT);
        round_trip(&image);
    }

    #[test]
    fn round_trips_a_typed_catch() {
        let code = vec![
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Ret),
        ];
        let handlers = vec![EhClause {
            try_range: InstructionRange { start: 0, end: 2 },
            handler_range: InstructionRange { start: 2, end: 4 },
            kind: EhKind::Catch(Token::new(0x01, 5)),
        }];
        round_trip(&body(code, handlers));
    }

    #[test]
    fn round_trips_finally_and_filter() {
        let code: Vec<Instruction> = (0..6).map(|_| Instruction::simple(Opcode::Nop)).collect();
        let handlers = vec![
            EhClause {
                try_range: InstructionRange { start: 0, end: 2 },
                handler_range: InstructionRange { start: 2, end: 4 },
                kind: EhKind::Finally,
            },
            EhClause {
                try_range: InstructionRange { start: 0, end: 2 },
                handler_range: InstructionRange { start: 4, end: 6 },
                kind: EhKind::Filter { filter_start: 3 },
            },
        ];
        round_trip(&body(code, handlers));
    }

    #[test]
    fn a_region_to_the_end_of_the_method_round_trips() {
        let code: Vec<Instruction> = (0..4).map(|_| Instruction::simple(Opcode::Nop)).collect();
        let handlers = vec![EhClause {
            try_range: InstructionRange { start: 0, end: 2 },
            handler_range: InstructionRange { start: 2, end: 4 },
            kind: EhKind::Fault,
        }];
        round_trip(&body(code, handlers));
    }

    /// The byte-form layout must agree with the index-form image: the code region decodes to the
    /// same instructions, and each byte-form clause maps to its index-form clause through the
    /// instruction offsets table.
    fn layout_matches_image(image: &MethodBodyImage) {
        let bytes = write_method_body(image).expect("write");
        let layout = read_body_layout(&bytes).expect("layout");
        let code = &bytes[layout.code_offset..layout.code_offset + layout.code_len];
        let (decoded, offsets) = codec::decode_with_offsets(code).expect("decode code region");
        assert_eq!(decoded.as_slice(), image.code.as_ref(), "code region");
        let byte_of = |index: u32| {
            if index as usize == offsets.len() {
                layout.code_len as u32
            } else {
                offsets[index as usize]
            }
        };
        assert_eq!(layout.handlers.len(), image.handlers.len(), "clause count");
        for (byte_form, index_form) in layout.handlers.iter().zip(image.handlers.iter()) {
            assert_eq!(byte_form.try_range.start, byte_of(index_form.try_range.start));
            assert_eq!(byte_form.try_range.end, byte_of(index_form.try_range.end));
            assert_eq!(
                byte_form.handler_range.start,
                byte_of(index_form.handler_range.start)
            );
            assert_eq!(
                byte_form.handler_range.end,
                byte_of(index_form.handler_range.end)
            );
            match (&byte_form.kind, &index_form.kind) {
                (
                    EhKind::Filter { filter_start: byte },
                    EhKind::Filter { filter_start: index },
                ) => {
                    assert_eq!(*byte, byte_of(*index), "filter start");
                }
                (byte_kind, index_kind) => assert_eq!(byte_kind, index_kind, "clause kind"),
            }
        }
    }

    #[test]
    fn layout_reads_byte_form_clauses_without_decoding() {
        let code = vec![
            Instruction::new(Opcode::LdcI4, Operand::Int32(7)),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Nop),
            Instruction::simple(Opcode::Ret),
        ];
        let handlers = vec![
            EhClause {
                try_range: InstructionRange { start: 0, end: 2 },
                handler_range: InstructionRange { start: 2, end: 4 },
                kind: EhKind::Catch(Token::new(0x01, 5)),
            },
            EhClause {
                try_range: InstructionRange { start: 0, end: 2 },
                handler_range: InstructionRange { start: 5, end: 6 },
                kind: EhKind::Filter { filter_start: 4 },
            },
        ];
        layout_matches_image(&body(code, handlers));
    }

    #[test]
    fn layout_of_a_tiny_body_is_its_code_alone() {
        let image = body(
            vec![
                Instruction::simple(Opcode::LdcI42),
                Instruction::simple(Opcode::Ret),
            ],
            vec![],
        );
        let bytes = write_method_body(&image).unwrap();
        let layout = read_body_layout(&bytes).expect("layout");
        assert_eq!(layout.code_offset, 1, "tiny header is one byte");
        assert_eq!(layout.code_len, bytes.len() - 1);
        assert!(layout.handlers.is_empty());
        layout_matches_image(&image);
    }

    #[test]
    fn empty_input_is_an_error_not_a_panic() {
        assert_eq!(read_method_body(&[]), Err(BodyError::UnexpectedEnd));
        assert_eq!(read_body_layout(&[]), Err(BodyError::UnexpectedEnd));
    }

    #[test]
    fn a_truncated_fat_header_is_an_error() {
        assert_eq!(
            read_method_body(&[0x03, 0x30, 0x01]),
            Err(BodyError::UnexpectedEnd)
        );
    }

    #[test]
    fn a_tiny_header_promising_too_much_code_is_an_error() {
        assert_eq!(
            read_method_body(&[(4 << 2) | 0x2]),
            Err(BodyError::UnexpectedEnd)
        );
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut state = 0x0123_4567_89AB_CDEFu64;
        let mut buffer = Vec::new();
        for _ in 0..20_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (state >> 56) as usize % 48;
            buffer.clear();
            for _ in 0..len {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                buffer.push((state >> 56) as u8);
            }
            let _ = read_method_body(&buffer);
        }
    }
}
