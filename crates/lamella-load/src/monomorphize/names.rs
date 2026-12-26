//! An assembly of the loader's own, for type arguments that no assembly of a program can write.
//!
//! The lowering writes the type arguments of each copy in the tokens of one assembly. But a library's generic code puts a type of
//! its own around a type of the program, `List<Grouping<K, V>>`, or beside one, and then no assembly has a row for both: the library
//! does not know the program, and the program names no internal type of the library. [`Names`] gives such types rows together. What
//! it makes is an assembly with `TypeRef` rows (ECMA-335 6th ed II.22.38) and nothing else, and a lowering that needs it reads it as
//! the last of its sources.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use lamella_generics::TypeArg;
use lamella_metadata::{Assembly, MetadataImage, SigType};
use lamella_token::Token;

use super::{definition_key, expressible_arguments, DeclaredType, ASSEMBLY_REF, TYPE_DEF, TYPE_REF};

/// Up to this many rows a reference to one takes two bytes (ECMA-335 6th ed II.24.2.6: two bits of it say which table is meant). No
/// program comes near it.
const MOST_ROWS: usize = 1 << 14;

/// The types that are named together, each with a row.
#[derive(Default)]
pub(crate) struct Names {
    rows: Vec<Row>,
    /// The names of the assemblies that declare them.
    assemblies: Vec<Box<str>>,
    /// The row's token, by the type's full name.
    tokens: BTreeMap<String, Token>,
}

struct Row {
    /// What the type stands in: a row before this one for a nested type, and else an assembly, by its place.
    within: Within,
    name: Box<str>,
    namespace: Box<str>,
}

#[derive(Clone, Copy)]
enum Within {
    Type(Token),
    Assembly(usize),
}

