//! Coded indices (ECMA-335 1st ed, II.24.2.6).

use crate::tables::{TablesHeader, table};
use lamella_token::Token;

/// A tag value that does not name a real table (an unused coded-index tag).
const NONE: u8 = 0xFF;

/// One of the coded-index kinds (II.24.2.6). Each names the tables it can point
/// into (indexed by tag) and therefore how many tag bits it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodedIndex {
    /// `TypeDefOrRef`: TypeDef, TypeRef, TypeSpec.
    TypeDefOrRef,
    /// `HasConstant`: Field, Param, Property.
    HasConstant,
    /// `HasCustomAttribute`: many tables.
    HasCustomAttribute,
    /// `HasCustomDebugInformation`: the HasCustomAttribute set plus generics + the
    /// Portable PDB tables (used by the `CustomDebugInformation` PDB table).
    HasCustomDebugInformation,
    /// `HasFieldMarshal`: Field, Param.
    HasFieldMarshal,
    /// `HasDeclSecurity`: TypeDef, MethodDef, Assembly.
    HasDeclSecurity,
    /// `MemberRefParent`: TypeDef, TypeRef, ModuleRef, MethodDef, TypeSpec.
    MemberRefParent,
    /// `HasSemantics`: Event, Property.
    HasSemantics,
    /// `MethodDefOrRef`: MethodDef, MemberRef.
    MethodDefOrRef,
    /// `MemberForwarded`: Field, MethodDef.
    MemberForwarded,
    /// `Implementation`: File, AssemblyRef, ExportedType.
    Implementation,
    /// `CustomAttributeType`: MethodDef, MemberRef (tags 2 and 3); a 5-entry tag set
    /// (tags 0, 1, 4 unused) so it encodes with 3 tag bits (II.24.2.6).
    CustomAttributeType,
    /// `ResolutionScope`: Module, ModuleRef, AssemblyRef, TypeRef.
    ResolutionScope,
    /// `TypeOrMethodDef`: TypeDef, MethodDef (the owner of a generic parameter).
    TypeOrMethodDef,
}

impl CodedIndex {
    /// Every kind, each at the place that its number names (`kind as usize`).
    pub(crate) const ALL: [CodedIndex; 14] = [
        CodedIndex::TypeDefOrRef,
        CodedIndex::HasConstant,
        CodedIndex::HasCustomAttribute,
        CodedIndex::HasCustomDebugInformation,
        CodedIndex::HasFieldMarshal,
        CodedIndex::HasDeclSecurity,
        CodedIndex::MemberRefParent,
        CodedIndex::HasSemantics,
        CodedIndex::MethodDefOrRef,
        CodedIndex::MemberForwarded,
        CodedIndex::Implementation,
        CodedIndex::CustomAttributeType,
        CodedIndex::ResolutionScope,
        CodedIndex::TypeOrMethodDef,
    ];

