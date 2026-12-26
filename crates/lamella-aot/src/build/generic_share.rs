//! What generic instantiations take of a program that does not fit its board: how many there are, their
//! bytes, and the largest by name. Each instantiation of a generic type or method has code, a
//! descriptor and statics of its own, so they are bytes a program can often do without, and the refusal
//! names them ([`BuildError::FlashRoom`](super::BuildError::FlashRoom),
//! [`BuildError::StaticsRoom`](super::BuildError::StaticsRoom)).
//!
//! **ONLY A REFUSAL ASKS.** The answer reads every assembly of the link again and plans it again, so a
//! program that fits its board does none of this work. One question is asked of a program that fits as well,
//! where two objects describe one constructed type ([`LinkInputs::refuse_a_shared_handle`]).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, ToldApart};

use super::{
    BuildError, assembly_statics, library_prefix, library_symbol_names, naming_hidden, read_assembly, read_library, rows_of_hidden_types,
    rows_of_known_names,
};
use crate::generics::{INSTANTIATION_HANDLE_TABLE, MonoPlan, Program, Refusal, Roots, csharp_spelling, instantiation_handle};
use crate::resolver::{instantiated_body_symbol, symbol_type_name};

/// How many of the largest instantiations a refusal names.
const NAMED: usize = 3;

/// The part of a size that generic instantiations take: of an image's flash, or of the RAM its statics
/// need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenericShare {
    /// How many instantiations, of generic types and of generic methods, take some of it.
    pub count: usize,
    /// The bytes they take together.
    pub bytes: u32,
    /// The largest of them, the largest first: each as C# writes it
    /// ([`csharp_spelling`](crate::generics::csharp_spelling)), and its bytes.
    pub largest: Vec<(String, u32)>,
}

impl GenericShare {
    /// The share of `takes`, each instantiation's bytes by its canonical spelling.
    fn of(takes: BTreeMap<String, u32>) -> Self {
        let mut largest: Vec<(String, u32)> =
            takes.into_iter().filter(|(_, bytes)| *bytes > 0).collect();
        let count = largest.len();
        let bytes: u32 = largest.iter().map(|(_, bytes)| bytes).sum();
        largest.sort_by_key(|(_, bytes)| core::cmp::Reverse(*bytes));
        largest.truncate(NAMED);
        for (name, _) in &mut largest {
            *name = csharp_spelling(name);
        }
        GenericShare {
            count,
            bytes,
            largest,
        }
    }
}

impl GenericShare {
    /// What a refusal says after the sentence with its two sizes, where `whole` names what the bytes are
    /// a part of: ". 61 generic instantiations take 112034 bytes of the image; the largest are ...".
    /// Nothing where no instantiation takes any.
    pub(super) fn after<'a>(&'a self, whole: &'a str) -> AfterTheSizes<'a> {
        AfterTheSizes { share: self, whole }
    }
}

/// [`GenericShare::after`], as it is written.
pub(super) struct AfterTheSizes<'a> {
    share: &'a GenericShare,
    whole: &'a str,
}

impl core::fmt::Display for AfterTheSizes<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (
            GenericShare {
                count,
                bytes,
                largest,
            },
            whole,
        ) = (self.share, self.whole);
        match largest.as_slice() {
            [] => Ok(()),
            [(name, _)] => write!(
                f,
                ". One generic instantiation takes {bytes} bytes of {whole}: `{name}`"
            ),
            named => {
                write!(
                    f,
                    ". {count} generic instantiations take {bytes} bytes of {whole}"
                )?;
                f.write_str(if *count > named.len() {
                    "; the largest are "
                } else {
                    ": "
                })?;
                for (index, (name, bytes)) in named.iter().enumerate() {
                    if index > 0 {
                        f.write_str(if index + 1 == named.len() {
                            " and "
                        } else {
                            ", "
                        })?;
                    }
                    write!(f, "`{name}` ({bytes})")?;
                }
                Ok(())
            }
        }
    }
}

/// The assemblies of one link, as the build was given them.
pub(super) struct LinkInputs<'a> {
    /// The program's CIL.
    pub(super) program: &'a [u8],
    /// The class library's.
    pub(super) corlib: &'a [u8],
    /// The CIL of each library the program references, in the order the build links them.
    pub(super) libraries: &'a [&'a [u8]],
}

/// One assembly of the link, with the plan of the generic bodies in its object.
struct Planned<'x> {
    bytes: &'x [u8],
    assembly: &'x Assembly<'x>,
    references: Vec<&'x Assembly<'x>>,
    plan: MonoPlan,
    /// What the function names of its object begin with: nothing for the program's.
    prefix: String,
}

