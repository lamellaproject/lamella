//! Table row layout and navigation (ECMA-335 1st ed, II.22).

use crate::coded::CodedIndex;
use crate::tables::{TableError, TablesHeader, table};
use lamella_token::Token;

/// A single column of a metadata table row.
#[derive(Debug, Clone, Copy)]
pub enum Col {
    /// A 2-byte integer.
    U16,
    /// A 4-byte integer.
    U32,
    /// A `#Strings` heap index.
    Str,
    /// A `#GUID` heap index.
    Guid,
    /// A `#Blob` heap index.
    Blob,
    /// A simple index into the given table.
    Idx(u8),
    /// A coded index.
    Coded(CodedIndex),
}

/// The column layout of `table` (II.22), or `None` for a table this reader does
/// not model (its presence makes an image unreadable rather than miscomputed).
#[allow(clippy::too_many_lines)]
pub fn columns(table_number: u8) -> Option<&'static [Col]> {
    use CodedIndex as C;
    use Col::{Blob, Coded, Guid, Idx, Str, U16, U32};
    Some(match table_number {
        table::MODULE => &[U16, Str, Guid, Guid, Guid],
        table::TYPE_REF => &[Coded(C::ResolutionScope), Str, Str],
        table::TYPE_DEF => &[
            U32,
            Str,
            Str,
            Coded(C::TypeDefOrRef),
            Idx(table::FIELD),
            Idx(table::METHOD_DEF),
        ],
        table::FIELD => &[U16, Str, Blob],
        table::METHOD_DEF => &[U32, U16, U16, Str, Blob, Idx(table::PARAM)],
        table::PARAM => &[U16, U16, Str],
        table::INTERFACE_IMPL => &[Idx(table::TYPE_DEF), Coded(C::TypeDefOrRef)],
        table::MEMBER_REF => &[Coded(C::MemberRefParent), Str, Blob],
        table::CONSTANT => &[U16, Coded(C::HasConstant), Blob],
        table::CUSTOM_ATTRIBUTE => &[
            Coded(C::HasCustomAttribute),
            Coded(C::CustomAttributeType),
            Blob,
        ],
        table::FIELD_MARSHAL => &[Coded(C::HasFieldMarshal), Blob],
        table::DECL_SECURITY => &[U16, Coded(C::HasDeclSecurity), Blob],
        table::CLASS_LAYOUT => &[U16, U32, Idx(table::TYPE_DEF)],
        table::FIELD_LAYOUT => &[U32, Idx(table::FIELD)],
        table::STAND_ALONE_SIG => &[Blob],
        table::EVENT_MAP => &[Idx(table::TYPE_DEF), Idx(table::EVENT)],
        table::EVENT => &[U16, Str, Coded(C::TypeDefOrRef)],
        table::PROPERTY_MAP => &[Idx(table::TYPE_DEF), Idx(table::PROPERTY)],
        table::PROPERTY => &[U16, Str, Blob],
        table::METHOD_SEMANTICS => &[U16, Idx(table::METHOD_DEF), Coded(C::HasSemantics)],
        table::METHOD_IMPL => &[
            Idx(table::TYPE_DEF),
            Coded(C::MethodDefOrRef),
            Coded(C::MethodDefOrRef),
        ],
        table::MODULE_REF => &[Str],
        table::TYPE_SPEC => &[Blob],
        table::IMPL_MAP => &[U16, Coded(C::MemberForwarded), Str, Idx(table::MODULE_REF)],
        table::FIELD_RVA => &[U32, Idx(table::FIELD)],
        table::ASSEMBLY => &[U32, U16, U16, U16, U16, U32, Blob, Str, Str],
        table::ASSEMBLY_REF => &[U16, U16, U16, U16, U32, Blob, Str, Str, Blob],
        table::FILE => &[U32, Str, Blob],
        table::EXPORTED_TYPE => &[U32, U32, Str, Str, Coded(C::Implementation)],
        table::MANIFEST_RESOURCE => &[U32, U32, Str, Coded(C::Implementation)],
        table::NESTED_CLASS => &[Idx(table::TYPE_DEF), Idx(table::TYPE_DEF)],
        table::GENERIC_PARAM => &[U16, U16, Coded(C::TypeOrMethodDef), Str],
        table::METHOD_SPEC => &[Coded(C::MethodDefOrRef), Blob],
        table::GENERIC_PARAM_CONSTRAINT => &[Idx(table::GENERIC_PARAM), Coded(C::TypeDefOrRef)],
        table::DOCUMENT => &[Blob, Guid, Blob, Guid],
        table::METHOD_DEBUG_INFORMATION => &[Idx(table::DOCUMENT), Blob],
        table::LOCAL_SCOPE => &[
            Idx(table::METHOD_DEF),
            Idx(table::IMPORT_SCOPE),
            Idx(table::LOCAL_VARIABLE),
            Idx(table::LOCAL_CONSTANT),
            U32,
            U32,
        ],
        table::LOCAL_VARIABLE => &[U16, U16, Str],
        table::LOCAL_CONSTANT => &[Str, Blob],
        table::IMPORT_SCOPE => &[Idx(table::IMPORT_SCOPE), Blob],
        table::STATE_MACHINE_METHOD => &[Idx(table::METHOD_DEF), Idx(table::METHOD_DEF)],
        table::CUSTOM_DEBUG_INFORMATION => {
            &[Coded(C::HasCustomDebugInformation), Guid, Blob]
        }
        _ => return None,
    })
}

