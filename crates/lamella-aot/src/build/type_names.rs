//! Type names in a link (ECMA-335 I.8.5.2, II.9.4 and II.22.38).
//!
//! A library can create a constructed type without ever referring to the
//! other library that declares the same name. Decide which names need a
//! qualifier across the link, before selecting each object's dependencies.

use super::{
    Assembly, BuildError, ToldApart, read_library, rows_of_hidden_types, rows_of_known_names,
};
use crate::generics::{MonoPlan, Refusal};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};
use lamella_metadata::tables::table;

pub(super) struct TypeNames {
    definitions: Vec<Vec<u32>>,
    references: Vec<Vec<u32>>,
    /// The references whose assembly has forwarded the type, each with the
    /// assembly that declares it now (ECMA-335 II.22.14).
    forwarded: Vec<Vec<(u32, Box<str>)>>,
    check_tables: bool,
}

impl TypeNames {
    /// `core` is the class library, where `libraries` does not have it.
    pub(super) fn for_program(program: &Assembly<'_>, core: Option<&Assembly<'_>>, libraries: &[Assembly<'_>]) -> Self {
        // Only the program can name its own definitions. It checks those
        // separately against the library names it sees.
        Self::new(program, core, libraries, 1)
    }

    pub(super) fn for_library(library: &Assembly<'_>, others: &[Assembly<'_>]) -> Self {
        Self::new(library, None, others, 0)
    }