impl<'x> Planned<'x> {
    /// The plan `assembly`'s object was built from: the bodies are numbered from the first index past
    /// its methods' rows, as the lowering numbers them.
    fn of(
        bytes: &'x [u8],
        assembly: &'x Assembly<'x>,
        references: Vec<&'x Assembly<'x>>,
        prefix: String,
    ) -> Option<Self> {
        let mut last_row = 0;
        for type_def in assembly.type_defs() {
            for method in type_def.methods() {
                last_row = last_row.max(method.rid());
            }
        }
        let plan =
            MonoPlan::for_assembly_with_references(assembly, &references, last_row + 1).ok()?;
        Some(Planned {
            bytes,
            assembly,
            references,
            plan,
            prefix,
        })
    }

    /// The canonical spelling of every constructed type that this assembly's object may describe: the
    /// types its plan has bodies for, and those without a body, which are its interfaces.
    fn constructed_types(&self) -> Vec<String> {
        let planned = self.plan.instantiations();
        let planned = planned.iter().map(|(name, _)| String::from(*name));
        planned.chain(self.declared_types().into_iter().map(|(name, _)| name)).collect()
    }

    /// The canonical spelling of each constructed type that the assembly's code reaches, and the same with the assembly that declares each
    /// type in it ([`Program::spelled_with_assemblies`]).
    fn declared_types(&self) -> Vec<(String, String)> {
        let mut assemblies = Vec::with_capacity(1 + self.references.len());
        assemblies.push(*self.assembly);
        assemblies.extend(self.references.iter().map(|reference| **reference));
        let program = Program::new(&assemblies).telling_names_apart();
        let Ok(closed) = program.closed(Roots::Program) else {
            return Vec::new();
        };
        closed.types.iter().map(|ty| (String::from(&*ty.name), program.spelled_with_assemblies(ty))).collect()
    }
}