/// Which index columns of a file take four bytes and not two. The header's heap sizes and row counts decide it
/// (ECMA-335 6th ed II.24.2.6), so it is one answer for every row of the file.
#[derive(Debug, Clone, Copy)]
struct Widths {
    /// A bit for each table that has too many rows for a simple index of two bytes.
    tables: [u32; 2],
    /// A bit for each kind of coded index, by its place in [`CodedIndex::ALL`].
    coded: u16,
    strings: u8,
    guids: u8,
    blobs: u8,
}

impl Widths {
    fn of(header: &TablesHeader) -> Self {
        let mut tables = [0u32; 2];
        for table_number in 0u8..64 {
            if header.sizing_row_count(table_number) >= 1 << 16 {
                tables[usize::from(table_number / 32)] |= 1 << (table_number % 32);
            }
        }
        let mut coded = 0;
        for (place, kind) in CodedIndex::ALL.into_iter().enumerate() {
            if kind.size(header) == 4 {
                coded |= 1 << place;
            }
        }
        Self {
            tables,
            coded,
            strings: header.string_index_size() as u8,
            guids: header.guid_index_size() as u8,
            blobs: header.blob_index_size() as u8,
        }
    }

    /// The byte width of one column.
    fn column(&self, column: Col) -> usize {
        let wide = match column {
            Col::U16 => false,
            Col::U32 => true,
            Col::Str => return usize::from(self.strings),
            Col::Guid => return usize::from(self.guids),
            Col::Blob => return usize::from(self.blobs),
            Col::Idx(target) => {
                self.tables.get(usize::from(target / 32)).is_some_and(|bits| (bits >> (target % 32)) & 1 != 0)
            }
            Col::Coded(kind) => (self.coded >> (kind as u8)) & 1 != 0,
        };
        if wide { 4 } else { 2 }
    }

    /// The byte size of one row of `table_number`.
    fn row(&self, table_number: u8) -> Option<usize> {
        Some(columns(table_number)?.iter().map(|&column| self.column(column)).sum())
    }
}

/// Navigable access to the metadata tables: how many rows each has, the size of
/// one and the offset where they begin.
#[derive(Debug, Clone, Copy)]
pub struct Tables<'a> {
    rows: [u32; 64],
    rows_data: &'a [u8],
    starts: [u32; 64],
    sizes: [u8; 64],
    widths: Widths,
    /// A bit for each of [`OWNED`] whose rows are in the order of their first column.
    in_order: [u32; 2],
}

/// The tables whose first column is the `TypeDef` row that a row belongs to. ECMA-335 has the first three in
/// that column's order (6th ed II.22.23, II.22.27 and II.22.32); a compiler writes the other two in it because
/// it writes one type after the other.
const OWNED: [u8; 5] = [table::INTERFACE_IMPL, table::METHOD_IMPL, table::NESTED_CLASS, table::PROPERTY_MAP, table::EVENT_MAP];

