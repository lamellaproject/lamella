//! Resolve duplicate type descriptors before reading the edges of the objects.

use super::{merged_spans, rd32, relocation_addend, slots};
use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use lamella_elf::{Binding, Machine, Object, ParsedRelocation, ParsedSymbol, TYPE_DESC_PREFIX};

/// A descriptor symbol begins with the last virtual slot. Its negative
/// displacement measures the distance to the words the object header names.
fn table_bytes(obj: &Object, symbol: &ParsedSymbol) -> u32 {
    obj.relocations
        .iter()
        .find_map(|r| {
            if r.offset == symbol.value
                && matches!(slots::table_entry(obj, r), Some(slots::TableEntry::Slot(_)))
                && r.addend.unsigned_abs() < symbol.size
            {
                Some(r.addend.unsigned_abs())
            } else {
                None
            }
        })
        .unwrap_or(0)
}

/// An array can name its element type when the emitter knows only its tag.
/// The empty size and reference count precede that tag.
fn stand_in(obj: &Object, symbol: &ParsedSymbol) -> bool {
    let start = symbol.value as usize;
    symbol.size >= 16
        && rd32(&obj.text, start) == Some(0)
        && rd32(&obj.text, start + 4) == Some(0)
        && table_bytes(obj, symbol) == 0
}

/// Resolve the copies once, so even a section retained for another symbol
/// cannot keep the discarded table's methods or prevent their folding.
pub(super) fn select(objects: &[Object]) -> Cow<'_, [Object]> {
    let mut defs = BTreeMap::<&str, Vec<(usize, usize)>>::new();
    for (oi, obj) in objects.iter().enumerate() {
        for (si, s) in obj.symbols.iter().enumerate() {
            if s.defined
                && s.size > 0
                && s.binding != Binding::Local
                && s.name.starts_with(TYPE_DESC_PREFIX)
                && !s.bss
                && !s.data
                && s.section.is_none()
            {
                defs.entry(&s.name).or_default().push((oi, si));
            }
        }
    }

    let mut dropped = BTreeMap::<usize, BTreeMap<usize, u32>>::new();
    for sites in defs.values().filter(|sites| sites.len() > 1) {
        let mut strong = sites
            .iter()
            .copied()
            .filter(|&(oi, si)| objects[oi].symbols[si].binding == Binding::Global);
        let (oi, si) = strong.next().unwrap_or(sites[0]);
        if strong.next().is_some() {
            // Leave conflicting definitions for the link to diagnose.
            continue;
        }
        let full = if stand_in(&objects[oi], &objects[oi].symbols[si]) {
            sites.iter().copied().find_map(|(o, s)| {
                let bytes = table_bytes(&objects[o], &objects[o].symbols[s]);
                (bytes != 0).then_some(((o, s), bytes))
            })
        } else {
            None
        };
        let (winner, prefix) = full.unwrap_or(((oi, si), 0));
        for &(o, s) in sites {
            if (o, s) != winner {
                let adjust = if prefix != 0 && stand_in(&objects[o], &objects[o].symbols[s]) {
                    prefix
                } else {
                    0
                };
                dropped.entry(o).or_default().insert(s, adjust);
            }
        }
    }

    let mut selected = Cow::Borrowed(objects);
    for (index, copies) in dropped {
        let obj = &mut selected.to_mut()[index];
        let mut spans = Vec::new();
        for &i in copies.keys() {
            let s = &mut obj.symbols[i];
            spans.push((s.value, s.value.saturating_add(s.size)));
            // Keep the index for references from code, data and debug sections.
            s.defined = false;
            s.binding = Binding::Global;
            s.value = 0;
            s.size = 0;
        }
        let spans = merged_spans(spans);
        obj.relocations.retain(|r| {
            let after = spans.partition_point(|&(lo, _)| lo <= r.offset);
            after == 0 || r.offset >= spans[after - 1].1
        });
        if copies.values().any(|&n| n != 0) {
            redirect(obj.machine, &obj.text, &mut obj.relocations, &copies);
            redirect(obj.machine, &obj.data, &mut obj.data_relocations, &copies);
        }
    }
    selected
}

/// References to a stand-in already include the origin of a relative
/// pointer, such as the element word at offset 16. Add the missing slots
/// while preserving that offset. Debug information names the symbol itself.
fn redirect(
    machine: Machine,
    data: &[u8],
    relocs: &mut [ParsedRelocation],
    copies: &BTreeMap<usize, u32>,
) {
    for r in relocs {
        if let Some(&prefix) = copies.get(&(r.symbol as usize))
            && prefix != 0
        {
            let old = relocation_addend(data, machine, r.offset, r);
            r.addend = (old + i64::from(prefix)) as i32;
            r.implicit_addend = false;
        }
    }
}