impl LinkInputs<'_> {
    /// Refuses two constructed types that share a handle, where one image would hold both.
    ///
    /// Two libraries that each show a generic type of one full name share one too, where both close it over the same arguments: the name is what
    /// a handle is made of. They are refused as two types of one name ([`Refusal::OneFullName`]).
    ///
    /// A handle is 24 bits of the hash of a type's name ([`instantiation_handle`]), and an image has one
    /// descriptor for each: an object of the second type would have the first one's size, table and
    /// references. Two types of one assembly are the plan's to refuse. A type of the program and one of a
    /// library meet in the link alone, so this asks about each handle that two of the `trimmed` objects
    /// name, by the names that the plans of those two assemblies have for it. Two assemblies that use one
    /// type give it one name.
    ///
    /// `trimmed` holds the objects of this link's assemblies in the order in which [`each`](Self::each) visits
    /// them, without what the link leaves out. A type that nothing left in an assembly's object uses is in no
    /// image for that assembly's sake, whatever its plan has ([`constructed_types_used_in`]). It counts all the
    /// same where its descriptor is the one that the link takes.
    pub(super) fn refuse_a_shared_handle(
        &self,
        trimmed: &[lamella_elf::Object],
    ) -> Result<(), BuildError> {
        let mut counted: Vec<BTreeSet<u32>> = trimmed.iter().map(constructed_types_used_in).collect();
        let mut described = BTreeSet::new();
        for (object, handles) in trimmed.iter().zip(&mut counted) {
            for handle in lamella_linker::image_instantiations(core::slice::from_ref(object)) {
                if described.insert(handle) {
                    handles.insert(handle);
                }
            }
        }
        let mut once = BTreeSet::new();
        let again: BTreeSet<u32> = counted
            .iter()
            .flatten()
            .copied()
            .filter(|handle| !once.insert(*handle))
            .collect();
        if again.is_empty() {
            return Ok(());
        }
        let mut names: BTreeMap<u32, (String, String)> = BTreeMap::new();
        let mut shared = None;
        self.each(&mut |position, planned| {
            for (name, declared) in planned.declared_types() {
                let handle = instantiation_handle(&name).0;
                let counts = counted
                    .get(position)
                    .is_some_and(|handles| handles.contains(&handle));
                if shared.is_some() || !again.contains(&handle) || !counts {
                    continue;
                }
                match names.get(&handle) {
                    Some((first, _)) if *first != name => {
                        shared = Some(Refusal::HandleCollision {
                            first: first.as_str().into(),
                            second: name.into_boxed_str(),
                            handle,
                        });
                    }
                    Some((_, first)) if *first != declared => {
                        shared = Some(Refusal::one_full_name(first, &declared));
                    }
                    Some(_) => {}
                    None => {
                        names.insert(handle, (name, declared));
                    }
                }
            }
        });
        shared.map_or(Ok(()), |refusal| Err(BuildError::Instantiations(refusal)))
    }

    /// The type of which two libraries of the link each define a method under `symbol`, with its namespace and the types around it, and the names of the
    /// two in the order of the link. `None` for a symbol that is no such method's, which keeps the linker's own words.
    pub(super) fn type_behind(&self, symbol: &str) -> Option<(String, String, String)> {
        let mut found = Vec::new();
        self.each(&mut |position, planned| {
            let (assembly, Some(library)) = (planned.assembly, planned.assembly.assembly_name().filter(|_| position != 0)) else {
                return;
            };
            let methods = assembly.tables().row_count(table::METHOD_DEF) as usize + 1;
            let names = library_symbol_names(assembly, &planned.references, methods, &planned.prefix);
            let owner = assembly
                .type_defs()
                .find(|ty| ty.methods().any(|method| names.get(method.rid() as usize).is_some_and(|name| name == symbol)));
            if let Some(owner) = owner {
                found.push((symbol_type_name(assembly, owner.token()).replace('+', "."), String::from(library)));
            }
        });
        let mut found = found.into_iter();
        let ((name, first), (_, second)) = (found.next()?, found.next()?);
        Some((name, first, second))
    }

    /// Visits each assembly of the link with its position and its plan: the program against the class library
    /// and its libraries, the class library alone, and each library against the class library and the ones it
    /// references, as the build built them. The build reads their objects in this order too.
    ///
    /// The build has read and planned them all by the time a refusal asks, so none fails here. One that
    /// did would be left out of the answer.
    fn each(&self, visit: &mut dyn FnMut(usize, &Planned<'_>)) {
        let (Ok(program), Ok(corlib)) = (read_assembly(self.program), read_library(self.corlib))
        else {
            return;
        };
        let Ok(libraries) = self
            .libraries
            .iter()
            .map(|bytes| read_library(bytes))
            .collect::<Result<Vec<_>, _>>()
        else {
            return;
        };
        let hidden = rows_of_hidden_types(&program, &libraries);
        let (program, libraries) = (program.naming_hidden(&hidden[0]), naming_hidden(&libraries, &hidden[1..]));
        let mut planned = Vec::with_capacity(2 + libraries.len());
        let references: Vec<&Assembly<'_>> = core::iter::once(&corlib).chain(&libraries).collect();
        let known_names = rows_of_known_names(&program, &references);
        let program = program.telling_apart(ToldApart::Rows(&known_names));
        planned.push(Planned::of(
            self.program,
            &program,
            references,
            String::new(),
        ));
        planned.push(Planned::of(
            self.corlib,
            &corlib,
            Vec::new(),
            library_prefix(self.corlib),
        ));
        for (bytes, library) in self.libraries.iter().zip(&libraries) {
            let mut references = alloc::vec![&corlib];
            references.extend(
                Assembly::referenced_assemblies(library, &libraries)
                    .into_iter()
                    .map(|position| &libraries[position]),
            );
            planned.push(Planned::of(
                bytes,
                library,
                references,
                library_prefix(bytes),
            ));
        }
        for (position, planned) in planned.iter().enumerate() {
            if let Some(planned) = planned {
                visit(position, planned);
            }
        }
    }

    /// What generic instantiations take of the image `linked`, which was linked from `objects`, the
    /// program's and its libraries' after their own dead-strip: the code of their methods and their
    /// types' descriptors.
    pub(super) fn share_of_image(
        &self,
        objects: &[lamella_elf::Object],
        linked: &lamella_linker::LinkedImage,
    ) -> GenericShare {
        let mut bodies: BTreeMap<String, String> = BTreeMap::new();
        let mut types: BTreeMap<u32, String> = BTreeMap::new();
        self.each(&mut |_, planned| {
            let prefix = &planned.prefix;
            for body in planned
                .plan
                .bodies()
                .iter()
                .filter(|body| !body.declaration_only)
            {
                let symbol = if prefix.is_empty() {
                    format!("f{}", body.index)
                } else {
                    instantiated_body_symbol(prefix, &body.instantiation, &body.name, body.rid)
                };
                bodies.insert(symbol, String::from(&*body.instantiation));
            }
            for body in planned.plan.method_bodies() {
                bodies.insert(
                    format!("{prefix}f{}", body.index),
                    String::from(&*body.spelling),
                );
            }
            for name in planned.constructed_types() {
                types.insert(instantiation_handle(&name).0, name);
            }
        });
        let placed: BTreeMap<&str, u32> = linked
            .symbols
            .iter()
            .map(|(name, offset)| (name.as_str(), *offset))
            .collect();
        let mut takes: BTreeMap<String, u32> = BTreeMap::new();
        let mut counted: BTreeSet<u32> = BTreeSet::new();
        for symbol in objects.iter().flat_map(|object| &object.symbols) {
            if !symbol.defined {
                continue;
            }
            let Some(&offset) = placed.get(symbol.name.as_str()) else {
                continue;
            };
            let name = if let Some(handle) = constructed_type_handle(&symbol.name) {
                types
                    .get(&handle)
                    .cloned()
                    .unwrap_or_else(|| format!("{handle:#010x}"))
            } else if let Some(name) = bodies.get(&symbol.name) {
                if !counted.insert(offset) {
                    continue;
                }
                name.clone()
            } else {
                continue;
            };
            *takes.entry(name).or_insert(0) += symbol.size;
        }
        GenericShare::of(takes)
    }

    /// What generic instantiations hold of the RAM that a link of `objects` lays statics in: the static
    /// fields of each constructed type, and the flag its type initializer sets.
    pub(super) fn share_of_statics(&self, objects: &[lamella_elf::Object]) -> GenericShare {
        let named: BTreeSet<&str> = objects
            .iter()
            .flat_map(|object| &object.symbols)
            .map(|symbol| symbol.name.as_str())
            .collect();
        let mut takes: BTreeMap<String, u32> = BTreeMap::new();
        let mut counted: BTreeSet<String> = BTreeSet::new();
        self.each(&mut |_, planned| {
            let (assembly, plan) = (planned.assembly, &planned.plan);
            for region in
                assembly_statics(planned.bytes, assembly, false, plan, &planned.references).constructed
            {
                let symbol = region.region_symbol();
                if named.contains(symbol.as_str()) && counted.insert(symbol) {
                    *takes.entry(region.name).or_insert(0) += region.region_bytes;
                }
            }
        });
        GenericShare::of(takes)
    }
}