    /// The tables this coded index selects, indexed by tag value. `NONE` marks an
    /// unused tag.
    fn variants(self) -> &'static [u8] {
        match self {
            CodedIndex::TypeDefOrRef => &[table::TYPE_DEF, table::TYPE_REF, table::TYPE_SPEC],
            CodedIndex::HasConstant => &[table::FIELD, table::PARAM, table::PROPERTY],
            CodedIndex::HasCustomAttribute => &[
                table::METHOD_DEF,
                table::FIELD,
                table::TYPE_REF,
                table::TYPE_DEF,
                table::PARAM,
                table::INTERFACE_IMPL,
                table::MEMBER_REF,
                table::MODULE,
                table::DECL_SECURITY,
                table::PROPERTY,
                table::EVENT,
                table::STAND_ALONE_SIG,
                table::MODULE_REF,
                table::TYPE_SPEC,
                table::ASSEMBLY,
                table::ASSEMBLY_REF,
                table::FILE,
                table::EXPORTED_TYPE,
                table::MANIFEST_RESOURCE,
                table::GENERIC_PARAM,
                table::GENERIC_PARAM_CONSTRAINT,
                table::METHOD_SPEC,
            ],
            CodedIndex::HasCustomDebugInformation => &[
                table::METHOD_DEF,
                table::FIELD,
                table::TYPE_REF,
                table::TYPE_DEF,
                table::PARAM,
                table::INTERFACE_IMPL,
                table::MEMBER_REF,
                table::MODULE,
                table::DECL_SECURITY,
                table::PROPERTY,
                table::EVENT,
                table::STAND_ALONE_SIG,
                table::MODULE_REF,
                table::TYPE_SPEC,
                table::ASSEMBLY,
                table::ASSEMBLY_REF,
                table::FILE,
                table::EXPORTED_TYPE,
                table::MANIFEST_RESOURCE,
                table::GENERIC_PARAM,
                table::GENERIC_PARAM_CONSTRAINT,
                table::METHOD_SPEC,
                table::DOCUMENT,
                table::LOCAL_SCOPE,
                table::LOCAL_VARIABLE,
                table::LOCAL_CONSTANT,
                table::IMPORT_SCOPE,
            ],
            CodedIndex::HasFieldMarshal => &[table::FIELD, table::PARAM],
            CodedIndex::HasDeclSecurity => &[table::TYPE_DEF, table::METHOD_DEF, table::ASSEMBLY],
            CodedIndex::MemberRefParent => &[
                table::TYPE_DEF,
                table::TYPE_REF,
                table::MODULE_REF,
                table::METHOD_DEF,
                table::TYPE_SPEC,
            ],
            CodedIndex::HasSemantics => &[table::EVENT, table::PROPERTY],
            CodedIndex::MethodDefOrRef => &[table::METHOD_DEF, table::MEMBER_REF],
            CodedIndex::MemberForwarded => &[table::FIELD, table::METHOD_DEF],
            CodedIndex::Implementation => &[table::FILE, table::ASSEMBLY_REF, table::EXPORTED_TYPE],
            CodedIndex::CustomAttributeType => {
                &[NONE, NONE, table::METHOD_DEF, table::MEMBER_REF, NONE]
            }
            CodedIndex::ResolutionScope => &[
                table::MODULE,
                table::MODULE_REF,
                table::ASSEMBLY_REF,
                table::TYPE_REF,
            ],
            CodedIndex::TypeOrMethodDef => &[table::TYPE_DEF, table::METHOD_DEF],
        }
    }

    /// The number of tag bits: the bits needed to index `variants`, that is
    /// ceil(log2(count)).
    fn tag_bits(self) -> u32 {
        let count = self.variants().len() as u32;
        u32::BITS - (count - 1).leading_zeros()
    }

    /// The column width in bytes (2 or 4) given the table row counts. Uses the header's
    /// sizing counts, so a coded index into a type-system table seeded from a `#Pdb`
    /// stream (absent from the stream itself) is still sized wide enough.
    #[must_use]
    pub fn size(self, header: &TablesHeader) -> usize {
        self.width(|table| header.sizing_row_count(table))
    }

    /// The column width in bytes (2 or 4) given a `row_count` lookup over the
    /// tables this index selects. The write-side counterpart of [`size`], which a
    /// metadata writer uses before any [`TablesHeader`] exists.
    ///
    /// [`size`]: CodedIndex::size
    pub fn width(self, row_count: impl Fn(u8) -> u32) -> usize {
        let max_rows = self
            .variants()
            .iter()
            .filter(|&&t| t != NONE)
            .map(|&t| row_count(t))
            .max()
            .unwrap_or(0);
        let room = 1u64 << (16 - self.tag_bits());
        if u64::from(max_rows) < room { 2 } else { 4 }
    }

    /// Decodes a raw coded-index value into a [`Token`]. A tag with no table or a
    /// row of 0 yields the nil token.
    #[must_use]
    pub fn decode(self, raw: u32) -> Token {
        let bits = self.tag_bits();
        let tag = (raw & ((1 << bits) - 1)) as usize;
        let row = raw >> bits;
        match self.variants().get(tag) {
            Some(&t) if t != NONE => Token::new(t, row),
            _ => Token::new(0, 0),
        }
    }

    /// Encodes a [`Token`] as a raw coded-index value: the row shifted past the tag
    /// bits, with the tag naming the token's table. The write-side mirror of
    /// [`CodedIndex::decode`]. A token whose table this index does not select
    /// encodes as 0 (the nil coded index).
    #[must_use]
    pub fn encode(self, token: Token) -> u32 {
        match self
            .variants()
            .iter()
            .position(|&t| t != NONE && t == token.table())
        {
            Some(tag) => (token.row() << self.tag_bits()) | tag as u32,
            None => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::TablesHeader;
    use alloc::vec::Vec;

    fn header_with(rows: &[(u8, u32)]) -> Vec<u8> {
        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&[2, 0, 0, 0]);
        let mut valid = 0u64;
        for &(t, _) in rows {
            valid |= 1u64 << t;
        }
        stream.extend_from_slice(&valid.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        for table in 0u8..64 {
            if let Some(&(_, count)) = rows.iter().find(|&&(t, _)| t == table) {
                stream.extend_from_slice(&count.to_le_bytes());
            }
        }
        stream
    }

    #[test]
    fn every_kind_stands_at_the_place_of_its_number() {
        for (place, kind) in CodedIndex::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, place, "{kind:?}");
        }
        assert_eq!(CodedIndex::ALL.len(), CodedIndex::TypeOrMethodDef as usize + 1);
    }

    #[test]
    fn encode_is_the_inverse_of_decode() {
        let index = CodedIndex::TypeDefOrRef;
        assert_eq!(index.encode(Token::new(table::TYPE_DEF, 1)), 1 << 2);
        assert_eq!(index.encode(Token::new(table::TYPE_REF, 1)), (1 << 2) | 1);
        assert_eq!(index.encode(Token::new(table::TYPE_SPEC, 3)), (3 << 2) | 2);
        for &(table, row) in &[
            (table::TYPE_DEF, 7),
            (table::TYPE_REF, 2),
            (table::TYPE_SPEC, 5),
        ] {
            let token = Token::new(table, row);
            assert_eq!(index.decode(index.encode(token)), token);
        }
        assert_eq!(index.encode(Token::new(table::METHOD_DEF, 1)), 0);
    }

    #[test]
    fn tag_bits_are_the_ceil_log2_of_the_variant_count() {
        assert_eq!(CodedIndex::MethodDefOrRef.tag_bits(), 1);
        assert_eq!(CodedIndex::TypeDefOrRef.tag_bits(), 2);
        assert_eq!(CodedIndex::MemberRefParent.tag_bits(), 3);
        assert_eq!(CodedIndex::HasCustomAttribute.tag_bits(), 5);
        assert_eq!(CodedIndex::CustomAttributeType.tag_bits(), 3);
    }

    #[test]
    fn small_tables_give_a_two_byte_index() {
        let stream = header_with(&[(table::TYPE_DEF, 10), (table::TYPE_REF, 4)]);
        let header = TablesHeader::parse(&stream).unwrap();
        assert_eq!(CodedIndex::TypeDefOrRef.size(&header), 2);
    }

    #[test]
    fn a_large_referenced_table_widens_the_index() {
        let stream = header_with(&[(table::TYPE_DEF, 20_000)]);
        let header = TablesHeader::parse(&stream).unwrap();
        assert_eq!(CodedIndex::TypeDefOrRef.size(&header), 4);
    }

    #[test]
    fn decode_splits_tag_and_row() {
        let token = CodedIndex::TypeDefOrRef.decode((5 << 2) | 1);
        assert_eq!(token.table(), table::TYPE_REF);
        assert_eq!(token.row(), 5);
    }
}