    fn new(own: &Assembly<'_>, core: Option<&Assembly<'_>>, libraries: &[Assembly<'_>], first_library: usize) -> Self {
        let assemblies: Vec<_> = core::iter::once(own).chain(libraries).collect();
        let mut names = Self {
            definitions: vec![Vec::new(); assemblies.len()],
            references: rows_of_hidden_types(own, libraries),
            forwarded: vec![Vec::new(); assemblies.len()],
            check_tables: false,
        };
        // The core library is built once and keeps its original names.
        let users: Vec<_> = assemblies
            .iter()
            .enumerate()
            .skip(first_library)
            .filter(|(_, assembly)| !assembly.is_core_library())
            .collect();
        if users.is_empty() {
            return names;
        }
        let mut public = BTreeMap::new();
        for (index, assembly) in users {
            for ty in assembly.type_defs().filter(|ty| ty.is_seen_outside()) {
                if let Some(name) = assembly.type_full_name(ty.token()) {
                    public
                        .entry(name)
                        .or_insert_with(Vec::new)
                        .push((index, ty.token().row()));
                }
            }
        }
        // A library's type with the name of one of the class library's is told
        // apart by the library's name alone, so one such library is enough.
        let core = core.or_else(|| libraries.iter().find(|library| library.is_core_library()));
        let in_the_core: BTreeSet<_> = core
            .into_iter()
            .flat_map(|core| core.type_defs().filter(|ty| ty.is_seen_outside()).filter_map(|ty| core.type_full_name(ty.token())))
            .filter(|name| public.contains_key(name))
            .collect();
        public.retain(|name, rows| rows.len() > 1 || in_the_core.contains(name));
        if public.is_empty() {
            return names;
        }
        for rows in public.values() {
            for &(index, row) in rows {
                names.definitions[index].push(row);
            }
        }
        let mut imported = BTreeMap::new();
        let given = |name: &str| assemblies.iter().find(|a| a.assembly_name() == Some(name)).map(|a| **a);
        for (index, assembly) in assemblies.iter().enumerate() {
            let definitions = &mut names.definitions[index];
            if !definitions.is_empty() {
                // An explicit list replaces the visibility rule. Keep the
                // names already qualified for this library and its friends.
                definitions.extend(
                    assembly
                        .type_defs()
                        .filter(|ty| assembly.qualifier(ty.token()).is_some())
                        .map(|ty| ty.token().row()),
                );
                definitions.sort_unstable();
            }
            let references = &mut names.references[index];
            for reference in assembly.type_refs() {
                let token = reference.token();
                if let Some(name) = assembly.type_full_name(token)
                    && let Some(rows) = public.get(&name)
                    && let Some(owner) = assembly.assembly_that_declares(token, &given)
                {
                    let of_a_library = rows
                        .iter()
                        .any(|&(i, _)| assemblies[i].assembly_name() == Some(owner));
                    // The class library has many names, `System.Runtime` one of them.
                    let owner_here = of_a_library.then_some(owner);
                    if index == 0
                        && imported
                            .insert(name, owner_here)
                            .is_some_and(|first| first != owner_here)
                    {
                        names.check_tables = true;
                    }
                    if !of_a_library {
                        continue;
                    }
                    if assembly.assembly_of_type_ref(token) == Some(owner) {
                        references.push(token.row());
                    } else {
                        names.forwarded[index].push((token.row(), Box::from(owner)));
                    }
                }
            }
            references.sort_unstable();
        }
        names
    }

    /// A single dispatch table still has to distinguish the signatures of
    /// its slots (ECMA-335 I.8.10.2). Its method keys can omit the assembly
    /// of a parameter. When one object imports both types, keep the planner's
    /// checks for ambiguous signatures before using the scoped descriptors.
    pub(super) fn check_tables(
        &self,
        own: &Assembly<'_>,
        libraries: &[&Assembly<'_>],
    ) -> Result<(), BuildError> {
        if !self.check_tables {
            return Ok(());
        }
        let libraries: Vec<_> = libraries
            .iter()
            .map(|lib| lib.telling_apart(ToldApart::Hidden))
            .collect();
        let hidden = rows_of_hidden_types(own, &libraries);
        let libraries: Vec<_> = libraries
            .iter()
            .zip(&hidden[1..])
            .map(|(lib, rows)| lib.naming_hidden(rows))
            .collect();
        let references: Vec<_> = libraries.iter().collect();
        let known = rows_of_known_names(own, &references);
        let own = own
            .naming_hidden(&hidden[0])
            .telling_apart(ToldApart::Rows(&known));
        let first = own.tables().row_count(table::METHOD_DEF) + 1;
        if let Err(error @ (Refusal::OneTableEntry { .. } | Refusal::OneFullName { .. })) =
            MonoPlan::for_assembly_with_references(&own, &references, first)
        {
            return Err(BuildError::Instantiations(error));
        }
        Ok(())
    }

    fn scoped<'a>(&'a self, assembly: Assembly<'a>, index: usize) -> Assembly<'a> {
        let rows = &self.definitions[index];
        let assembly = if rows.is_empty() {
            assembly
        } else {
            assembly.telling_apart(ToldApart::Rows(rows))
        };
        assembly
            .naming_hidden(&self.references[index])
            .naming_forwarded(&self.forwarded[index])
    }

    pub(super) fn apply<'a>(
        &'a self,
        own: Assembly<'a>,
        libraries: &[Assembly<'a>],
    ) -> (Assembly<'a>, Vec<Assembly<'a>>) {
        let references = libraries
            .iter()
            .enumerate()
            .map(|(i, &library)| self.scoped(library, i + 1))
            .collect();
        (self.scoped(own, 0), references)
    }
}

/// A standalone object takes the ordered references supplied by the caller.
/// A link supplies the core library and every other user library for naming,
/// but only actual dependencies take reference ordinals in the object.
pub(super) enum LibraryReferences<'a> {
    Own(&'a [&'a [u8]]),
    Link(&'a [&'a [u8]]),
}

impl<'a> LibraryReferences<'a> {
    pub(super) fn read(&self) -> Result<Vec<Assembly<'a>>, BuildError> {
        let (Self::Own(bytes) | Self::Link(bytes)) = self;
        bytes.iter().map(|image| read_library(image)).collect()
    }

    pub(super) fn select<'s>(
        &'s self,
        own: Assembly<'s>,
        libraries: Vec<Assembly<'s>>,
    ) -> (Vec<Assembly<'s>>, Vec<&'a [u8]>) {
        let (Self::Own(bytes) | Self::Link(bytes)) = self;
        if matches!(self, Self::Own(_)) || libraries.len() <= 1 {
            return (libraries, bytes.to_vec());
        }
        let used = Assembly::referenced_assemblies(&own, &libraries[1..]);
        let keep = core::iter::once(0).chain(used.iter().map(|i| i + 1));
        let images = keep.clone().map(|i| bytes[i]).collect();
        let selected = keep.map(|i| libraries[i]).collect();
        (selected, images)
    }
}