/// The handles of the constructed types that the code and the tables of `object` use, each by a relocation.
///
/// **NOT THE ONES IT DESCRIBES.** The link keeps what it reaches by name, in each object that defines the name. So a
/// type that nothing uses keeps its descriptor where another assembly uses a type of the same handle, and every
/// reference is to the first object's.
fn constructed_types_used_in(object: &lamella_elf::Object) -> BTreeSet<u32> {
    object
        .relocations
        .iter()
        .filter_map(|relocation| object.symbols.get(relocation.symbol as usize))
        .filter_map(|symbol| constructed_type_handle(&symbol.name))
        .collect()
}

/// The handle in the name of a constructed type's descriptor, or `None` for any other symbol.
fn constructed_type_handle(symbol: &str) -> Option<u32> {
    let handle: u32 = symbol
        .strip_prefix(lamella_elf::TYPE_DESC_PREFIX)?
        .parse()
        .ok()?;
    (handle >> 24 == INSTANTIATION_HANDLE_TABLE).then_some(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(takes: &[(&str, u32)]) -> GenericShare {
        GenericShare::of(
            takes
                .iter()
                .map(|(name, bytes)| (String::from(*name), *bytes))
                .collect(),
        )
    }

    #[test]
    fn a_share_names_the_largest_instantiations_first() {
        let four = share(&[
            ("Box`1[System.Byte]", 40),
            ("Box`1[System.Char]", 90),
            ("Box`1[System.Int32]", 40),
            ("Program+Pick``1[System.Int64]", 12),
            ("Unused`1[System.Int32]", 0),
        ]);
        assert_eq!((four.count, four.bytes), (4, 182));
        assert_eq!(
            format!("{}", four.after("the image")),
            ". 4 generic instantiations take 182 bytes of the image; the largest are `Box<char>` (90), \
             `Box<byte>` (40) and `Box<int>` (40)"
        );
        let two = share(&[
            ("Box`1[System.Int32]", 40),
            ("Program+Pick``1[System.Int64]", 12),
        ]);
        assert_eq!(
            format!("{}", two.after("the statics")),
            ". 2 generic instantiations take 52 bytes of the statics: `Box<int>` (40) and `Program.Pick<long>` (12)"
        );
        let one = share(&[("Box`1[System.Int32]", 40)]);
        assert_eq!(
            format!("{}", one.after("the image")),
            ". One generic instantiation takes 40 bytes of the image: `Box<int>`"
        );
        assert_eq!(format!("{}", share(&[]).after("the image")), "");
    }

    #[test]
    fn a_constructed_types_descriptor_is_told_from_an_ordinary_ones() {
        let name = |handle: u32| format!("{}{handle}", lamella_elf::TYPE_DESC_PREFIX);
        let handle = instantiation_handle("Box`1[System.Int32]").0;
        assert_eq!(constructed_type_handle(&name(handle)), Some(handle));
        assert_eq!(constructed_type_handle(&name(0x0200_0005)), None);
        assert_eq!(constructed_type_handle("f12"), None);
    }
}