impl<'a> Tables<'a> {
    /// Computes the row size and start offset of every present table. Errors if a
    /// present table has no known layout.
    pub fn new(header: TablesHeader<'a>) -> Result<Tables<'a>, TableError> {
        let widths = Widths::of(&header);
        let mut sizes = [0u8; 64];
        let mut starts = [0u32; 64];
        let mut offset = 0u32;
        for table_number in 0u8..64 {
            let count = header.row_count(table_number);
            if count == 0 {
                continue;
            }
            let size = widths.row(table_number).ok_or(TableError::Truncated)?;
            let size = u8::try_from(size).map_err(|_| TableError::Truncated)?;
            sizes[table_number as usize] = size;
            starts[table_number as usize] = offset;
            let end = count.checked_mul(u32::from(size)).and_then(|taken| offset.checked_add(taken));
            offset = end.ok_or(TableError::Truncated)?;
        }
        let mut tables = Tables {
            rows: core::array::from_fn(|table_number| header.row_count(table_number as u8)),
            rows_data: header.rows_data(),
            starts,
            sizes,
            widths,
            in_order: [0; 2],
        };
        for table_number in OWNED {
            let owner = |index| tables.row(table_number, index).map_or(0, |row| row.raw(0));
            if (2..=tables.row_count(table_number)).all(|index| owner(index - 1) <= owner(index)) {
                tables.in_order[usize::from(table_number / 32)] |= 1 << (table_number % 32);
            }
        }
        Ok(tables)
    }

    /// The rows of a table of [`OWNED`] among which are all that belong to the `TypeDef` row `owner`: exactly those
    /// where the table is in its owners' order, found by halves, and every row where it is not.
    #[must_use]
    pub fn rows_that_may_belong_to(&self, table_number: u8, owner: u32) -> core::ops::RangeInclusive<u32> {
        let count = self.row_count(table_number);
        if self.in_order.get(usize::from(table_number / 32)).is_none_or(|bits| (bits >> (table_number % 32)) & 1 == 0) {
            return 1..=count;
        }
        let first_not_below = |owner: u32| {
            let (mut low, mut high) = (1, count + 1);
            while low < high {
                let middle = low + (high - low) / 2;
                if self.row(table_number, middle).is_some_and(|row| row.raw(0) < owner) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            low
        };
        first_not_below(owner)..=first_not_below(owner.saturating_add(1)) - 1
    }

    /// The number of rows in `table_number`.
    #[must_use]
    pub fn row_count(&self, table_number: u8) -> u32 {
        self.rows.get(usize::from(table_number)).copied().unwrap_or(0)
    }

    /// The 1-based `index`-th row of `table_number`, or `None` if out of range.
    #[must_use]
    pub fn row(&self, table_number: u8, index: u32) -> Option<Row<'_>> {
        if index == 0 || index > self.row_count(table_number) {
            return None;
        }
        let size = usize::from(self.sizes[table_number as usize]);
        let start = self.starts[table_number as usize] as usize + (index as usize - 1) * size;
        let bytes = self.rows_data.get(start..start + size)?;
        Some(Row {
            bytes,
            table_number,
            widths: &self.widths,
        })
    }
}

/// One table row, read by column position.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    bytes: &'a [u8],
    table_number: u8,
    widths: &'a Widths,
}

