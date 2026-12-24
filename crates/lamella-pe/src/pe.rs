//! The managed PE wrapper around the metadata (ECMA-335 1st ed, II.25).

use alloc::vec;
use alloc::vec::Vec;

/// CLI header flag: the image contains only IL, no native code (II.25.3.3.1).
pub const COMIMAGE_FLAGS_ILONLY: u32 = 0x0000_0001;

/// Where the single `.text` section is mapped in virtual space.
pub const TEXT_RVA: u32 = 0x2000;
/// The section alignment in virtual space (II.25.2.3.1).
const SECTION_ALIGNMENT: u32 = 0x2000;
/// The file alignment of section data.
const FILE_ALIGNMENT: u32 = 0x200;
/// The preferred load address.
const IMAGE_BASE: u32 = 0x0040_0000;
/// Where the PE signature begins (right after a bare 64-byte DOS header).
const PE_OFFSET: u32 = 0x40;
/// The PE32 optional header size: 96 fixed bytes plus 16 eight-byte directories.
const OPTIONAL_HEADER_SIZE: u32 = 224;

fn align(value: u32, alignment: u32) -> u32 {
    (value + alignment - 1) & !(alignment - 1)
}

fn put_u16(out: &mut [u8], at: usize, value: u16) {
    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Writes a managed PE around `metadata`, naming `entry_point_token` (a `MethodDef`
/// token, or 0 for a library). `is_dll` selects the image characteristics. The
/// CLI header is placed first in `.text`, then the metadata root.
#[must_use]
pub fn write_pe(metadata: &[u8], entry_point_token: u32, is_dll: bool) -> Vec<u8> {
    let metadata_rva = TEXT_RVA + CLI_HEADER_SIZE;
    let cli = cli_header(
        metadata_rva,
        metadata.len() as u32,
        COMIMAGE_FLAGS_ILONLY,
        entry_point_token,
    );

    let mut text = Vec::with_capacity(cli.len() + metadata.len());
    text.extend_from_slice(&cli);
    text.extend_from_slice(metadata);
    write_image(&text, is_dll)
}

/// The size of one `IMAGE_DEBUG_DIRECTORY` entry (II PE/COFF).
const DEBUG_DIRECTORY_SIZE: u32 = 28;

/// Writes the PE headers around a prebuilt `.text` section whose CLI header sits
/// at its start (so the COM-descriptor directory points at [`TEXT_RVA`]).
#[must_use]
pub fn write_image(text: &[u8], is_dll: bool) -> Vec<u8> {
    write_image_with_debug(text, is_dll, &[])
}

/// Builds one `IMAGE_DEBUG_DIRECTORY` entry for `record`, of the given `kind` (2 = CodeView, 17 =
/// Embedded Portable PDB, 19 = PDB checksum), addressing the record by both RVA and file offset.
///
/// Each kind has the version its format gives it (Portable PDB format, PE/COFF specification). A
/// reader takes a CodeView record for a Portable PDB's only by the entry's version, and it matches the
/// PDB by the record's GUID together with the entry's stamp, the last four bytes of the PDB's id.
fn debug_directory_entry(
    kind: u32,
    record: &[u8],
    address_of_raw_data: u32,
    pointer_to_raw_data: u32,
) -> [u8; DEBUG_DIRECTORY_SIZE as usize] {
    let mut entry = [0u8; DEBUG_DIRECTORY_SIZE as usize];
    let (major, minor) = match kind {
        2 => {
            entry[4..8].copy_from_slice(&record[20..24]);
            (0x0100, 0x504D)
        }
        17 => (0x0100, 0x0100),
        19 => (1, 0),
        _ => (0, 0),
    };
    put_u16(&mut entry, 8, major);
    put_u16(&mut entry, 10, minor);
    put_u32(&mut entry, 12, kind);
    put_u32(&mut entry, 16, record.len() as u32);
    put_u32(&mut entry, 20, address_of_raw_data);
    put_u32(&mut entry, 24, pointer_to_raw_data);
    entry
}

/// Writes the PE headers around `text`, optionally appending a debug directory of
/// `(type, record)` entries -- the CodeView `RSDS` blob so a debugger finds/matches the PDB,
/// and (for an embedded build) the compressed PDB + its checksum.
#[must_use]
pub fn write_image_with_debug(text: &[u8], is_dll: bool, debug_entries: &[(u32, &[u8])]) -> Vec<u8> {
    let optional_start = (PE_OFFSET + 4 + 20) as usize;
    let headers_end = optional_start as u32 + OPTIONAL_HEADER_SIZE + 40;
    let size_of_headers = align(headers_end, FILE_ALIGNMENT);

    let mut body = Vec::from(text);
    let mut debug_directory = None;
    if !debug_entries.is_empty() {
        let array_offset = body.len() as u32;
        let array_size = DEBUG_DIRECTORY_SIZE * debug_entries.len() as u32;
        let mut array = Vec::with_capacity(array_size as usize);
        let mut records = Vec::new();
        let mut record_offset = array_offset + array_size;
        for (kind, record) in debug_entries {
            let entry = debug_directory_entry(
                *kind,
                record,
                TEXT_RVA + record_offset,
                size_of_headers + record_offset,
            );
            array.extend_from_slice(&entry);
            records.extend_from_slice(record);
            record_offset += record.len() as u32;
        }
        body.extend_from_slice(&array);
        body.extend_from_slice(&records);
        debug_directory = Some((TEXT_RVA + array_offset, array_size));
    }

    let text = body.as_slice();
    let text_virtual_size = text.len() as u32;
    let text_raw_size = align(text_virtual_size, FILE_ALIGNMENT);
    let size_of_image = align(TEXT_RVA + text_virtual_size, SECTION_ALIGNMENT);

    let mut out = vec![0u8; size_of_headers as usize];

    out[0] = b'M';
    out[1] = b'Z';
    put_u32(&mut out, 0x3C, PE_OFFSET);

    let pe = PE_OFFSET as usize;
    out[pe..pe + 4].copy_from_slice(b"PE\0\0");
    put_u16(&mut out, pe + 4, 0x014C);
    put_u16(&mut out, pe + 6, 1);
    put_u16(&mut out, pe + 20, OPTIONAL_HEADER_SIZE as u16);
    let characteristics: u16 = if is_dll { 0x2102 } else { 0x0102 };
    put_u16(&mut out, pe + 22, characteristics);

    let opt = optional_start;
    put_u16(&mut out, opt, 0x010B);
    out[opt + 2] = 8;
    put_u32(&mut out, opt + 0x04, text_raw_size);
    put_u32(&mut out, opt + 0x14, 0);
    put_u32(&mut out, opt + 0x18, TEXT_RVA);
    put_u32(&mut out, opt + 0x1C, IMAGE_BASE);
    put_u32(&mut out, opt + 0x20, SECTION_ALIGNMENT);
    put_u32(&mut out, opt + 0x24, FILE_ALIGNMENT);
    put_u16(&mut out, opt + 0x28, 4);
    put_u16(&mut out, opt + 0x30, 4);
    put_u32(&mut out, opt + 0x38, size_of_image);
    put_u32(&mut out, opt + 0x3C, size_of_headers);
    put_u16(&mut out, opt + 0x44, 3);
    put_u32(&mut out, opt + 0x48, 0x0010_0000);
    put_u32(&mut out, opt + 0x4C, 0x1000);
    put_u32(&mut out, opt + 0x50, 0x0010_0000);
    put_u32(&mut out, opt + 0x54, 0x1000);
    put_u32(&mut out, opt + 0x5C, 16);
    let cli_directory = opt + 0x60 + 14 * 8;
    put_u32(&mut out, cli_directory, TEXT_RVA);
    put_u32(&mut out, cli_directory + 4, CLI_HEADER_SIZE);
    if let Some((rva, size)) = debug_directory {
        let debug = opt + 0x60 + 6 * 8;
        put_u32(&mut out, debug, rva);
        put_u32(&mut out, debug + 4, size);
    }

    let section = opt + OPTIONAL_HEADER_SIZE as usize;
    out[section..section + 5].copy_from_slice(b".text");
    put_u32(&mut out, section + 0x08, text_virtual_size);
    put_u32(&mut out, section + 0x0C, TEXT_RVA);
    put_u32(&mut out, section + 0x10, text_raw_size);
    put_u32(&mut out, section + 0x14, size_of_headers);
    put_u32(&mut out, section + 0x24, 0x6000_0020);

    out.extend_from_slice(text);
    out.resize((size_of_headers + text_raw_size) as usize, 0);
    out
}

/// Reads back the `(type, record)` debug directory entries an image carries -- the inverse of
/// what [`write_image_with_debug`] wrote (data directory 6 -> the entry array -> each record by
/// its file offset). Used to verify the embedded-PDB emission.
#[cfg(test)]
pub(crate) fn read_debug_directory(image: &[u8]) -> alloc::vec::Vec<(u32, alloc::vec::Vec<u8>)> {
    read_debug_entries(image).into_iter().map(|entry| (entry.kind, entry.record)).collect()
}

/// One entry of the debug directory, as a reader sees it.
#[cfg(test)]
pub(crate) struct DebugEntry {
    pub(crate) kind: u32,
    pub(crate) stamp: u32,
    pub(crate) version: (u16, u16),
    pub(crate) record: alloc::vec::Vec<u8>,
}

/// [`read_debug_directory`] with each entry's stamp and version.
#[cfg(test)]
pub(crate) fn read_debug_entries(image: &[u8]) -> alloc::vec::Vec<DebugEntry> {
    let read_u32 = |offset: usize| u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap());
    let opt = (PE_OFFSET + 4 + 20) as usize;
    let dir_rva = read_u32(opt + 0x60 + 6 * 8);
    let dir_size = read_u32(opt + 0x60 + 6 * 8 + 4);
    if dir_rva == 0 || dir_size == 0 {
        return alloc::vec::Vec::new();
    }
    let mut entries = alloc::vec::Vec::new();
    let mut cursor =
        (dir_rva - TEXT_RVA + read_u32(opt + 0x3C)) as usize;
    for _ in 0..dir_size / DEBUG_DIRECTORY_SIZE {
        let size = read_u32(cursor + 16) as usize;
        let file_offset = read_u32(cursor + 24) as usize;
        let version = read_u32(cursor + 8);
        entries.push(DebugEntry {
            kind: read_u32(cursor + 12),
            stamp: read_u32(cursor + 4),
            version: (version as u16, (version >> 16) as u16),
            record: image[file_offset..file_offset + size].to_vec(),
        });
        cursor += DEBUG_DIRECTORY_SIZE as usize;
    }
    entries
}

/// The size of the CLI header in bytes (II.25.3.3).
pub const CLI_HEADER_SIZE: u32 = 72;

/// Builds the CLI header (`IMAGE_COR20_HEADER`): it records its own size, the CLI
/// version it targets, the RVA and size of the metadata root, the image flags,
/// and the entry-point token (a `MethodDef` token for an executable, 0 for a
/// library). The remaining directories -- resources, strong name, fixups -- are
/// left empty.
#[must_use]
pub fn cli_header(
    metadata_rva: u32,
    metadata_size: u32,
    flags: u32,
    entry_point_token: u32,
) -> [u8; CLI_HEADER_SIZE as usize] {
    let mut header = [0u8; CLI_HEADER_SIZE as usize];
    header[0..4].copy_from_slice(&CLI_HEADER_SIZE.to_le_bytes());
    header[4..6].copy_from_slice(&2u16.to_le_bytes());
    header[6..8].copy_from_slice(&5u16.to_le_bytes());
    header[8..12].copy_from_slice(&metadata_rva.to_le_bytes());
    header[12..16].copy_from_slice(&metadata_size.to_le_bytes());
    header[16..20].copy_from_slice(&flags.to_le_bytes());
    header[20..24].copy_from_slice(&entry_point_token.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn a_written_pe_round_trips_through_the_reader() {
        use crate::heap::{GuidHeapBuilder, StringHeapBuilder};
        use crate::root::metadata_root;
        use crate::tables::{Column, HeapSizes, TableStream};
        use lamella_metadata::tables::table;

        let mut strings = StringHeapBuilder::new();
        let name = strings.intern("test.dll");
        let mut guids = GuidHeapBuilder::new();
        let mvid = guids.add([0x11; 16]);
        let mut tables = TableStream::new();
        tables.add_row(
            table::MODULE,
            alloc::vec![
                Column::U16(0),
                Column::StringRef(name),
                Column::GuidRef(mvid),
                Column::GuidRef(0),
                Column::GuidRef(0),
            ],
        );
        let metadata = metadata_root(
            "v4.0.30319",
            &tables.serialize(HeapSizes::default()),
            &strings.into_bytes(),
            None,
            &guids.into_bytes(),
            &[0],
        );

        let pe = write_pe(&metadata, 0, true);

        let image = lamella_metadata::pe::PeImage::parse(&pe).expect("valid PE");
        assert_eq!(image.cli_header_rva(), TEXT_RVA);
        assert_eq!(image.cli_header_size(), CLI_HEADER_SIZE);
        assert!(lamella_metadata::image::MetadataImage::read(&pe).is_ok());
    }

    #[test]
    fn cli_header_records_its_size_metadata_and_entry_point() {
        let header = cli_header(0x2100, 500, COMIMAGE_FLAGS_ILONLY, 0x0600_0001);
        assert_eq!(u32_at(&header, 0), 72);
        assert_eq!(u32_at(&header, 8), 0x2100);
        assert_eq!(u32_at(&header, 12), 500);
        assert_eq!(u32_at(&header, 16), COMIMAGE_FLAGS_ILONLY);
        assert_eq!(u32_at(&header, 20), 0x0600_0001);
        assert_eq!(header[4], 2);
        assert_eq!(header[6], 5);
    }
}