impl Names {
    /// `arguments` in tokens of this assembly, which gets a row for each type that they name and that it has none for. `declared` says
    /// where the first type of each full name is declared among `assemblies`. `None` where none of these declares one of them.
    pub(super) fn write(
        &mut self,
        assemblies: &[Assembly<'_>],
        declared: &BTreeMap<String, DeclaredType>,
        arguments: &[TypeArg],
    ) -> Option<Vec<SigType>> {
        for argument in arguments {
            self.name_all(assemblies, declared, argument)?;
        }
        expressible_arguments(arguments, &self.tokens)
    }

    fn name_all(&mut self, assemblies: &[Assembly<'_>], declared: &BTreeMap<String, DeclaredType>, ty: &TypeArg) -> Option<()> {
        match ty {
            TypeArg::Named { name, .. } => self.token_of(assemblies, *declared.get(name.as_ref())?).map(|_| ()),
            TypeArg::Instance { definition, arguments, .. } => {
                self.token_of(assemblies, *declared.get(definition.as_ref())?)?;
                arguments.iter().try_for_each(|argument| self.name_all(assemblies, declared, argument))
            }
            TypeArg::SzArray(inner) | TypeArg::Array { element: inner, .. } | TypeArg::Pointer(inner) | TypeArg::ByRef(inner) => {
                self.name_all(assemblies, declared, inner)
            }
            TypeArg::Primitive(_) | TypeArg::Var(_) | TypeArg::MVar(_) => Some(()),
        }
    }

    fn token_of(&mut self, assemblies: &[Assembly<'_>], (owner, row): DeclaredType) -> Option<Token> {
        let assembly = assemblies.get(owner)?;
        let full = definition_key(assembly, Token::new(TYPE_DEF, row))?;
        if let Some(&known) = self.tokens.get(&full) {
            return Some(known);
        }
        let ty = assembly.type_def(row)?;
        let name = ty.name()?;
        let within = match ty.enclosing_type() {
            Some(around) => Within::Type(self.token_of(assemblies, (owner, around.token().row()))?),
            None => {
                let own = assembly.assembly_name()?;
                let known = self.assemblies.iter().position(|assembly| **assembly == *own);
                Within::Assembly(known.unwrap_or_else(|| {
                    self.assemblies.push(own.into());
                    self.assemblies.len() - 1
                }))
            }
        };
        self.rows.push(Row { within, name: name.name.into(), namespace: name.namespace.into() });
        let token = Token::new(TYPE_REF, u32::try_from(self.rows.len()).ok()?);
        self.tokens.insert(full, token);
        Some(token)
    }

    /// The assembly's metadata, which [`read`] reads. `None` when nothing is named, as for most programs.
    pub(crate) fn metadata(&self) -> Option<Vec<u8>> {
        if self.rows.is_empty() || self.rows.len() >= MOST_ROWS || self.assemblies.len() >= MOST_ROWS {
            return None;
        }
        let mut strings: Vec<u8> = alloc::vec![0];
        let mut string = |text: &str| {
            if text.is_empty() {
                return 0;
            }
            let at = strings.len() as u32;
            strings.extend_from_slice(text.as_bytes());
            strings.push(0);
            at
        };
        // The stream of tables (II.24.2.6): four bytes to a string and two to anything else, the two tables, their numbers of rows,
        // and the rows.
        let mut tables: Vec<u8> = alloc::vec![0, 0, 0, 0, 2, 0, 0x01, 1];
        tables.extend_from_slice(&(1u64 << TYPE_REF | 1u64 << ASSEMBLY_REF).to_le_bytes());
        tables.extend_from_slice(&[0; 8]);
        tables.extend_from_slice(&(self.rows.len() as u32).to_le_bytes());
        tables.extend_from_slice(&(self.assemblies.len() as u32).to_le_bytes());
        for row in &self.rows {
            // A ResolutionScope: 2 for a row of the assemblies' table, 3 for one of this.
            let scope = match row.within {
                Within::Assembly(position) => (position as u32 + 1) << 2 | 2,
                Within::Type(around) => around.row() << 2 | 3,
            };
            tables.extend_from_slice(&(scope as u16).to_le_bytes());
            tables.extend_from_slice(&string(&row.name).to_le_bytes());
            tables.extend_from_slice(&string(&row.namespace).to_le_bytes());
        }
        for assembly in &self.assemblies {
            // The version, the flags and the key, which nothing here asks for; then the name, the culture and the hash.
            tables.extend_from_slice(&[0; 14]);
            tables.extend_from_slice(&string(assembly).to_le_bytes());
            tables.extend_from_slice(&[0; 6]);
        }
        while !tables.len().is_multiple_of(4) {
            tables.push(0);
        }

        // The root (II.24.2.1) with the headers of its two streams (II.24.2.2).
        const HEADERS: usize = 20 + 4 + 12 + 20;
        let mut root = Vec::with_capacity(HEADERS + tables.len() + strings.len());
        root.extend_from_slice(b"BSJB\x01\0\x01\0\0\0\0\0\x04\0\0\0v4\0\0\0\0\x02\0");
        root.extend_from_slice(&(HEADERS as u32).to_le_bytes());
        root.extend_from_slice(&(tables.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#~\0\0");
        root.extend_from_slice(&((HEADERS + tables.len()) as u32).to_le_bytes());
        root.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#Strings\0\0\0\0");
        debug_assert_eq!(root.len(), HEADERS);
        root.extend_from_slice(&tables);
        root.extend_from_slice(&strings);
        Some(root)
    }
}

/// The assembly that [`Names::metadata`] wrote.
pub(crate) fn read(metadata: &[u8]) -> Option<Assembly<'_>> {
    Assembly::from_image(MetadataImage::parse_metadata_root(metadata).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::super::read_declarations;
    use super::*;

    /// Each type gets one row, a nested one behind the type around it, and the rows name the assembly that declares them.
    #[test]
    fn the_rows_name_the_types_and_their_assembly() {
        let Ok(file) = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/corlib.dll")) else {
            std::eprintln!("the class library's fixture is absent; skipping");
            return;
        };
        let assemblies = [Assembly::read(&file).expect("the class library parses")];
        let (declared, _) = read_declarations(assemblies.iter().collect());
        let named = |name: &str, value_type: bool| TypeArg::Named { name: name.into(), value_type };
        let nested = "System.Collections.Generic.Dictionary`2+KeyCollection";
        let pair = TypeArg::Instance {
            definition: "System.Collections.Generic.KeyValuePair`2".into(),
            value_type: true,
            arguments: alloc::vec![named("System.DateTime", true), TypeArg::SzArray(Box::new(named("System.Version", false)))],
        };
        let mut names = Names::default();
        assert!(names.metadata().is_none(), "nothing is named yet");
        let written = names.write(&assemblies, &declared, &[pair.clone(), named(nested, false), named("System.DateTime", true)]);
        let written = written.expect("the class library declares them all");
        assert!(names.write(&assemblies, &declared, &[named("System.NoSuchType", false)]).is_none());

        let metadata = names.metadata().expect("types are named");
        let own = read(&metadata).expect("the assembly parses");
        let spelled = |sig: &SigType| lamella_generics::sig_to_type_arg(&own, sig).expect("each row has a name");
        assert_eq!(written.iter().map(spelled).collect::<Vec<_>>(), [pair, named(nested, false), named("System.DateTime", true)]);
        assert_eq!(own.type_refs().count(), 5, "one row for each type, the one around the nested type among them");
        assert_eq!(own.type_defs().count(), 0);
        for reference in own.type_refs() {
            let outermost = !matches!(own.type_ref(reference.token().row()), Some(row) if row.resolution_scope().table() == TYPE_REF);
            assert!(!outermost || own.assembly_of_type_ref(reference.token()) == assemblies[0].assembly_name());
        }
    }
}