impl Row<'_> {
    /// The byte offset and width of column `index` within the row.
    fn locate(&self, index: usize) -> Option<(usize, Col)> {
        let layout = columns(self.table_number)?;
        let column = *layout.get(index)?;
        let offset = layout[..index].iter().map(|&before| self.widths.column(before)).sum();
        Some((offset, column))
    }

    /// The raw value of column `index` (2- or 4-byte little-endian), 0 if absent.
    #[must_use]
    pub fn raw(&self, index: usize) -> u32 {
        let Some((offset, column)) = self.locate(index) else {
            return 0;
        };
        match self.bytes.get(offset..offset + self.widths.column(column)) {
            Some(&[a, b]) => u32::from(u16::from_le_bytes([a, b])),
            Some(&[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]),
            _ => 0,
        }
    }

    /// Column `index` decoded as a coded-index [`Token`]. The column must be a
    /// coded index; otherwise the nil token is returned.
    #[must_use]
    pub fn token(&self, index: usize) -> Token {
        match self.locate(index) {
            Some((_, Col::Coded(kind))) => kind.decode(self.raw(index)),
            _ => Token::new(0, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn synthetic() -> Vec<u8> {
        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&[2, 0, 0, 0]);
        let valid = (1u64 << table::MODULE) | (1u64 << table::TYPE_DEF);
        stream.extend_from_slice(&valid.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        stream.extend_from_slice(&[0, 0]);
        stream.extend_from_slice(&7u16.to_le_bytes());
        stream.extend_from_slice(&[1, 0, 0, 0, 0, 0]);
        stream.extend_from_slice(&0x0010_0001u32.to_le_bytes());
        stream.extend_from_slice(&11u16.to_le_bytes());
        stream.extend_from_slice(&20u16.to_le_bytes());
        stream.extend_from_slice(&((3u16 << 2) | 1).to_le_bytes());
        stream.extend_from_slice(&1u16.to_le_bytes());
        stream.extend_from_slice(&1u16.to_le_bytes());
        stream
    }

    #[test]
    fn locates_rows_and_reads_columns() {
        let stream = synthetic();
        let header = TablesHeader::parse(&stream).unwrap();
        let tables = Tables::new(header).unwrap();
        let module = tables.row(table::MODULE, 1).unwrap();
        assert_eq!(module.raw(1), 7);

        let type_def = tables.row(table::TYPE_DEF, 1).unwrap();
        assert_eq!(type_def.raw(0), 0x0010_0001);
        assert_eq!(type_def.raw(1), 11);
        assert_eq!(type_def.raw(2), 20);
        let extends = type_def.token(3);
        assert_eq!(extends.table(), table::TYPE_REF);
        assert_eq!(extends.row(), 3);
    }

    /// A row is read for every name, every signature and every flag, so it carries no copy of the header.
    #[test]
    fn a_row_is_a_few_words() {
        assert!(size_of::<Row<'_>>() <= 4 * size_of::<usize>(), "{} bytes", size_of::<Row<'_>>());
    }

    /// A stream whose only table is `NestedClass`, with these pairs of a nested type and its enclosing one.
    fn nested_classes(rows: &[(u16, u16)]) -> Vec<u8> {
        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&[2, 0, 0, 0]);
        stream.extend_from_slice(&(1u64 << table::NESTED_CLASS).to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        stream.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for (nested, enclosing) in rows {
            stream.extend_from_slice(&nested.to_le_bytes());
            stream.extend_from_slice(&enclosing.to_le_bytes());
        }
        stream
    }

    #[test]
    fn the_rows_of_an_owner_are_found_whether_or_not_the_table_is_in_order() {
        let in_order: &[(u16, u16)] = &[(2, 1), (3, 1), (3, 9), (7, 1), (8, 7), (8, 8), (8, 9)];
        let mut out_of_order = in_order.to_vec();
        out_of_order.swap(0, 5);
        for (rows, ordered) in [(in_order, true), (&out_of_order[..], false), (&[][..], true), (&[(5, 1)][..], true)] {
            let stream = nested_classes(rows);
            let tables = Tables::new(TablesHeader::parse(&stream).unwrap()).unwrap();
            for owner in 0..=9u16 {
                let candidates: Vec<u32> = tables.rows_that_may_belong_to(table::NESTED_CLASS, u32::from(owner)).collect();
                let own: Vec<u32> = (1..).zip(rows).filter(|(_, row)| row.0 == owner).map(|(index, _)| index).collect();
                let expected = if ordered { own } else { (1..=rows.len() as u32).collect() };
                assert_eq!(candidates, expected, "owner {owner} of {rows:?}");
            }
        }
    }

    #[test]
    fn out_of_range_rows_are_none() {
        let stream = synthetic();
        let header = TablesHeader::parse(&stream).unwrap();
        let tables = Tables::new(header).unwrap();
        assert!(tables.row(table::TYPE_DEF, 0).is_none());
        assert!(tables.row(table::TYPE_DEF, 2).is_none());
        assert!(tables.row(table::FIELD, 1).is_none());
    }

    #[test]
    fn the_generics_tables_have_a_known_row_size() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&[2, 0, 0, 0]);
        let valid = (1u64 << table::GENERIC_PARAM)
            | (1u64 << table::METHOD_SPEC)
            | (1u64 << table::GENERIC_PARAM_CONSTRAINT);
        stream.extend_from_slice(&valid.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        let header = TablesHeader::parse(&stream).unwrap();
        let widths = Widths::of(&header);
        assert!(widths.row(table::GENERIC_PARAM).is_some());
        assert!(widths.row(table::METHOD_SPEC).is_some());
        assert!(widths.row(table::GENERIC_PARAM_CONSTRAINT).is_some());
    }
}
